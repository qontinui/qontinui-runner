//! Scheduler Service
//!
//! Background service that monitors scheduled tasks and executes them
//! at their scheduled times. Integrates with existing workflow and prompt
//! execution infrastructure.
//!
//! # Concurrency with user edits
//!
//! A tick works from a snapshot of each task. The writes it derives from that
//! snapshot (`condition_status`, `next_run`, a condition-timeout record) are
//! conditional on the snapshot's `modified_at`, which only a USER edit moves:
//! when an edit lands in between, the tick writes nothing and re-evaluates on
//! its next pass.
//!
//! Documented residual: the timezone-change recompute
//! (`mcp::scheduler::update_scheduler_settings`) writes each task's
//! `next_run` with the same conditional write, but against a list read once
//! for the whole settings change. A task edited between that read and its
//! write keeps the `next_run` its edit computed, which may be in the OLD zone
//! if the edit's own zone read raced the settings write. The next edit, or a
//! run of the task (which recomputes `next_run` in the current zone), corrects
//! it. Accepted in review round 4 as not worth a per-task re-read loop.

use crate::commands::AppState;
use crate::database::pg::PgDb;
use crate::scheduler::{
    compute_task_next_run, condition_status_default, task_next_run_rfc3339, CatchUpPolicy,
    ConditionStatus, RepositoryWatch, ScheduleExpression, ScheduleZone, ScheduledTask,
    ScheduledTaskExt, ScheduledTaskStatus, ScheduledTaskType, TaskExecutionRecord,
    TaskExecutionRecordExt,
};
use crate::scheduler_start_recheck::SlotRecheck;
use chrono::{DateTime, Utc};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use tokio::sync::RwLock;
use tracing::{debug, error, info, warn};
use walkdir::WalkDir;

// ============================================================================
// Catch-up context (Phase B)
// ============================================================================

/// Context threaded through the dispatch path when an execution runs late for
/// a slot: launched by the missed-run reconciler, or by a tick for a slot that
/// waited across a start of the service (`scheduler_slots`).
///
/// When `Some(_)`, [`SchedulerService::execute_task`] (and its async
/// launch-and-poll helper) stamp `scheduled_for` and `catch_up_run` on the
/// resulting [`TaskExecutionRecord`] at insert time, so reconciled rows are
/// distinguishable from regular runs in `scheduler_history`.
#[derive(Debug, Clone)]
pub struct CatchUpContext {
    /// Originally-scheduled slot this execution is "covering" — distinct
    /// from the actual `started_at` (now). Stored in UTC.
    /// (An `Interval` run that a tick starts for a waiting slot stands for the
    /// instant it starts.)
    pub scheduled_for: DateTime<Utc>,
}

impl CatchUpContext {
    fn apply(&self, record: &mut TaskExecutionRecord) {
        record.scheduled_for = Some(self.scheduled_for.to_rfc3339());
        record.catch_up_run = true;
    }
}

// ============================================================================
// Scheduler Service
// ============================================================================

/// The [`ScheduleConditions`](crate::scheduler::ScheduleConditions) fields this
/// build's [`SchedulerService::check_conditions_at`] evaluates, by their
/// snake_case names — the single list both the evaluator's contract and the
/// `GET /health` `schedulerConditions` capability field are read from.
///
/// It is a CAPABILITY statement a client reads before relying on a condition:
/// serde does not refuse unknown fields, so a schedule posted to a build that
/// predates a condition silently loses that gate (plan
/// `2026-09-29-quiet-is-measured-by-session-existence-and-machine-wide-so-a-24x7-box-never-gets-one`
/// Phase 5). A test pins it against the serialized `ScheduleConditions` shape,
/// so a field added to the schema without an evaluator entry here fails CI.
pub const EVALUATED_CONDITIONS: &[&str] = &[
    "require_idle",
    "require_repo_inactive",
    "require_probe",
    "timeout_minutes",
];

/// The conditions this build ENFORCES end to end: [`EVALUATED_CONDITIONS`]
/// when the task store round-trips a task's `conditions`, and none when it
/// does not. Served as `GET /health` `schedulerConditions`.
///
/// The distinction is not academic. Until Phase 4c `project.scheduled_tasks`
/// (owned by qontinui-web's alembic chain) had NO `conditions` column: the PG
/// store dropped a task's conditions on insert/update and read every task
/// back with `conditions: None`, so every condition — `require_probe`
/// included — was inert, and advertising the evaluator's list would have
/// told the Phase 5 installer that a probe-gated `Condition` schedule was
/// safe on a build where it fires ungated every rearm. This derives from the
/// store's own column list
/// ([`crate::database::pg::scheduler::task_store_persists_conditions`]), so a
/// store that stops persisting conditions stops advertising them.
pub fn enforced_conditions() -> &'static [&'static str] {
    if crate::database::pg::scheduler::task_store_persists_conditions() {
        EVALUATED_CONDITIONS
    } else {
        &[]
    }
}

/// Whether `task` belongs in this tick's candidate set: enabled, and either
/// already parked waiting for conditions or at/past its `next_run`.
fn task_is_due(task: &ScheduledTask, now: DateTime<Utc>) -> bool {
    if !task.enabled {
        return false;
    }
    if task.is_waiting_for_conditions() {
        return true;
    }
    task.next_run
        .as_deref()
        .and_then(|next_run| chrono::DateTime::parse_from_rfc3339(next_run).ok())
        .is_some_and(|next_dt| next_dt.with_timezone(&chrono::Utc) <= now)
}

/// The order a tick offers due tasks for a start slot: tasks parked on their
/// conditions first (longest-waiting first), then the rest by `next_run`.
///
/// Waiters lead so a task whose condition has just passed takes the first slot
/// rather than queueing behind newly due work. That ordering is only safe
/// because [`start_due_tasks`] spends a slot on a START, not on an inspection: a
/// waiter whose condition still fails costs the tasks behind it nothing.
fn due_task_order(a: &ScheduledTask, b: &ScheduledTask) -> std::cmp::Ordering {
    use std::cmp::Ordering;
    match (&a.condition_status, &b.condition_status) {
        (Some(a_status), Some(b_status)) => a_status.waiting_since.cmp(&b_status.waiting_since),
        (Some(_), None) => Ordering::Less,
        (None, Some(_)) => Ordering::Greater,
        (None, None) => match (&a.next_run, &b.next_run) {
            (Some(a_time), Some(b_time)) => a_time.cmp(b_time),
            (Some(_), None) => Ordering::Less,
            (None, Some(_)) => Ordering::Greater,
            (None, None) => Ordering::Equal,
        },
    }
}

/// Offer `due` to `try_start` in order until `slots` of them have started.
///
/// A candidate that does not start spends nothing, so a task waiting on its
/// conditions cannot starve the tasks behind it. Waiting tasks sort first, and
/// `max_concurrent` is 1 by default: slots taken before the conditions were
/// checked let `return-to-main`, parked on its quiet probe from 2026-10-28, hold
/// the other due tasks overdue for days.
pub(crate) async fn start_due_tasks<T, Fut>(
    due: Vec<T>,
    mut slots: usize,
    mut try_start: impl FnMut(T) -> Fut,
) where
    Fut: std::future::Future<Output = bool>,
{
    for candidate in due {
        if slots == 0 {
            break;
        }
        if try_start(candidate).await {
            slots -= 1;
        }
    }
}

/// The `Skipped` history row for a condition wait that timed out.
///
/// It is stamped with the SLOT the wait was for — the task's `next_run`, which
/// a waiting task does not advance — so the missed-run reconciler
/// (`find_missed_slots` matches on `scheduled_for`) sees that slot as handled.
/// Unstamped, a slot the conditions held to timeout read as "missed" and a
/// `RunOnce` catch-up ran it on the next runner start, conditions unchecked.
/// A `Condition` schedule has no slots, so it stamps nothing.
fn condition_timeout_record(task: &ScheduledTask) -> TaskExecutionRecord {
    let mut record = <TaskExecutionRecord as TaskExecutionRecordExt>::new();
    record.status = ScheduledTaskStatus::Skipped;
    record.ended_at = Some(chrono::Utc::now().to_rfc3339());
    record.error_message = Some("Condition timeout exceeded".to_string());
    if !matches!(task.schedule, ScheduleExpression::Condition(_)) {
        record.scheduled_for = task
            .next_run
            .as_deref()
            .and_then(|next| chrono::DateTime::parse_from_rfc3339(next).ok())
            .map(|slot| slot.with_timezone(&Utc).to_rfc3339());
    }
    record
}

/// Catch-up actions for a task with conditions, given whether the gate
/// admitted a run NOW (`fire`).
///
/// One admission is one run: a met gate (a spent probe result included) keeps
/// only the LATEST `Enqueue` — actions are chronological, so the last one — and
/// every earlier `Enqueue` becomes a `Skip` (a `MissedRunnerDown` row). So
/// `CatchUpPolicy::Run` with N missed slots runs once, not N times on one
/// admission. Not admitted (`fire == false`, or the task is already running):
/// every `Enqueue` becomes a `Skip`.
fn gate_catch_up_actions(actions: Vec<CatchUpAction>, fire: bool) -> Vec<CatchUpAction> {
    let keep = if fire {
        actions
            .iter()
            .rposition(|a| matches!(a, CatchUpAction::Enqueue { .. }))
    } else {
        None
    };
    actions
        .into_iter()
        .enumerate()
        .map(|(i, action)| match action {
            CatchUpAction::Enqueue { scheduled_for } if Some(i) != keep => {
                CatchUpAction::Skip { scheduled_for }
            }
            other => other,
        })
        .collect()
}

/// What a due task's conditions say this tick — see
/// [`SchedulerService::gate_conditions`].
#[derive(Debug)]
enum ConditionGate {
    /// No conditions, or all met: run it now.
    Fire,
    /// Not met yet: persist this status and re-check next tick.
    Wait(ConditionStatus),
    /// `timeout_minutes` elapsed while waiting: record a `Skipped` run.
    TimedOut,
}

/// Background scheduler service that executes tasks at their scheduled times
pub struct SchedulerService {
    /// PostgreSQL database for activity timeline and watchers (optional)
    pg_db: Option<Arc<PgDb>>,
    /// AppState for reading the actually-bound API port (optional for tests)
    app_state: Option<Arc<AppState>>,
    /// Flag to stop the service
    stop_signal: Arc<AtomicBool>,
    /// Currently running task IDs
    running_tasks: Arc<RwLock<Vec<String>>>,
    /// Check interval in seconds
    check_interval_secs: u64,
    /// Rate-limited `require_probe` state, per task (in memory).
    probe_gate: crate::scheduler_probe::ProbeGate,
    /// Serializes [`Self::tick`] and [`Self::reconcile_missed_runs`]. Both are
    /// public entry points (the loop, the wake handler, `/scheduler/reconcile-now`)
    /// and two concurrent passes would each evaluate — and could each fire —
    /// the same due task.
    pass_lock: tokio::sync::Mutex<()>,
    /// Cool / roster / relaunch for a `RemoteAgent` run that died on an
    /// account limit (plan
    /// `2026-11-13-devops-scheduled-remote-agent-relaunches-into-an-exhausted-account`).
    /// The production probe, picker and spawn; a fake in tests.
    limit_recovery: Arc<dyn crate::scheduler_limit_relaunch::LimitRecovery>,
    /// Test seam: when set, [`Self::write_next_run_after_limit`] returns this
    /// instead of touching the store, so a test can drive
    /// [`Self::finalize_limited_execution`] with a LANDED write.
    #[cfg(test)]
    next_run_write_stub: Option<Option<Option<DateTime<Utc>>>>,
    /// The security policy a `Command` task's command line is judged against
    /// immediately before every spawn (plan
    /// `2026-09-13-move-fleet-scheduling-into-qontinui` D2: the fire-time,
    /// ENFORCING check). Production resolves the shell-command door's policy
    /// fresh on each call, so a policy tightened after a task was registered
    /// reaches it; a test injects a fixed one.
    command_policy: CommandPolicySource,
    /// The tasks the last pass HELD under the drain gate (keyed by task id and
    /// the gate's defer class), so a hold
    /// is logged at info once per episode (when a task enters it) rather than
    /// at debug on every tick. Measured 2026-12-18 on nilan: a role-closed
    /// agent lane held every AI task for ~16 days and the only per-task trace
    /// was a debug line that also blamed "the coord device drain" while the
    /// drain state was `clear`.
    held_task_ids: std::sync::Mutex<std::collections::HashSet<String>>,
    /// When this service started ([`Self::start_up`]). In memory only: a slot
    /// earlier than it waited across a start, so its run is a catch-up
    /// (`scheduler_slots::late_run_slot`).
    started_at: std::sync::OnceLock<DateTime<Utc>>,
    /// Tasks whose catch-ups [`Self::run_catch_ups_in_turn`] is still working
    /// through. A second reconcile leaves them alone: their open slots are
    /// missed by the history and already spoken for. `true` once a run of the
    /// task ended on an account limit, which ends the sequence.
    catching_up: std::sync::Mutex<std::collections::HashMap<String, bool>>,
}

/// Where [`SchedulerService`] reads the fire-time `Command` policy from.
type CommandPolicySource = Arc<dyn Fn() -> crate::security::SecurityPolicy + Send + Sync>;

/// The production [`CommandPolicySource`]: the shell-command door's policy,
/// resolved from the live security settings at the moment of the call.
fn production_command_policy() -> CommandPolicySource {
    Arc::new(|| crate::scheduler_command::current_policy().0)
}

/// What [`SchedulerService::launch_and_await_command`] did with one fire.
#[derive(Debug)]
pub(crate) enum CommandDispatch {
    /// Spawned; the detached settle task's handle (the scheduler drops it;
    /// tests await it).
    Settling(tokio::task::JoinHandle<Settlement>),
    /// The fire-time policy denied it: nothing spawned; the row written.
    PolicyDenied(TaskExecutionRecord),
    /// The launch itself failed (recorded as `LaunchFailed`, backed off).
    LaunchFailed,
}

impl CommandDispatch {
    /// The settle handle, when the command was spawned.
    #[cfg(test)]
    pub(crate) fn settling(self) -> Option<tokio::task::JoinHandle<Settlement>> {
        match self {
            CommandDispatch::Settling(h) => Some(h),
            _ => None,
        }
    }
}

/// What one settled slot did — every history row it wrote, in order, and the
/// `next_run` it set when every account was exhausted. The detached settle
/// task drops it; tests await it.
#[derive(Debug, Default)]
pub(crate) struct Settlement {
    pub rows: Vec<TaskExecutionRecord>,
    /// The decision that ended a limited slot without a relaunch; it is what
    /// [`next_run_after_limit`] reads to choose the stored `next_run`.
    pub decision: Option<crate::scheduler_limit_relaunch::RelaunchDecision>,
    /// The config dirs cooled, in order.
    pub cooled: Vec<String>,
}

impl SchedulerService {
    /// Create a new scheduler service
    pub fn new(pg_db: impl Into<Option<Arc<PgDb>>>) -> Self {
        Self {
            pg_db: pg_db.into(),
            app_state: None,
            stop_signal: Arc::new(AtomicBool::new(false)),
            running_tasks: Arc::new(RwLock::new(Vec::new())),
            check_interval_secs: 60, // Check every minute
            probe_gate: crate::scheduler_probe::ProbeGate::new(),
            pass_lock: tokio::sync::Mutex::new(()),
            limit_recovery: Arc::new(crate::scheduler_limit_relaunch::ProductionLimitRecovery),
            #[cfg(test)]
            next_run_write_stub: None,
            command_policy: production_command_policy(),
            held_task_ids: std::sync::Mutex::new(std::collections::HashSet::new()),
            started_at: std::sync::OnceLock::new(),
            catching_up: std::sync::Mutex::new(std::collections::HashMap::new()),
        }
    }

    /// Create a new scheduler service with AppState for port-aware URL construction.
    pub fn with_app_state(pg_db: impl Into<Option<Arc<PgDb>>>, app_state: Arc<AppState>) -> Self {
        Self {
            pg_db: pg_db.into(),
            app_state: Some(app_state),
            stop_signal: Arc::new(AtomicBool::new(false)),
            running_tasks: Arc::new(RwLock::new(Vec::new())),
            check_interval_secs: 60,
            probe_gate: crate::scheduler_probe::ProbeGate::new(),
            pass_lock: tokio::sync::Mutex::new(()),
            limit_recovery: Arc::new(crate::scheduler_limit_relaunch::ProductionLimitRecovery),
            #[cfg(test)]
            next_run_write_stub: None,
            command_policy: production_command_policy(),
            held_task_ids: std::sync::Mutex::new(std::collections::HashSet::new()),
            started_at: std::sync::OnceLock::new(),
            catching_up: std::sync::Mutex::new(std::collections::HashMap::new()),
        }
    }

    /// Build the runner's own base URL, preferring AppState's bound port when
    /// available and falling back to the env-var lookup otherwise.
    /// POST one of the runner's own spawn doors (`/prompts/run`,
    /// `/unified-workflows/{id}/run`) and return `(status, body)`.
    ///
    /// Coord's device drain (plan `2026-09-13-drained-runner-never-reaches-idle`):
    /// a launch made under an OPERATOR origin — the runner UI's "Run now", set
    /// through [`LAUNCH_ORIGIN`] — calls the door in-process with that origin,
    /// because nothing an HTTP request carries could prove it came from this UI.
    /// Every other launch goes over HTTP exactly as before, where the door's own
    /// drain gate judges it as an autonomous (`unknown`) caller.
    async fn post_self(
        &self,
        path: &str,
        body: serde_json::Value,
    ) -> Result<(u16, serde_json::Value), String> {
        let origin = launch_origin();
        if !origin.is_autonomous() {
            let reply =
                crate::commands::operator_doors::call_door_in_process(path, body, origin).await?;
            return Ok((reply.status, reply.body));
        }
        let response = reqwest::Client::new()
            .post(format!("{}{}", self.self_base_url(), path))
            .json(&body)
            .send()
            .await
            .map_err(|e| e.to_string())?;
        let status = response.status().as_u16();
        let text = response.text().await.unwrap_or_default();
        let json = serde_json::from_str(&text).unwrap_or(serde_json::Value::String(text));
        Ok((status, json))
    }

    fn self_base_url(&self) -> String {
        match &self.app_state {
            Some(state) => crate::mcp::types::get_self_base_url(state),
            None => crate::mcp::types::get_self_base_url_from_env(),
        }
    }

    /// Get a reference to the PgDb, or an error if not configured.
    fn pg(&self) -> Result<&PgDb, String> {
        self.pg_db
            .as_deref()
            .ok_or_else(|| "PostgreSQL database not configured for scheduler".to_string())
    }

    /// Start the scheduler loop (runs in background).
    ///
    /// Takes `Arc<Self>` rather than `&self` because the tick loop spawns
    /// background polling tasks for asynchronously-launched workflows, and
    /// those tasks need to outlive the tick frame they were created in.
    pub async fn start(self: Arc<Self>) {
        info!("Starting scheduler service");
        self.clone().start_up().await;

        while !self.stop_signal.load(Ordering::SeqCst) {
            // tick() checks enabled status internally to avoid double-loading state
            self.clone().tick().await;

            // Wait for next check interval
            tokio::time::sleep(tokio::time::Duration::from_secs(self.check_interval_secs)).await;
        }

        info!("Scheduler service stopped");
    }

    /// What a start does once, before the first pass: note the instant, move
    /// every `next_run` that is not a waiting slot, reconcile missed runs.
    pub(crate) async fn start_up(self: Arc<Self>) {
        self.started_at.get_or_init(Utc::now);

        // Update all next_run times on startup
        if let Err(e) = self.update_all_next_runs_db().await {
            error!("Failed to update next run times: {}", e);
        }

        // Phase B: reconcile missed runs from while the runner was down.
        // Errors here must NOT block startup — log and continue so the
        // normal tick loop still fires.
        if let Err(e) = self.clone().reconcile_missed_runs().await {
            error!("Scheduler reconciler failed (non-fatal): {}", e);
        }
    }

    /// When this service started; `None` before [`Self::start_up`].
    pub(crate) fn service_started_at(&self) -> Option<DateTime<Utc>> {
        self.started_at.get().copied()
    }

    /// Stop the scheduler gracefully
    pub fn stop(&self) {
        info!("Stopping scheduler service");
        self.stop_signal.store(true, Ordering::SeqCst);
    }

    /// The zone every cron expression is evaluated in — `settings.timezone`,
    /// `None` meaning the device's local zone (Phase 5a of plan
    /// `2026-09-13-nightly-return-to-main-sweep`). Read per call rather than
    /// cached, so every recompute sees the current setting; a settings write
    /// that CHANGES the zone also recomputes every stored `next_run` on the
    /// spot (`mcp::scheduler::update_scheduler_settings`), because the tick
    /// fires off the stored instant and would otherwise honour the old zone
    /// once more.
    /// A settings read failure is logged and falls back to local time: the
    /// only alternative is computing no next-run at all, which would silently
    /// stall every task.
    pub(crate) async fn schedule_zone(&self) -> ScheduleZone {
        match self.pg() {
            Ok(pg) => match pg.get_scheduler_settings().await {
                Ok(settings) => ScheduleZone::from_settings(&settings),
                Err(e) => {
                    warn!("scheduler: settings unreadable ({e}); evaluating cron in local time");
                    ScheduleZone::Local
                }
            },
            Err(e) => {
                warn!("scheduler: {e}; evaluating cron in local time");
                ScheduleZone::Local
            }
        }
    }

    /// Update next_run for all tasks (DB-backed replacement for
    /// scheduler::update_all_next_runs), except a slot that is waiting and that
    /// nothing has run for (`scheduler_slots`): that one stays due.
    async fn update_all_next_runs_db(&self) -> Result<(), String> {
        let pg = self.pg()?;
        let tasks = pg.get_all_scheduled_tasks().await?;
        let now = chrono::Utc::now();
        let zone = self.schedule_zone().await;

        for task in &tasks {
            if self.keeps_waiting_slot(pg, task, now).await {
                info!(
                    "Scheduler: task '{}' keeps its waiting slot {}",
                    task.name,
                    task.next_run.as_deref().unwrap_or("unset")
                );
                continue;
            }
            let next = if task.enabled {
                task_next_run_rfc3339(task, now, zone)
            } else {
                None
            };
            // Conditional on this snapshot; a concurrent edit recomputed it.
            pg.update_task_next_run(&task.id, next.as_deref(), &task.modified_at)
                .await?;
        }

        Ok(())
    }

    /// Check and execute due tasks.
    ///
    /// Public so external triggers (Phase F.1 wake-from-web deep-link handler,
    /// Phase B missed-run reconciler) can fire an immediate cycle without
    /// waiting for the next `check_interval_secs` heartbeat.
    pub async fn tick(self: Arc<Self>) {
        let _pass = self.pass_lock.lock().await;
        self.clone().tick_pass().await;
    }

    /// [`Self::tick`] unless a pass (a tick — which runs sync task types to
    /// completion — or a reconcile) is already in progress, in which case it
    /// returns `false` at once instead of waiting behind it. For callers that
    /// must not hang for a whole sync run: the wake handler (the loop ticks
    /// again within a minute anyway).
    pub async fn try_tick(self: Arc<Self>) -> bool {
        let Ok(_pass) = self.pass_lock.try_lock() else {
            return false;
        };
        self.clone().tick_pass().await;
        true
    }

    /// One tick's body; the caller holds [`Self::pass_lock`].
    async fn tick_pass(self: Arc<Self>) {
        let pg = match self.pg() {
            Ok(pg) => pg,
            Err(e) => {
                error!("Scheduler tick: {}", e);
                return;
            }
        };

        let settings = match pg.get_scheduler_settings().await {
            Ok(s) => s,
            Err(e) => {
                error!("Failed to load scheduler settings: {}", e);
                return;
            }
        };

        // Skip if scheduler is disabled
        if !settings.enabled {
            return;
        }

        let tasks = match pg.get_all_scheduled_tasks().await {
            Ok(t) => t,
            Err(e) => {
                error!("Failed to load scheduled tasks: {}", e);
                return;
            }
        };

        let now = chrono::Utc::now();

        // Probe state for a deleted or disabled task is dropped (which kills a
        // probe still running for it).
        {
            let live: Vec<&str> = tasks
                .iter()
                .filter(|t| t.enabled)
                .map(|t| t.id.as_str())
                .collect();
            self.probe_gate.retain(&live);
        }

        // Find tasks that are:
        // 1. Due for execution (next_run <= now), OR
        // 2. Already waiting for conditions (have condition_status set)
        let mut due_tasks: Vec<ScheduledTask> = tasks
            .into_iter()
            .filter(|task| task_is_due(task, now))
            .collect();

        due_tasks.sort_by(due_task_order);

        // Coord device drain (plan `2026-09-13-drained-runner-never-reaches-idle`,
        // Phase 3): tasks that spawn an AI session are held while autonomous
        // spawns are paused. Nothing about them is recorded — no execution row,
        // no `next_run` change — so they stay due and run on the first tick
        // after the drain lifts. A restart in between keeps the slot only under
        // the catch-up policy `run_once` (`scheduler_slots`). Tasks that spawn
        // nothing keep running.
        let gate =
            crate::coord_drain_state::drain_gate(crate::coord_drain_state::SpawnOrigin::Scheduler);
        let (due_tasks, held) = partition_for_drain(due_tasks, &gate, |task: &ScheduledTask| {
            task_spawns_ai_session(&task.task)
        });
        let (gate_reason, gate_class) = match &gate {
            crate::coord_drain_state::DrainGate::Defer { reason, class } => {
                (reason.as_str(), format!("{class:?}"))
            }
            crate::coord_drain_state::DrainGate::Allow => ("", String::new()),
        };
        // Keyed by task AND the gate's CLASS, so a hold whose cause changes (a
        // drain giving way to a role-closed lane) is logged again at info. Not
        // by the reason text: an unknown drain state's reason carries its age
        // in seconds and would re-log every tick.
        let hold_key = |id: &str| format!("{id}\u{0}{gate_class}");
        let held_keys: Vec<String> = held.iter().map(|t| hold_key(&t.id)).collect();
        let newly_held = {
            let mut prev = self.held_task_ids.lock().unwrap_or_else(|e| e.into_inner());
            hold_transitions(&mut prev, &held_keys)
        };
        for task in &held {
            crate::coord_drain_state::record_deferral(
                crate::coord_drain_state::SpawnOrigin::Scheduler,
                &format!("scheduled_task:{}", task.id),
            );
            if newly_held.contains(&hold_key(&task.id)) {
                // The gate's own reason names the cause: the dispatch role, a
                // drain, or an unknown role.
                info!(
                    "Scheduler: holding task '{}' (it spawns an AI session) until autonomous \
                     spawns are allowed: {}",
                    task.name, gate_reason
                );
            } else {
                debug!(
                    "Scheduler: still holding task '{}': {}",
                    task.name, gate_reason
                );
            }
        }
        // Check concurrent task limit
        let running = self.running_tasks.read().await;
        let running_count = running.len() as u32;
        drop(running);

        if running_count >= settings.max_concurrent {
            info!(
                "Scheduler: {} tasks running (max {}), waiting",
                running_count, settings.max_concurrent
            );
            return;
        }

        // Only a task that actually starts spends a concurrency slot. A task
        // parked on its conditions runs nothing, so it must not hold the slot
        // from the due tasks behind it. The cost: a pass now checks every due
        // task until the slots are spent, not only the first `max_concurrent`,
        // so it holds `pass_lock` longer when many tasks are waiting.
        let available_slots = (settings.max_concurrent - running_count) as usize;
        start_due_tasks(due_tasks, available_slots, |task| {
            SchedulerService::try_start_due_task(self.clone(), pg, task)
        })
        .await;
    }

    /// Run one due task through its skip and condition checks, starting it if
    /// they all pass. Returns whether it started, which is what spends a slot
    /// in [`start_due_tasks`].
    async fn try_start_due_task(self: Arc<Self>, pg: &PgDb, mut task: ScheduledTask) -> bool {
        // Skip if already running
        {
            let running = self.running_tasks.read().await;
            if running.contains(&task.id) {
                return false;
            }
        }

        // Check if should skip (completed and skip_if_completed)
        if task.should_skip() {
            info!(
                "Scheduler: Skipping task '{}' (already completed)",
                task.name
            );
            self.record_skipped(&task).await;
            return false;
        }

        // The drain gate `tick_pass` partitioned on was read once, before the
        // walk, and each condition check ahead of this task can take seconds
        // (a due probe waits up to `INLINE_GRACE`). A drain that began
        // mid-walk must still hold a task that spawns an AI session, so read
        // it again here. Before the condition checks, not after them: a met
        // probe verdict is spent by `gate_conditions` and must be run on.
        // Held, the task stays due and spends no slot, exactly as one held at
        // the top of the tick.
        if task_spawns_ai_session(&task.task) {
            if let crate::coord_drain_state::DrainGate::Defer { reason, .. } =
                crate::coord_drain_state::drain_gate_for_work(
                    crate::coord_drain_state::SpawnOrigin::Scheduler,
                    &format!("scheduled_task:{}", task.id),
                )
            {
                debug!(
                    "Scheduler: holding task '{}' — the coord drain gate stopped allowing \
                     autonomous spawns while this tick was walking its due tasks: {}",
                    task.name, reason
                );
                return false;
            }
        }

        // For Condition schedule tasks, check rearm delay.
        if matches!(
            task.schedule,
            crate::scheduler::ScheduleExpression::Condition(_)
        ) {
            if task.last_run.is_none() {
                if let Ok(history) = pg.get_execution_history(&task.id, 1).await {
                    if let Some(latest) = history.into_iter().next() {
                        task.last_run = Some(latest);
                    }
                }
            }
            if !task.is_rearm_ready() {
                return false;
            }
        }

        // Check conditions if task has any
        if task.has_conditions() {
            // A met probe verdict is spent by `gate_conditions`, so do not
            // spend one on a copy whose slot is already gone: an unmarked
            // look at the row first. The marked re-check below stays the
            // authority; this only spares the probe.
            let early = crate::scheduler_start_recheck::recheck_slot(
                &task,
                pg.get_scheduled_task(&task.id).await,
            );
            if early != SlotRecheck::Start {
                info!(
                    "Scheduler: not checking conditions for task '{}' — {} since this tick read it",
                    task.name,
                    early.reason()
                );
                return false;
            }
            match self.gate_conditions(&task, std::time::Instant::now()).await {
                ConditionGate::TimedOut => {
                    info!(
                        "Scheduler: Task '{}' timed out waiting for conditions",
                        task.name
                    );
                    self.record_condition_timeout(&task).await;
                    return false;
                }
                ConditionGate::Wait(status) => {
                    info!(
                        "Scheduler: Task '{}' waiting for conditions (idle: {:?}, repos: {:?}, \
                         probe: {:?} {:?})",
                        task.name,
                        status.idle_met,
                        status.repo_inactive_met,
                        status.probe_met,
                        status.probe_detail
                    );
                    let status_json = serde_json::to_string(&status).ok();
                    match pg
                        .update_task_condition_status(
                            &task.id,
                            status_json.as_deref(),
                            &task.modified_at,
                        )
                        .await
                    {
                        Ok(true) => {}
                        Ok(false) => info!(
                            "Scheduler: task '{}' was edited since this tick read it; \
                             its wait state is re-evaluated next tick",
                            task.name
                        ),
                        Err(e) => error!("Failed to update condition status: {}", e),
                    }
                    return false;
                }
                ConditionGate::Fire => {
                    // Conditions met - clear status before execution. The
                    // clear is conditional on the snapshot the conditions
                    // were evaluated against: if the task was edited since,
                    // this tick's verdict is about a task that no longer
                    // exists in that form, so it does not run; the next
                    // tick re-reads and re-evaluates.
                    match pg
                        .update_task_condition_status(&task.id, None, &task.modified_at)
                        .await
                    {
                        Ok(true) => {}
                        Ok(false) => {
                            info!(
                                "Scheduler: task '{}' was edited since this tick read it; \
                                 not running on the stale verdict — re-evaluating next tick",
                                task.name
                            );
                            return false;
                        }
                        Err(e) => error!("Failed to clear condition status: {}", e),
                    }
                    info!("Scheduler: Task '{}' conditions met, executing", task.name);
                }
            }
        }

        // The walk awaits between this tick's snapshot and here, so the row
        // may have stopped being true: a run that finalized mid-walk, an
        // edit, a disable. Mark first, then re-read under the mark (see
        // `scheduler_start_recheck`). A refusal here after a Fire loses that
        // met probe verdict until the probe's next poll (`poll_seconds`): a
        // "Run now" or a finalize that lands during the gate's inline probe
        // wait. The unmarked look above keeps the common case, a slot
        // consumed before the gate, from spending one.
        //
        // A slot that waited across a start of this service runs as a catch-up.
        // Computed before the mark, so nothing awaits between it and the run
        // but the re-read.
        let catch_up = self.late_run_context(&task).await;
        let verdict = self
            .mark_and_recheck_slot(&task, || pg.get_scheduled_task(&task.id))
            .await;
        if verdict != Some(SlotRecheck::Start) {
            return false;
        }
        info!("Scheduler: Executing task '{}'", task.name);
        self.clone().run_marked_task(task, catch_up).await;
        true
    }

    /// Record a skipped execution
    async fn record_skipped(&self, task: &ScheduledTask) {
        let pg = match self.pg() {
            Ok(pg) => pg,
            Err(e) => {
                error!("record_skipped: {}", e);
                return;
            }
        };
        let mut record = <TaskExecutionRecord as TaskExecutionRecordExt>::new();
        record.status = ScheduledTaskStatus::Skipped;
        record.ended_at = Some(chrono::Utc::now().to_rfc3339());

        if let Err(e) = pg.insert_execution_record(&task.id, &record).await {
            error!("Failed to record skipped execution: {}", e);
        }
        if let Err(e) = pg
            .update_task_last_run(&task.id, Some(&record.execution_id))
            .await
        {
            error!("Failed to update task last_run: {}", e);
        }

        // Update next_run
        self.update_task_next_run_db(&task.id).await;
    }

    /// Execute a scheduled task.
    ///
    /// Task types fall into two categories based on whether their launch
    /// HTTP call is blocking-until-complete or non-blocking-spawn-and-return:
    ///
    /// **Async (launch-and-poll)**: unified workflows, prompts, auto-fix.
    /// These spawn an AI session or background workflow that runs for
    /// minutes-to-hours, with the launch endpoint returning a `task_run_id`
    /// (or `session_id` — same thing for prompts) almost immediately. We
    /// insert a `Running` `scheduler_history` row right after launch and
    /// spawn a background poller that updates the row when the underlying
    /// `task_run` exits its `running` state.
    ///
    /// **Sync (launch-and-record)**: legacy config-path workflows, watchers,
    /// background-capture. These either run to completion in the launch call
    /// (legacy workflow via `action_service`) or are pure one-shot operations
    /// (watcher AI evaluation). The original synchronous record-after-launch
    /// flow applies.
    ///
    /// Splitting on this axis matters because tick() must not block on
    /// long-running tasks — async tasks must hand off to a spawned poller
    /// so the next tick can fire on schedule.
    async fn execute_task(self: Arc<Self>, task: ScheduledTask) {
        self.execute_task_with_context(task, None).await;
    }

    /// Like [`execute_task`] but with an optional [`CatchUpContext`] that
    /// gets stamped onto the resulting [`TaskExecutionRecord`] at insert
    /// time (the Phase B missed-run reconciler's door). Returns whether the
    /// run was started: `false` when the task is already running.
    async fn execute_task_with_context(
        self: Arc<Self>,
        task: ScheduledTask,
        catch_up: Option<CatchUpContext>,
    ) -> bool {
        // Mark as running (stays marked until the spawned poller completes
        // for async workflows; until the sync execute_* returns otherwise).
        // Check-and-insert is one step under one write lock: the tick, a
        // catch-up and "Run now" can all reach here, and a separate
        // read-then-push lets two of them both start the task.
        if !self.try_mark_running(&task.id).await {
            warn!(
                "Scheduler: task '{}' is already running; not starting a second run",
                task.name
            );
            return false;
        }
        self.run_marked_task(task, catch_up).await;
        true
    }

    /// Run a task whose `running_tasks` mark the caller already holds; the
    /// run releases it. Reached from [`Self::execute_task_with_context`] and
    /// from the tick's slot re-check, which marks before it re-reads the row.
    async fn run_marked_task(
        self: Arc<Self>,
        task: ScheduledTask,
        catch_up: Option<CatchUpContext>,
    ) {
        let task_id = task.id.clone();
        let task_name = task.name.clone();
        let auto_fix_on_failure = task.auto_fix_on_failure;

        // === Async launch-and-poll paths ===
        match &task.task {
            ScheduledTaskType::Workflow {
                workflow_id: Some(workflow_id),
                monitor_index,
                ..
            } => {
                let workflow_id = workflow_id.clone();
                let monitor_index = *monitor_index;
                self.clone()
                    .launch_and_poll(
                        task_id,
                        task_name,
                        auto_fix_on_failure,
                        catch_up,
                        Box::pin(async move {
                            self.launch_unified_workflow(&workflow_id, monitor_index)
                                .await
                        }),
                    )
                    .await;
                return;
            }
            ScheduledTaskType::Prompt {
                prompt_id,
                max_sessions,
            } => {
                let prompt_id = prompt_id.clone();
                let max_sessions = *max_sessions;
                self.clone()
                    .launch_and_poll(
                        task_id,
                        task_name,
                        auto_fix_on_failure,
                        catch_up,
                        Box::pin(async move { self.launch_prompt(&prompt_id, max_sessions).await }),
                    )
                    .await;
                return;
            }
            ScheduledTaskType::AutoFix {
                check_findings,
                force_run,
            } => {
                let check_findings = *check_findings;
                let force_run = *force_run;
                self.clone()
                    .launch_and_poll(
                        task_id,
                        task_name,
                        auto_fix_on_failure,
                        catch_up,
                        Box::pin(
                            async move { self.launch_auto_fix(check_findings, force_run).await },
                        ),
                    )
                    .await;
                return;
            }
            // `..`, not the full field list. This arm must build against a
            // qontinui-types whose `RemoteAgent` carries `effort`, `ultracode`
            // and `effort_profile` (plan
            // `2026-10-27-spawn-time-effort-and-ultracode-profiles-for-every-fleet-spawn-path`
            // Phase 3), and also against the older one that
            // `.github/sibling-pins.conf` may still pin. Those three fields are
            // not read yet. Phase 6 binds them here by name and removes the `..`.
            ScheduledTaskType::RemoteAgent {
                prompt,
                working_directory,
                allowed_tools,
                model,
                mcp_connections,
                max_turns,
                timeout_seconds,
                ..
            } => {
                // Phase 5b of plan `2026-09-13-nightly-return-to-main-sweep`:
                // the runner's own in-binary spawn seam, not `/prompts/run`.
                // Defaults as before (`max_turns = 50`, `timeout_seconds =
                // 600`); the task's own values win when set.
                let spec = crate::scheduler_remote_agent::RemoteAgentSpec {
                    task_name: task_name.clone(),
                    execution_id: String::new(), // stamped by launch_and_await_remote_agent
                    prompt: prompt.clone(),
                    working_directory: working_directory.clone(),
                    model: model.clone(),
                    allowed_tools: allowed_tools.clone(),
                    mcp_connections: mcp_connections.clone(),
                    max_turns: max_turns.unwrap_or(50),
                    timeout: std::time::Duration::from_secs(timeout_seconds.unwrap_or(600)),
                };
                self.clone()
                    .launch_and_await_remote_agent(
                        task_id,
                        task_name,
                        auto_fix_on_failure,
                        catch_up,
                        spec,
                    )
                    .await;
                return;
            }
            ScheduledTaskType::Script {
                command,
                working_directory,
                timeout_seconds,
            } => {
                // Plan `2026-09-28-ccfg-bundle-parity-bound-outruns-runner-train-latency`
                // Phase 4: run the command in-binary; success is its exit code.
                let spec = crate::scheduler_script::ScriptSpec {
                    task_name: task_name.clone(),
                    execution_id: String::new(), // stamped by launch_and_await_script
                    command: command.clone(),
                    working_directory: working_directory.clone(),
                    timeout: crate::scheduler_script::effective_timeout(*timeout_seconds),
                };
                self.clone()
                    .launch_and_await_script(
                        task_id,
                        task_name,
                        auto_fix_on_failure,
                        catch_up,
                        spec,
                    )
                    .await;
                return;
            }
            ScheduledTaskType::Command {
                program,
                args,
                working_directory,
                timeout_seconds,
                output,
                detach,
            } => {
                // Plan `2026-09-13-move-fleet-scheduling-into-qontinui` Phase 2:
                // exec the argv in-binary on THIS async arm, so a long command
                // never stalls the tick's serial walk of due tasks.
                let spec = crate::scheduler_command::CommandSpec::from_fields(
                    &task_name,
                    program,
                    args,
                    working_directory.as_deref(),
                    *timeout_seconds,
                    *output,
                    *detach,
                );
                self.clone()
                    .launch_and_await_command(
                        task_id,
                        task_name,
                        auto_fix_on_failure,
                        catch_up,
                        spec,
                    )
                    .await;
                return;
            }
            _ => {}
        }

        // === Sync (launch-blocks-until-complete) paths ===
        let mut record = <TaskExecutionRecord as TaskExecutionRecordExt>::new();
        if let Some(ref ctx) = catch_up {
            ctx.apply(&mut record);
        }

        let result = match &task.task {
            ScheduledTaskType::Workflow {
                workflow_name,
                config_path,
                monitor_index,
                workflow_id: _, // handled above
            } => {
                self.execute_workflow(workflow_name, config_path.as_deref(), *monitor_index)
                    .await
            }
            ScheduledTaskType::Watcher { watcher_id } => self.execute_watcher(watcher_id).await,
            ScheduledTaskType::BackgroundCapture {
                monitor_index: _,
                capture_interval_secs,
                capture_on_focus_change: _,
            } => {
                // BackgroundCapture is a long-running service, not a one-shot task.
                // The scheduler creates and starts it; it runs until stopped.
                warn!(
                    "Scheduler: BackgroundCapture is a long-running service (interval={}s). \
                     Use the BackgroundCaptureService API to start/stop.",
                    capture_interval_secs
                );
                Ok((true, None))
            }
            // Async task types are handled by the launch_and_poll branch above
            // and return early; the compiler still needs them in this match.
            ScheduledTaskType::Prompt { .. }
            | ScheduledTaskType::AutoFix { .. }
            | ScheduledTaskType::RemoteAgent { .. }
            | ScheduledTaskType::Script { .. }
            | ScheduledTaskType::Command { .. } => unreachable!(
                "Async task types must be handled by the launch_and_poll dispatch above"
            ),
        };

        self.finalize_sync_execution(
            &task_id,
            &task_name,
            auto_fix_on_failure,
            &mut record,
            result,
        )
        .await;
    }

    /// Shared post-processing for synchronous task-type executions.
    ///
    /// Phase C semantics:
    /// - `Err(_)` is treated as a **launch failure** — the synchronous
    ///   launchers (`execute_workflow`, `execute_watcher`) only return
    ///   `Err(_)` when the start path itself fails (HTTP error, config
    ///   load failure, watcher-not-found, etc.), all of which happen
    ///   before any runtime work. We mark the record `LaunchFailed`,
    ///   bump `consecutive_launch_failures`, and push `next_run` out by
    ///   the exponential backoff (capped at 24h).
    /// - `Ok((false, _))` is a runtime failure (the task started but
    ///   reported failure) — recorded as `Failed`, schedule untouched,
    ///   `auto_fix_on_failure` fires as before.
    /// - `Ok((_, _))` resets the launch-failure counter (a task that
    ///   *did* launch cleanly clears the streak even if the runtime
    ///   reports failure — the start path worked, the streak is
    ///   specifically "couldn't even start").
    async fn finalize_sync_execution(
        &self,
        task_id: &str,
        task_name: &str,
        auto_fix_on_failure: bool,
        record: &mut TaskExecutionRecord,
        result: Result<(bool, Option<String>), String>,
    ) {
        let mut launch_failed = false;
        match result {
            Ok((success, session_id)) => {
                record.session_id = session_id;
                record.complete(success, None);
                info!(
                    "Scheduler: Task '{}' completed (success: {})",
                    task_name, success
                );

                // The launch path returned Ok — clear any prior backoff
                // streak. We do this whether or not the runtime
                // succeeded; backoff is for "couldn't even start," not
                // "started but failed."
                self.clear_launch_failure_counter(task_id).await;

                if !success && auto_fix_on_failure {
                    info!(
                        "Scheduler: Triggering auto-fix for failed task '{}'",
                        task_name
                    );
                    if let Ok(session_id) = self.launch_auto_fix(true, false).await {
                        record.mark_auto_fix_triggered(session_id);
                    }
                }
            }
            Err(e) => {
                // Sync launchers only produce Err on pre-runtime failures
                // (HTTP errors, load_config failure, missing watcher,
                // etc.). Treat as LaunchFailed and trigger backoff.
                record.mark_launch_failed(Some(e.clone()));
                launch_failed = true;
                error!("Scheduler: Task '{}' failed to launch: {}", task_name, e);

                if auto_fix_on_failure {
                    info!(
                        "Scheduler: Triggering auto-fix for failed task '{}'",
                        task_name
                    );
                    if let Ok(session_id) = self.launch_auto_fix(true, false).await {
                        record.mark_auto_fix_triggered(session_id);
                    }
                }
            }
        }

        if let Ok(pg) = self.pg() {
            if let Err(e) = pg.insert_execution_record(task_id, record).await {
                error!("Failed to record execution: {}", e);
            }
            if let Err(e) = pg
                .update_task_last_run(task_id, Some(&record.execution_id))
                .await
            {
                error!("Failed to update task last_run: {}", e);
            }
        } else {
            error!("PG not configured, cannot record execution for {}", task_id);
        }

        if launch_failed {
            self.apply_launch_failure_backoff(task_id, task_name).await;
        } else {
            self.update_task_next_run_db(task_id).await;
        }

        {
            let mut running = self.running_tasks.write().await;
            running.retain(|id| id != task_id);
        }
    }

    /// Compute and persist the launch-failure backoff for a task.
    ///
    /// Loads the latest task row from PG, increments the in-memory
    /// `consecutive_launch_failures`, computes the backoff via
    /// [`ScheduledTaskExt::launch_failure_backoff`], and pushes
    /// `next_run` to `max(normal_next_run, now + backoff)`. The "max"
    /// guarantees a small backoff (e.g. 60s) doesn't pull a cron's
    /// natural fire time *earlier* than it would otherwise be.
    ///
    /// The counter is persisted via [`PgDb::update_task_launch_failure_counter`]
    /// and `next_run` via [`PgDb::update_task_next_run`] — separate writes
    /// so a transient PG error on one doesn't roll back the other.
    async fn apply_launch_failure_backoff(&self, task_id: &str, task_name: &str) {
        let pg = match self.pg() {
            Ok(pg) => pg,
            Err(e) => {
                error!(
                    "apply_launch_failure_backoff: PG unavailable for {}: {}",
                    task_id, e
                );
                return;
            }
        };

        let mut task = match pg.get_scheduled_task(task_id).await {
            Ok(Some(t)) => t,
            Ok(None) => {
                error!("apply_launch_failure_backoff: task {} not found", task_id);
                return;
            }
            Err(e) => {
                error!(
                    "apply_launch_failure_backoff: failed to load task {}: {}",
                    task_id, e
                );
                return;
            }
        };

        let read_modified_at = task.modified_at.clone();
        task.record_launch_failure();
        let failures = task.consecutive_launch_failures;
        let backoff = task.launch_failure_backoff();

        let now = Utc::now();
        let zone = self.schedule_zone().await;
        // An unusable task zone stores NO next run at all — not now+backoff:
        // the task must not fire again until its timezone is corrected (the
        // same rule every other next_run site applies).
        let next_run = match compute_task_next_run(&task, now, zone) {
            Ok(normal_next) => compute_launch_failed_next_run(normal_next, backoff, now),
            Err(e) => {
                error!(
                    "apply_launch_failure_backoff: task {task_id} has an unusable {e}; \
                     storing no next run (no backoff retry) until it is corrected"
                );
                None
            }
        };
        let backoff_seconds = backoff.map(|d| d.num_seconds()).unwrap_or(0);
        warn!(
            task_id = %task_id,
            task_name = %task_name,
            failures = failures,
            backoff_seconds = backoff_seconds,
            next_run = ?next_run,
            "scheduler launch failed; backing off"
        );

        if let Err(e) = pg
            .update_task_launch_failure_counter(task_id, failures)
            .await
        {
            error!(
                "Failed to persist launch_failure counter for {}: {}",
                task_id, e
            );
        }

        let next_run_str = next_run.map(|dt| dt.to_rfc3339());
        match pg
            .update_task_next_run(task_id, next_run_str.as_deref(), &read_modified_at)
            .await
        {
            Ok(true) => {}
            Ok(false) => debug!("backoff next_run for task {task_id} left to a concurrent edit"),
            Err(e) => error!("Failed to update next_run after launch failure: {}", e),
        }
    }

    /// Reset the launch-failure counter for a task (no-op if already 0).
    /// Called the first time a task's launch path returns `Ok(...)` — i.e.
    /// the underlying session/run started cleanly. Runtime failures during
    /// execution are not counted as launch failures, so this also runs on
    /// `Ok((false, _))` (a started-but-failed sync task).
    async fn clear_launch_failure_counter(&self, task_id: &str) {
        let pg = match self.pg() {
            Ok(pg) => pg,
            Err(_) => return,
        };

        // Skip the write if the counter is already zero — avoids needless
        // PG round-trips on every successful launch.
        match pg.get_scheduled_task(task_id).await {
            Ok(Some(t)) => {
                if t.consecutive_launch_failures == 0 {
                    return;
                }
            }
            Ok(None) => return,
            Err(e) => {
                warn!(
                    "clear_launch_failure_counter: failed to load task {}: {}",
                    task_id, e
                );
                return;
            }
        }

        info!(
            task_id = %task_id,
            "scheduler launch succeeded; resetting failure counter"
        );

        if let Err(e) = pg.update_task_launch_failure_counter(task_id, 0).await {
            warn!(
                "Failed to reset launch_failure counter for {}: {}",
                task_id, e
            );
        }
    }

    /// Generic launch-and-poll for async task types.
    ///
    /// Drives the lifecycle:
    /// 1. Run the provided launch future, which kicks off the underlying
    ///    work (via HTTP) and returns a `task_run_id`.
    /// 2. INSERT a `Running` `scheduler_history` row immediately so the UI
    ///    reflects the in-flight execution.
    /// 3. Spawn a detached poller that watches `task_runs.status` and
    ///    UPDATEs the row when the run leaves `running`. The poller also
    ///    fires `auto_fix_on_failure` if configured and clears the entry
    ///    from `running_tasks` so concurrent-task quotas stay accurate.
    ///
    /// If the launch itself fails, the lifecycle short-circuits to a failed
    /// row (no poller is spawned).
    async fn launch_and_poll(
        self: Arc<Self>,
        task_id: String,
        task_name: String,
        auto_fix_on_failure: bool,
        catch_up: Option<CatchUpContext>,
        launch_fut: std::pin::Pin<
            Box<dyn std::future::Future<Output = Result<String, String>> + Send>,
        >,
    ) {
        let mut record = <TaskExecutionRecord as TaskExecutionRecordExt>::new();
        if let Some(ref ctx) = catch_up {
            ctx.apply(&mut record);
        }
        let execution_id = record.execution_id.clone();

        let launch = launch_fut.await;

        match launch {
            Ok(task_run_id) => {
                record.session_id = Some(task_run_id.clone());
                info!(
                    "Scheduler: launched task '{}' (task_run_id={})",
                    task_name, task_run_id
                );

                if let Ok(pg) = self.pg() {
                    if let Err(e) = pg.insert_execution_record(&task_id, &record).await {
                        error!("Failed to insert initial running execution record: {}", e);
                    }
                    if let Err(e) = pg
                        .update_task_last_run(&task_id, Some(&record.execution_id))
                        .await
                    {
                        error!("Failed to update task last_run: {}", e);
                    }
                }

                // The launch HTTP call returned Ok with a session/run id —
                // the task is now actually running. Clear any prior
                // launch-failure streak before kicking off the poller.
                // Phase C: this is "first successful start" per the plan.
                self.clear_launch_failure_counter(&task_id).await;

                let service = self.clone();
                tokio::spawn(async move {
                    service
                        .poll_task_run_to_completion(
                            task_id,
                            task_name,
                            execution_id,
                            task_run_id,
                            record,
                            auto_fix_on_failure,
                        )
                        .await;
                });
            }
            Err(e) => {
                self.record_launch_failure(&task_id, &task_name, record, auto_fix_on_failure, e)
                    .await;
            }
        }
    }

    /// The launch path itself failed (HTTP error, missing session_id in the
    /// response, a spawn refusal, a missing working directory, …) — a
    /// LaunchFailed, not a runtime Failed. Records it so the backoff path
    /// fires. Shared by the poll path and the in-binary RemoteAgent path.
    async fn record_launch_failure(
        &self,
        task_id: &str,
        task_name: &str,
        mut record: TaskExecutionRecord,
        auto_fix_on_failure: bool,
        error: String,
    ) {
        record.mark_launch_failed(Some(error.clone()));
        error!(
            "Scheduler: task '{}' failed to launch: {}",
            task_name, error
        );

        if auto_fix_on_failure {
            if let Ok(session_id) = self.launch_auto_fix(true, false).await {
                record.mark_auto_fix_triggered(session_id);
            }
        }

        if let Ok(pg) = self.pg() {
            if let Err(err) = pg.insert_execution_record(task_id, &record).await {
                error!("Failed to record launch-failure execution: {}", err);
            }
            if let Err(err) = pg
                .update_task_last_run(task_id, Some(&record.execution_id))
                .await
            {
                error!("Failed to update task last_run: {}", err);
            }
        }

        self.apply_launch_failure_backoff(task_id, task_name).await;

        let mut running = self.running_tasks.write().await;
        running.retain(|id| id != task_id);
    }

    /// Launch a `RemoteAgent` task through the runner's own spawn seam and
    /// AWAIT the spawned `claude` child (Phase 5b of plan
    /// `2026-09-13-nightly-return-to-main-sweep`).
    ///
    /// Same lifecycle as [`Self::launch_and_poll`] — a `Running` history row
    /// the moment the child exists, `last_run` stamped, the launch-failure
    /// streak cleared, and a detached task that settles the row — but the
    /// completion signal is the child's exit rather than a `task_runs` poll,
    /// so a scheduled session that finishes cleanly is recorded as a success
    /// instead of being auto-failed by the zombie sweep (Phase 0.1's measured
    /// defect). The child's exit code and the task's `timeout_seconds` decide
    /// the outcome; see [`crate::scheduler_remote_agent`].
    async fn launch_and_await_remote_agent(
        self: Arc<Self>,
        task_id: String,
        task_name: String,
        auto_fix_on_failure: bool,
        catch_up: Option<CatchUpContext>,
        mut spec: crate::scheduler_remote_agent::RemoteAgentSpec,
    ) {
        let mut record = <TaskExecutionRecord as TaskExecutionRecordExt>::new();
        if let Some(ref ctx) = catch_up {
            ctx.apply(&mut record);
        }
        let execution_id = record.execution_id.clone();
        spec.execution_id = execution_id.clone();

        // The bound API port, for the session's `.mcp.json` proxy shape —
        // `None` (fail-closed) when no AppState is managed, exactly as the
        // gate-continuation spawn passes it.
        let bound_port = self
            .app_state
            .as_ref()
            .map(|s| crate::mcp::types::runner_api_port(s));

        let relaunch = crate::scheduler_limit_relaunch::RelaunchCtx {
            spec: spec.clone(),
            bound_port,
            catch_up,
        };
        let launched = crate::scheduler_remote_agent::launch(spec, bound_port, None).await;
        self.settle_launched_child(
            "RemoteAgent",
            task_id,
            task_name,
            auto_fix_on_failure,
            record,
            launched,
            Some(relaunch),
        )
        .await;
    }

    /// Launch a `Script` task (a shell command, no Claude session) and AWAIT
    /// it. Phase 4 of plan
    /// `2026-09-28-ccfg-bundle-parity-bound-outruns-runner-train-latency`:
    /// success is the command's exit code (0), a timeout is a failure, and the
    /// recording path is the same one `RemoteAgent` uses.
    async fn launch_and_await_script(
        self: Arc<Self>,
        task_id: String,
        task_name: String,
        auto_fix_on_failure: bool,
        catch_up: Option<CatchUpContext>,
        mut spec: crate::scheduler_script::ScriptSpec,
    ) {
        let mut record = <TaskExecutionRecord as TaskExecutionRecordExt>::new();
        if let Some(ref ctx) = catch_up {
            ctx.apply(&mut record);
        }
        spec.execution_id = record.execution_id.clone();
        let launched = crate::scheduler_script::launch(spec).await;
        self.settle_launched_child(
            "Script",
            task_id,
            task_name,
            auto_fix_on_failure,
            record,
            launched,
            None,
        )
        .await;
    }

    /// Launch a `Command` task in-binary (plan
    /// `2026-09-13-move-fleet-scheduling-into-qontinui` Phase 2) and settle
    /// its row from the program's exit — or, for `detach`, as launched.
    ///
    /// The fire-time policy check runs HERE, against [`Self::command_policy`]
    /// read NOW, before anything is spawned. A denial is
    /// [`Self::record_policy_denial`]: no spawn, no auto-fix, no backoff.
    /// ([`crate::scheduler_command::launch`] evaluates the same policy again,
    /// so no caller of it can skip the check.)
    async fn launch_and_await_command(
        self: Arc<Self>,
        task_id: String,
        task_name: String,
        auto_fix_on_failure: bool,
        catch_up: Option<CatchUpContext>,
        spec: crate::scheduler_command::CommandSpec,
    ) -> CommandDispatch {
        let mut record = <TaskExecutionRecord as TaskExecutionRecordExt>::new();
        if let Some(ref ctx) = catch_up {
            ctx.apply(&mut record);
        }
        let policy = (self.command_policy)();
        if let Err(reason) =
            crate::scheduler_command::evaluate_policy(&policy, &spec.program, &spec.args)
        {
            let row = self
                .record_policy_denial(&task_id, &task_name, record, reason)
                .await;
            return CommandDispatch::PolicyDenied(row);
        }
        let launched = crate::scheduler_command::launch(spec, &policy).await;
        match self
            .settle_launched_child(
                "Command",
                task_id,
                task_name,
                auto_fix_on_failure,
                record,
                launched,
                None,
            )
            .await
        {
            Some(handle) => CommandDispatch::Settling(handle),
            None => CommandDispatch::LaunchFailed,
        }
    }

    /// Record a `Command` fire the security policy denied: a `Failed` row
    /// reading `policy denied: <reason>`, nothing spawned, and the slot
    /// released. Deliberately NOT a launch failure's consequences:
    ///
    /// - **no auto-fix** — an AI session cannot fix a policy denial; only the
    ///   operator's policy setting or the task can change the verdict;
    /// - **no launch-failure backoff** — the next run stays on the task's own
    ///   cadence, so a relaxed policy is picked up at the next slot, and the
    ///   launch-failure streak is left as it was.
    async fn record_policy_denial(
        &self,
        task_id: &str,
        task_name: &str,
        mut record: TaskExecutionRecord,
        reason: String,
    ) -> TaskExecutionRecord {
        let message = format!("policy denied: {reason}");
        warn!(
            "Scheduler: Command task '{}' not run: {}",
            task_name, message
        );
        record.complete(false, Some(message));
        if let Ok(pg) = self.pg() {
            if let Err(e) = pg.insert_execution_record(task_id, &record).await {
                error!("Failed to record policy-denied execution: {}", e);
            }
            if let Err(e) = pg
                .update_task_last_run(task_id, Some(&record.execution_id))
                .await
            {
                error!("Failed to update task last_run: {}", e);
            }
        }
        self.update_task_next_run_db(task_id).await;
        let mut running = self.running_tasks.write().await;
        running.retain(|id| id != task_id);
        record
    }

    /// Shared tail of the in-binary child launchers (`RemoteAgent`, `Script`,
    /// `Command`):
    /// record the `Running` row the moment the child exists, clear the
    /// launch-failure streak, and settle the row from the child's outcome via
    /// [`Self::settle_attempts`]. A launch `Err` is a LaunchFailed.
    ///
    /// `relaunch` is `Some` for a `RemoteAgent` run: what a limit-hit relaunch
    /// needs. Returns the detached settle task's handle (the scheduler drops
    /// it; tests await it), `None` on a launch failure.
    #[allow(clippy::too_many_arguments)]
    async fn settle_launched_child(
        self: Arc<Self>,
        kind: &'static str,
        task_id: String,
        task_name: String,
        auto_fix_on_failure: bool,
        mut record: TaskExecutionRecord,
        launched: Result<crate::scheduler_remote_agent::RemoteAgentLaunch, String>,
        relaunch: Option<crate::scheduler_limit_relaunch::RelaunchCtx>,
    ) -> Option<tokio::task::JoinHandle<Settlement>> {
        match launched {
            Ok(launch) => {
                self.record_child_started(
                    kind,
                    &task_id,
                    &task_name,
                    &mut record,
                    &launch.session_id,
                    &launch.workdir,
                    launch.log_path.as_deref(),
                )
                .await;
                let service = self.clone();
                Some(tokio::spawn(async move {
                    service
                        .settle_attempts(
                            kind,
                            task_id,
                            task_name,
                            auto_fix_on_failure,
                            record,
                            launch,
                            relaunch,
                        )
                        .await
                }))
            }
            Err(e) => {
                self.record_launch_failure(&task_id, &task_name, record, auto_fix_on_failure, e)
                    .await;
                None
            }
        }
    }

    /// The child exists: insert its `Running` row, stamp `last_run`, and clear
    /// the launch-failure streak ("first successful start").
    async fn record_child_started(
        &self,
        kind: &'static str,
        task_id: &str,
        task_name: &str,
        record: &mut TaskExecutionRecord,
        // The launch's identity, by its fields: a `&RemoteAgentLaunch` held
        // across an await would make the settle task non-`Send` (its
        // completion future is `Send` but not `Sync`).
        session_id: &str,
        workdir: &str,
        log_path: Option<&std::path::Path>,
    ) {
        if !session_id.is_empty() {
            record.session_id = Some(session_id.to_string());
        }
        info!(
            "Scheduler: launched {} task '{}' in-binary (session_id={:?}, cwd={}, log={:?})",
            kind, task_name, session_id, workdir, log_path
        );

        if let Ok(pg) = self.pg() {
            if let Err(e) = pg.insert_execution_record(task_id, record).await {
                error!("Failed to insert initial running execution record: {}", e);
            }
            if let Err(e) = pg
                .update_task_last_run(task_id, Some(&record.execution_id))
                .await
            {
                error!("Failed to update task last_run: {}", e);
            }
        }

        self.clear_launch_failure_counter(task_id).await;
    }

    /// Await the child and settle its row. A `RemoteAgent` attempt that died
    /// on a CONFIRMED account limit (`outcome.rate_limited`, and a cooldown
    /// the probe, a banner reset or a specific banner vouches for) is NOT
    /// handed to [`Self::finalize_async_execution`]: its account is cooled
    /// until its reset, its row is closed with the limit error, and the slot
    /// is relaunched as a NEW execution (own row, own log) under exactly the
    /// account [`decide`] chose, never re-picked — or, when no account
    /// remains, the row also says why ([`RelaunchDecision::message`]) and
    /// `next_run` moves only to a KNOWN reset ([`next_run_after_limit`]). A
    /// limited attempt never launches an auto-fix session: auto-fix would
    /// spawn into the same exhausted pool.
    ///
    /// A catch-all limit phrase nothing confirms is a plain failure: nothing
    /// cooled, nothing relaunched, and the row says the phrase was seen.
    ///
    /// [`RelaunchDecision::message`]: crate::scheduler_limit_relaunch::RelaunchDecision::message
    /// [`decide`]: crate::scheduler_limit_relaunch::decide
    #[allow(clippy::too_many_arguments)]
    async fn settle_attempts(
        self: Arc<Self>,
        kind: &'static str,
        task_id: String,
        task_name: String,
        auto_fix_on_failure: bool,
        mut record: TaskExecutionRecord,
        mut launch: crate::scheduler_remote_agent::RemoteAgentLaunch,
        relaunch: Option<crate::scheduler_limit_relaunch::RelaunchCtx>,
    ) -> Settlement {
        use crate::scheduler_limit_relaunch::{decide, RelaunchDecision};

        let mut settlement = Settlement::default();
        let mut tried: Vec<String> = Vec::new();
        let mut known_resets: std::collections::HashMap<String, DateTime<Utc>> =
            std::collections::HashMap::new();
        let mut attempts = 0usize;
        loop {
            attempts += 1;
            let started = tokio::time::Instant::now();
            let outcome = launch.completion.await;
            info!(
                "Scheduler: {} task '{}' child ended (success={}, exit_code={:?}, timed_out={}, rate_limited={}, took {:?})",
                kind,
                task_name,
                outcome.success,
                outcome.exit_code,
                outcome.timed_out,
                outcome.rate_limited.is_some(),
                started.elapsed()
            );
            let execution_id = record.execution_id.clone();

            let Some(limited) = outcome.rate_limited.clone() else {
                let row = self
                    .finalize_async_execution(
                        task_id,
                        task_name,
                        execution_id,
                        record,
                        outcome.success,
                        outcome.error,
                        auto_fix_on_failure,
                    )
                    .await;
                settlement.rows.push(row);
                return settlement;
            };

            // Cool the account THIS child ran under, until its real reset.
            let cooled = match limited.account.as_deref() {
                Some(dir) => Some(self.limit_recovery.cool(dir, &limited.hit).await),
                None => None,
            };
            let confirmed = match &cooled {
                Some(c) => c.cooling.is_some(),
                // Nothing to probe: only the banner itself can confirm.
                None => limited.hit.is_specific() || limited.hit.banner_reset.is_some(),
            };
            if !confirmed {
                let error = format!(
                    "scheduled session exited with code {} (the usage-limit phrase '{}' appeared \
                     in its log, but neither the usage probe nor a banner reset confirmed it)",
                    outcome
                        .exit_code
                        .map_or_else(|| "UNKNOWN".to_string(), |c| c.to_string()),
                    limited.hit.pattern
                );
                let row = self
                    .finalize_async_execution(
                        task_id,
                        task_name,
                        execution_id,
                        record,
                        false,
                        Some(error),
                        auto_fix_on_failure,
                    )
                    .await;
                settlement.rows.push(row);
                return settlement;
            }
            let known = cooled
                .as_ref()
                .and_then(|c| c.cooling.as_ref())
                .and_then(|c| c.known_reset());
            if let Some(dir) = limited.account.as_deref() {
                settlement.cooled.push(dir.to_string());
                if !tried.iter().any(|t| t == dir) {
                    tried.push(dir.to_string());
                }
                if let Some(t) = known {
                    known_resets.insert(dir.to_string(), t);
                }
            }
            let mut error = crate::scheduler_remote_agent::limit_error(
                limited.account.as_deref(),
                known.or(limited.hit.banner_reset),
            );

            let (ctx, probe, dir) = match (&relaunch, cooled, limited.account.as_deref()) {
                (Some(ctx), Some(cooled), Some(dir)) => (ctx, cooled.probe, dir),
                // An ambient-account child cooled nothing, so a relaunch
                // would land on the same account: the slot ends here, on its
                // cron cadence (no known reset to schedule against).
                _ => {
                    let row = self
                        .finalize_limited_execution(&task_id, &execution_id, record, error, None)
                        .await;
                    settlement.rows.push(row);
                    return settlement;
                }
            };

            // Every attempt added one distinct account to `tried` (the limited
            // dir on the first, the decided account before each relaunch), so
            // the attempts bound in `decide` can never trip with one left.
            debug_assert!(
                tried.len() >= attempts,
                "tried ({tried:?}) must grow by one distinct account per attempt ({attempts})"
            );
            let roster = self.limit_recovery.roster(&probe, &tried);
            let decision = decide(&roster, &tried, attempts, &known_resets, Utc::now());
            if let RelaunchDecision::Relaunch { account } = &decision {
                // The tick's drain-gate and enabled checks ran before attempt 1,
                // possibly long ago. A drain, a disable or a delete that landed
                // since must still stop a NEW session, exactly as at the tick:
                // the slot ends here on its cron cadence.
                if let Some(hold) = self.relaunch_hold(&task_id).await {
                    error.push_str("; relaunch held: ");
                    error.push_str(&hold);
                    warn!("Scheduler: {} task '{}': {}", kind, task_name, error);
                    let row = self
                        .finalize_limited_execution(&task_id, &execution_id, record, error, None)
                        .await;
                    settlement.rows.push(row);
                    return settlement;
                }
                record.complete(false, Some(error));
                self.write_completed_row(&execution_id, &record).await;
                settlement.rows.push(record);

                let mut next = <TaskExecutionRecord as TaskExecutionRecordExt>::new();
                if let Some(ref c) = ctx.catch_up {
                    c.apply(&mut next);
                }
                let mut spec = ctx.spec.clone();
                spec.execution_id = next.execution_id.clone();
                // Termination by construction: the decided account is TRIED
                // from the moment it is spawned onto, whatever dir the child
                // later reports. `decide` never picks a tried account, so every
                // attempt adds one distinct account and the attempts bound
                // cannot stop the slot while an untried account is left.
                if !tried.iter().any(|t| t == account) {
                    tried.push(account.clone());
                }
                info!(
                    "Scheduler: {} task '{}' hit an account limit; relaunching the slot on {} (attempt {}, tried: {:?})",
                    kind,
                    task_name,
                    account,
                    attempts + 1,
                    tried
                );
                match self
                    .limit_recovery
                    .relaunch_on(spec, ctx.bound_port, account.clone())
                    .await
                {
                    Ok(l) => {
                        self.record_child_started(
                            kind,
                            &task_id,
                            &task_name,
                            &mut next,
                            &l.session_id,
                            &l.workdir,
                            l.log_path.as_deref(),
                        )
                        .await;
                        record = next;
                        launch = l;
                        continue;
                    }
                    Err(e) => {
                        // A relaunch that cannot start is a LaunchFailed,
                        // backed off as any other. No auto-fix: the cause is a
                        // starved account pool, not a code defect.
                        let mut failed = next.clone();
                        failed.mark_launch_failed(Some(e.clone()));
                        settlement.rows.push(failed);
                        self.record_launch_failure(&task_id, &task_name, next, false, e)
                            .await;
                        return settlement;
                    }
                }
            }

            // The decision's suffix is rendered INSIDE the finalize, after the
            // `next_run` write, against the override that write actually
            // stored — never before it (the row must not claim a time
            // `next_run` does not hold).
            let row = self
                .finalize_limited_execution(
                    &task_id,
                    &execution_id,
                    record,
                    error,
                    Some((&decision, dir)),
                )
                .await;
            settlement.rows.push(row);
            settlement.decision = Some(decision);
            return settlement;
        }
    }

    /// Why a limited slot must NOT be relaunched now, re-read at the moment of
    /// the relaunch: the coord drain gate stopped allowing autonomous spawns,
    /// or the task was disabled or deleted while its attempt ran. `None` lets
    /// the relaunch proceed. A task row that cannot be read (no PG, a read
    /// error) does not hold it: the tick already admitted this slot, and the
    /// relaunch is bounded by the roster size.
    async fn relaunch_hold(&self, task_id: &str) -> Option<String> {
        if let Some(hold) = self.limit_recovery.drain_hold(task_id) {
            return Some(hold);
        }
        let pg = self.pg().ok()?;
        match pg.get_scheduled_task(task_id).await {
            Ok(Some(t)) if !t.enabled => Some("the task was disabled".to_string()),
            Ok(None) => Some("the task was deleted".to_string()),
            Ok(Some(_)) => None,
            Err(e) => {
                warn!("relaunch_hold: could not re-read task {task_id}: {e}");
                None
            }
        }
    }

    /// UPDATE a settled row (no-op without PG).
    async fn write_completed_row(&self, execution_id: &str, record: &TaskExecutionRecord) {
        if let Ok(pg) = self.pg() {
            if let Err(e) = pg.update_execution_record(execution_id, record).await {
                error!("Failed to update execution record on completion: {}", e);
            }
        }
    }

    /// Close the LAST attempt of a limited slot: `next_run` per
    /// [`next_run_after_limit`] FIRST, then the row as a failure with `error`
    /// plus the decision's suffix rendered against the override that write
    /// actually stored (so the row never names a time `next_run` does not
    /// hold), no auto-fix, and the running slot released. `limited` is the
    /// decision and the dir the last attempt ran under.
    async fn finalize_limited_execution(
        &self,
        task_id: &str,
        execution_id: &str,
        mut record: TaskExecutionRecord,
        mut error: String,
        limited: Option<(&crate::scheduler_limit_relaunch::RelaunchDecision, &str)>,
    ) -> TaskExecutionRecord {
        if let Some(limited) = self.catching_up().get_mut(task_id) {
            *limited = true;
        }
        let decision = limited.map(|(d, _)| d);
        let applied = self.write_next_run_after_limit(task_id, decision).await;
        if let Some((d, dir)) = limited {
            // `None`: no store, the task could not be read, or the write did
            // not land, so nothing of ours is in `next_run` and the row claims
            // no time.
            let applied = applied.flatten();
            if let Some(suffix) = d.message(dir, applied) {
                error.push_str("; ");
                error.push_str(&suffix);
            }
            warn!("Scheduler: task {}: {}", task_id, error);
        }
        record.complete(false, Some(error));
        self.write_completed_row(execution_id, &record).await;
        let mut running = self.running_tasks.write().await;
        running.retain(|id| id != task_id);
        record
    }

    /// Store [`next_run_after_limit`]'s value as the task's `next_run`
    /// (conditional on the task's `modified_at`, like every other next_run
    /// write). Returns the override that value carries ([`limit_override`]:
    /// `Some(None)` means the cron slot stands) only when the write LANDED;
    /// `None` when there is no store, the task could not be read, or the write
    /// did not land ([`override_if_stored`]), so the caller renders only what
    /// it can vouch for.
    async fn write_next_run_after_limit(
        &self,
        task_id: &str,
        decision: Option<&crate::scheduler_limit_relaunch::RelaunchDecision>,
    ) -> Option<Option<DateTime<Utc>>> {
        #[cfg(test)]
        if let Some(stubbed) = self.next_run_write_stub {
            return stubbed;
        }
        let pg = match self.pg() {
            Ok(pg) => pg,
            Err(e) => {
                error!("write_next_run_after_limit: {}", e);
                return None;
            }
        };
        let task = match pg.get_scheduled_task(task_id).await {
            Ok(Some(t)) => t,
            Ok(None) => {
                error!("Task not found for next_run update: {}", task_id);
                return None;
            }
            Err(e) => {
                error!("Failed to load task for next_run update: {}", e);
                return None;
            }
        };
        let zone = self.schedule_zone().await;
        // One `now` for the stored value and the reported override, so the
        // two cannot drift apart.
        let now = Utc::now();
        let applied = limit_override(&task, decision, now, zone);
        let next = next_run_after_limit(&task, decision, now, zone);
        let written = pg
            .update_task_next_run(task_id, next.as_deref(), &task.modified_at)
            .await;
        match &written {
            Ok(true) => {}
            Ok(false) => debug!("next_run for task {task_id} left to a concurrent edit"),
            Err(e) => error!("Failed to update task next_run: {}", e),
        }
        override_if_stored(&written, applied)
    }

    /// Poll `task_runs` until the given workflow leaves the `running` state,
    /// then UPDATE the scheduler_history row with the real outcome. Runs in
    /// a detached tokio task so the scheduler tick loop is not blocked.
    async fn poll_task_run_to_completion(
        self: Arc<Self>,
        task_id: String,
        task_name: String,
        execution_id: String,
        task_run_id: String,
        mut record: TaskExecutionRecord,
        auto_fix_on_failure: bool,
    ) {
        // Poll every 30s. Hard-cap matches MAX_RUNTIME_AUTO_STOP in the
        // zombie sweep — after 24h we stop polling and let the sweep
        // eventually fail the task_run itself.
        const POLL_INTERVAL: tokio::time::Duration = tokio::time::Duration::from_secs(30);
        const MAX_POLL_DURATION: tokio::time::Duration =
            tokio::time::Duration::from_secs(60 * 60 * 24);

        let start = tokio::time::Instant::now();

        let (success, error_message) = loop {
            if self.stop_signal.load(Ordering::SeqCst) {
                break (
                    false,
                    Some("Scheduler stopped while workflow was in-flight".to_string()),
                );
            }

            if start.elapsed() >= MAX_POLL_DURATION {
                warn!(
                    "Scheduler: task_run {} still running after 24h — giving up on polling",
                    task_run_id
                );
                break (
                    false,
                    Some("Polling timed out after 24h; see zombie sweep".to_string()),
                );
            }

            tokio::time::sleep(POLL_INTERVAL).await;

            let pg = match self.pg() {
                Ok(pg) => pg,
                Err(e) => {
                    error!("Scheduler poller: {}", e);
                    break (false, Some(e));
                }
            };

            match pg.get_task_run(&task_run_id).await {
                Ok(Some(tr)) => match tr.status.as_str() {
                    "running" | "pending" => continue,
                    "complete" | "completed" => {
                        break (true, None);
                    }
                    other => {
                        let err = if tr.error_message.is_some() {
                            tr.error_message
                        } else {
                            Some(format!("task_run ended in status '{}'", other))
                        };
                        break (false, err);
                    }
                },
                Ok(None) => {
                    warn!(
                        "Scheduler poller: task_run {} disappeared from DB",
                        task_run_id
                    );
                    break (
                        false,
                        Some(format!(
                            "task_run {} not found — may have been deleted",
                            task_run_id
                        )),
                    );
                }
                Err(e) => {
                    warn!(
                        "Scheduler poller: transient error reading task_run {}: {}",
                        task_run_id, e
                    );
                    // Don't terminate on transient DB errors — just retry.
                    continue;
                }
            }
        };

        info!(
            "Scheduler: task '{}' finished (success: {}, took: {:?})",
            task_name,
            success,
            start.elapsed()
        );
        self.finalize_async_execution(
            task_id,
            task_name,
            execution_id,
            record,
            success,
            error_message,
            auto_fix_on_failure,
        )
        .await;
    }

    /// Settle an async execution's history row once its outcome is known:
    /// complete the record, fire `auto_fix_on_failure`, write the row, recompute
    /// `next_run`, and release the `running_tasks` slot. Shared by the
    /// `task_runs` poller and the in-binary RemoteAgent completion.
    #[allow(clippy::too_many_arguments)]
    async fn finalize_async_execution(
        &self,
        task_id: String,
        task_name: String,
        execution_id: String,
        mut record: TaskExecutionRecord,
        success: bool,
        error_message: Option<String>,
        auto_fix_on_failure: bool,
    ) -> TaskExecutionRecord {
        record.complete(success, error_message);

        if !success && auto_fix_on_failure {
            info!(
                "Scheduler: Triggering auto-fix for failed task '{}'",
                task_name
            );
            // Fire-and-forget: we just record that auto-fix was triggered.
            // The auto-fix run itself will be tracked as its own task_run if
            // it's a primary scheduled AutoFix task; here it's a side effect
            // so we don't poll for its completion.
            if let Ok(session_id) = self.launch_auto_fix(true, false).await {
                record.mark_auto_fix_triggered(session_id);
            }
        }

        self.write_completed_row(&execution_id, &record).await;

        self.update_task_next_run_db(&task_id).await;

        let mut running = self.running_tasks.write().await;
        running.retain(|id| id != &task_id);
        record
    }

    /// Update the next_run time for a task (DB-backed)
    async fn update_task_next_run_db(&self, task_id: &str) {
        let pg = match self.pg() {
            Ok(pg) => pg,
            Err(e) => {
                error!("update_task_next_run_db: {}", e);
                return;
            }
        };
        let task = match pg.get_scheduled_task(task_id).await {
            Ok(Some(t)) => t,
            Ok(None) => {
                error!("Task not found for next_run update: {}", task_id);
                return;
            }
            Err(e) => {
                error!("Failed to load task for next_run update: {}", e);
                return;
            }
        };

        let now = chrono::Utc::now();
        let zone = self.schedule_zone().await;
        let next = task_next_run_rfc3339(&task, now, zone);

        match pg
            .update_task_next_run(task_id, next.as_deref(), &task.modified_at)
            .await
        {
            Ok(true) => {}
            // An edit landed between this read and the write; it recomputed
            // next_run itself, so the edit's value stands.
            Ok(false) => debug!("next_run for task {task_id} left to a concurrent edit"),
            Err(e) => error!("Failed to update task next_run: {}", e),
        }
    }

    /// Execute a workflow task
    async fn execute_workflow(
        &self,
        workflow_name: &str,
        config_path: Option<&str>,
        monitor_index: Option<i32>,
    ) -> Result<(bool, Option<String>), String> {
        info!(
            "Executing workflow '{}' (config: {:?}, monitor: {:?})",
            workflow_name, config_path, monitor_index
        );

        // Build the request to run workflow via HTTP API
        let client = reqwest::Client::new();
        let base_url = self.self_base_url();

        // Load config if specified
        if let Some(path) = config_path {
            let load_response = client
                .post(format!("{}/load-config", base_url))
                .json(&serde_json::json!({
                    "path": path
                }))
                .send()
                .await
                .map_err(|e| format!("Failed to load config: {}", e))?;

            if !load_response.status().is_success() {
                let error_text = load_response.text().await.unwrap_or_default();
                return Err(format!("Failed to load config: {}", error_text));
            }
        }

        // Run the workflow
        let mut request_body = serde_json::json!({
            "workflow_name": workflow_name
        });

        if let Some(monitor) = monitor_index {
            request_body["monitor_index"] = serde_json::json!(monitor);
        }

        let run_response = client
            .post(format!("{}/run-workflow", base_url))
            .json(&request_body)
            .send()
            .await
            .map_err(|e| format!("Failed to run workflow: {}", e))?;

        if !run_response.status().is_success() {
            let error_text = run_response.text().await.unwrap_or_default();
            return Err(format!("Failed to run workflow: {}", error_text));
        }

        // Parse response to get session ID
        let response_json: serde_json::Value = run_response
            .json()
            .await
            .map_err(|e| format!("Failed to parse response: {}", e))?;

        let session_id = response_json
            .get("session_id")
            .and_then(|v| v.as_str())
            .map(String::from);

        // Wait for completion and check success
        // For now, we assume the workflow API handles completion detection
        // The success is determined by the checkpoint file
        let success = response_json
            .get("success")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);

        Ok((success, session_id))
    }

    /// Launch a unified workflow via HTTP and return its `task_run_id`.
    ///
    /// The endpoint is non-blocking: it spawns the workflow in the
    /// background and returns immediately with a `task_run_id`. Callers that
    /// need the final outcome must poll the task_run's status afterwards
    /// (see `poll_task_run_to_completion`).
    async fn launch_unified_workflow(
        &self,
        workflow_id: &str,
        monitor_index: Option<i32>,
    ) -> Result<String, String> {
        info!(
            "Launching unified workflow '{}' (monitor: {:?})",
            workflow_id, monitor_index
        );

        let mut request_body = serde_json::json!({});
        if let Some(monitor) = monitor_index {
            request_body["monitor_index"] = serde_json::json!(monitor);
        }

        let (status, response_json) = self
            .post_self(
                &format!("/unified-workflows/{}/run", workflow_id),
                request_body,
            )
            .await
            .map_err(|e| format!("Failed to run unified workflow: {}", e))?;

        if !(200..300).contains(&status) {
            return Err(format!("Failed to run unified workflow: {}", response_json));
        }

        let launched = response_json
            .get("success")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);

        if !launched {
            return Err(format!(
                "Launch endpoint reported failure: {}",
                response_json
            ));
        }

        response_json
            .get("data")
            .and_then(|d| d.get("task_run_id"))
            .and_then(|v| v.as_str())
            .map(String::from)
            .ok_or_else(|| "Launch endpoint reported success but omitted task_run_id".to_string())
    }

    /// Launch a prompt and return the resulting `session_id` (which is also
    /// the `task_run_id` — see `mcp/ai_session.rs`'s `run_prompt` handler).
    /// The actual prompt execution runs in the background; callers must poll
    /// `task_runs.status` to learn the real outcome.
    async fn launch_prompt(
        &self,
        prompt_id: &str,
        max_sessions: Option<u32>,
    ) -> Result<String, String> {
        info!(
            "Launching prompt '{}' (max_sessions: {:?})",
            prompt_id, max_sessions
        );

        let request_body = saved_prompt_run_request(prompt_id, max_sessions);

        // The runner registers ONE prompt-run route, `POST /prompts/run`
        // (`mcp/ai_session.rs`), which runs a saved prompt when the body names
        // its `prompt_id`. This used to POST `/prompts/{id}/run`, which no
        // router registers, so every scheduled Prompt task failed to launch.
        let (status, response_json) = self
            .post_self(RUN_PROMPT_PATH, request_body)
            .await
            .map_err(|e| format!("Failed to run prompt: {}", e))?;

        if !(200..300).contains(&status) {
            return Err(format!("Failed to run prompt: {}", response_json));
        }

        run_prompt_session_id(&response_json)
            .ok_or_else(|| "Prompt run endpoint omitted session_id".to_string())
    }

    /// Launch an auto-fix run via the ad-hoc prompts endpoint and return the
    /// `session_id`. Same non-blocking semantics as `launch_prompt`.
    async fn launch_auto_fix(
        &self,
        check_findings: bool,
        _force_run: bool,
    ) -> Result<String, String> {
        info!("Launching auto-fix (check_findings: {})", check_findings);

        let prompt = if check_findings {
            r#"You are in auto-fix mode. Check for any auto-fixable findings (code_bug, security, test_issue, documentation) and fix them.

Instructions:
1. Review the current findings in the Issues/All Findings pages
2. For each auto-fixable finding, make the necessary code fixes
3. Output findings with [FINDING:category:severity] markers
4. Include Resolution: field for each fixed finding

Auto-fixable categories:
- code_bug: Fix actual code bugs
- security: Fix security vulnerabilities
- test_issue: Fix test code problems
- documentation: Fix documentation issues

After making fixes, run tests if applicable to verify the fixes work."#
                .to_string()
        } else {
            "Run auto-fix on any detected issues.".to_string()
        };

        let request_body = serde_json::json!({
            "name": "scheduled-auto-fix",
            "content": prompt,
            "display_prompt": "Scheduler: Auto-Fix",
            "timeout_seconds": 600,
            "max_sessions": 1
        });

        let (status, response_json) = self
            .post_self(RUN_PROMPT_PATH, request_body)
            .await
            .map_err(|e| format!("Failed to trigger auto-fix: {}", e))?;

        if !(200..300).contains(&status) {
            return Err(format!("Failed to trigger auto-fix: {}", response_json));
        }

        run_prompt_session_id(&response_json)
            .ok_or_else(|| "Auto-fix run endpoint omitted session_id".to_string())
    }

    /// Atomically mark `task_id` running: `false` (and no change) when it
    /// already is.
    pub(crate) async fn try_mark_running(&self, task_id: &str) -> bool {
        let mut running = self.running_tasks.write().await;
        if running.iter().any(|id| id == task_id) {
            return false;
        }
        running.push(task_id.to_string());
        true
    }

    /// Release a mark taken by [`Self::try_mark_running`] for a task that
    /// was NOT started, so there is no `next_run` to write first.
    pub(crate) async fn release_unstarted_mark(&self, task_id: &str) {
        let mut running = self.running_tasks.write().await;
        running.retain(|id| id != task_id);
    }

    /// Check if a specific task is currently running
    pub async fn is_task_running(&self, task_id: &str) -> bool {
        let running = self.running_tasks.read().await;
        running.contains(&task_id.to_string())
    }

    /// Get list of currently running task IDs
    pub async fn get_running_tasks(&self) -> Vec<String> {
        let running = self.running_tasks.read().await;
        running.clone()
    }

    // ========================================================================
    // Watcher Execution
    // ========================================================================

    /// Execute a watcher: query the activity timeline, format results into an AI prompt,
    /// and trigger the configured action if the AI determines the condition is met.
    async fn execute_watcher(&self, watcher_id: &str) -> Result<(bool, Option<String>), String> {
        let pg = self.pg_db.as_ref().ok_or_else(|| {
            "PostgreSQL database not configured; cannot execute watcher".to_string()
        })?;

        // 1. Load watcher definition
        let watcher = pg
            .get_watcher(watcher_id)
            .await?
            .ok_or_else(|| format!("Watcher '{}' not found", watcher_id))?;

        if !watcher.enabled {
            return Ok((true, None)); // Skip disabled watchers
        }

        info!(
            "Executing watcher '{}': query='{}', lookback='{}'",
            watcher.name, watcher.timeline_query, watcher.lookback_window
        );

        // 2. Query the activity timeline with lookback window
        // Parse lookback_window (e.g., "15 minutes", "1 hour", "30 seconds")
        // and filter results by creation time. The FTS query runs first,
        // then we post-filter by time since Clorinde doesn't have a combined
        // FTS+time-range query yet.
        let lookback_cutoff = parse_lookback_window(&watcher.lookback_window);

        let all_results = pg
            .search_timeline_filtered(
                &watcher.timeline_query,
                watcher.app_name_filter.as_deref(),
                watcher.source_type_filter.as_deref(),
                None, // no task_run_id filter
                200,  // fetch more, then filter by time
            )
            .await?;

        // Filter by lookback window
        let results: Vec<_> = if let Some(cutoff) = lookback_cutoff {
            let cutoff_str = cutoff.to_rfc3339();
            all_results
                .into_iter()
                .filter(|r| r.created_at >= cutoff_str)
                .take(50)
                .collect()
        } else {
            all_results.into_iter().take(50).collect()
        };

        // 3. Format the AI reasoning prompt
        let results_text = if results.is_empty() {
            "No matching entries found in the activity timeline.".to_string()
        } else {
            results
                .iter()
                .enumerate()
                .map(|(i, r)| {
                    format!(
                        "{}. [{}] {} — {} ({})",
                        i + 1,
                        r.source_type,
                        r.app_name.as_deref().unwrap_or("unknown"),
                        r.text_preview,
                        r.created_at
                    )
                })
                .collect::<Vec<_>>()
                .join("\n")
        };

        let prompt = watcher
            .reasoning_prompt
            .replace("{{results}}", &results_text)
            .replace("{{result_count}}", &results.len().to_string())
            .replace("{{query}}", &watcher.timeline_query);

        // 4. Send to AI for reasoning via the runner's prompt execution API

        let request_body = serde_json::json!({
            "name": format!("watcher-{}", watcher.name),
            "content": prompt,
            "display_prompt": format!("Watcher: {}", watcher.name),
            "timeout_seconds": 120,
            "max_sessions": 1
        });

        let (status, response_json) = self
            .post_self(RUN_PROMPT_PATH, request_body)
            .await
            .map_err(|e| format!("Watcher AI request failed: {}", e))?;

        let success = (200..300).contains(&status);
        let result_text = match response_json {
            serde_json::Value::String(text) => text,
            other => other.to_string(),
        };

        // 5. Record execution result
        pg.record_watcher_run(watcher_id, Some(&result_text))
            .await
            .unwrap_or_else(|e| warn!("Failed to record watcher run: {}", e));

        info!(
            "Watcher '{}' completed (success={}, results={})",
            watcher.name,
            success,
            results.len()
        );

        Ok((success, None))
    }

    // ========================================================================
    // Condition Checking
    // ========================================================================
}

/// The `next_run` a limited slot that was not relaunched stores — the value
/// [`SchedulerService::write_next_run_after_limit`] hands verbatim to
/// `update_task_next_run`. A KNOWN reset from the decision overrides the cron
/// slot ([`crate::scheduler_limit_relaunch::NextAttempt::override_for`]);
/// otherwise the cron slot stands. Never a guessed cooldown expiry.
///
/// Known gap: neither this override nor the account cooldowns survive a runner
/// restart. Startup recomputes a `next_run` that is still ahead from the
/// schedule (one that has passed may be kept, `scheduler_slots`), and the
/// cooldowns are in memory, so the first tick after a restart may try the
/// exhausted pool again. That is bounded (each attempt re-cools its account,
/// the startup usage probe, `refresh_account_usage_snapshot` in `main.rs`'s
/// setup, re-derives the weekly / 5 h exclusion) and no
/// worse than before this change; only a spend-cap cooldown is re-learned by
/// one lost attempt.
fn next_run_after_limit(
    task: &ScheduledTask,
    decision: Option<&crate::scheduler_limit_relaunch::RelaunchDecision>,
    now: DateTime<Utc>,
    zone: ScheduleZone,
) -> Option<String> {
    match limit_override(task, decision, now, zone) {
        Some(at) => Some(at.to_rfc3339()),
        None => task_next_run_rfc3339(task, now, zone),
    }
}

/// The KNOWN reset that replaces `task`'s cron slot after a limit, if any
/// ([`crate::scheduler_limit_relaunch::RelaunchDecision::next_run_override`]
/// against the cron slot as of `now`). `None`: the cron slot stands.
///
/// A task the scheduler deliberately gives no next_run (its schedule does not
/// evaluate) gets no override either: a known reset is no licence to schedule
/// it. That covers both an unusable zone (`Err`) and a schedule with no future
/// slot (`Ok(None)`: a spent `Once`, a cron that does not parse).
fn limit_override(
    task: &ScheduledTask,
    decision: Option<&crate::scheduler_limit_relaunch::RelaunchDecision>,
    now: DateTime<Utc>,
    zone: ScheduleZone,
) -> Option<DateTime<Utc>> {
    let cron = match compute_task_next_run(task, now, zone) {
        Ok(Some(cron)) => cron,
        Ok(None) | Err(_) => return None,
    };
    decision.and_then(|d| d.next_run_override(Some(cron)))
}

/// What [`SchedulerService::write_next_run_after_limit`] may report as stored:
/// `Some(applied)` only when `update_task_next_run` answered `Ok(true)`. A
/// concurrent edit that kept its own value (`Ok(false)`) or a failed write
/// (`Err`) stored nothing of ours, so the answer is `None` and the row says
/// the next attempt is UNKNOWN.
fn override_if_stored<E>(
    written: &Result<bool, E>,
    applied: Option<DateTime<Utc>>,
) -> Option<Option<DateTime<Utc>>> {
    matches!(written, Ok(true)).then_some(applied)
}

/// Combine the schedule's natural next-run time with a launch-failure
/// backoff, returning whichever is *later* (Phase C).
///
/// Pure function so the launch-failure rescheduling logic can be tested
/// without a database. The math:
/// - If the schedule has no future slot (e.g., a one-shot `Once` already
///   in the past) and there is a backoff, schedule purely from `now +
///   backoff`.
/// - If the schedule has a future slot but no backoff (i.e. the failure
///   counter is zero — should not happen on the LaunchFailed path, but
///   defended for clarity), keep the natural slot.
/// - If both are present, return `max(normal_next, now + backoff)` so a
///   small backoff (e.g. 60s) doesn't pull a cron's natural fire time
///   *earlier* than it would otherwise be.
fn compute_launch_failed_next_run(
    normal_next: Option<DateTime<Utc>>,
    backoff: Option<chrono::Duration>,
    now: DateTime<Utc>,
) -> Option<DateTime<Utc>> {
    let backoff_next = backoff.map(|d| now + d);
    match (normal_next, backoff_next) {
        (Some(a), Some(b)) => Some(a.max(b)),
        (Some(a), None) => Some(a),
        (None, Some(b)) => Some(b),
        (None, None) => None,
    }
}

/// Parse a human-friendly lookback window string (e.g., "15 minutes", "1 hour", "30 seconds")
/// into an absolute cutoff DateTime. Returns None if the string cannot be parsed.
fn parse_lookback_window(window: &str) -> Option<chrono::DateTime<chrono::Utc>> {
    let parts: Vec<&str> = window.split_whitespace().collect();
    if parts.len() != 2 {
        warn!(
            "Cannot parse lookback_window '{}': expected '<number> <unit>'",
            window
        );
        return None;
    }

    let amount: i64 = match parts[0].parse() {
        Ok(n) => n,
        Err(_) => {
            warn!("Cannot parse lookback_window number: '{}'", parts[0]);
            return None;
        }
    };

    let duration = match parts[1].trim_end_matches('s') {
        "second" => chrono::Duration::seconds(amount),
        "minute" => chrono::Duration::minutes(amount),
        "hour" => chrono::Duration::hours(amount),
        "day" => chrono::Duration::days(amount),
        _ => {
            warn!("Unknown lookback_window unit: '{}'", parts[1]);
            return None;
        }
    };

    Some(chrono::Utc::now() - duration)
}

impl SchedulerService {
    /// Decide what a due task's conditions say at `now`, with the side effects
    /// on the probe state that decision implies: a MET probe result is spent by
    /// the evaluation that returns it, i.e. on the run this Fire admits (so a `Cron` slot runs once, and a `Condition` task
    /// needs a fresh exit 0 after every rearm), and a timed-out wait drops the
    /// task's probe state (killing a probe still running for it).
    async fn gate_conditions(
        &self,
        task: &ScheduledTask,
        now: std::time::Instant,
    ) -> ConditionGate {
        if !task.has_conditions() {
            return ConditionGate::Fire;
        }
        let (met, status) = self.check_conditions_at(task, now).await;
        if status.timed_out {
            self.probe_gate.forget(&task.id);
            return ConditionGate::TimedOut;
        }
        if !met {
            return ConditionGate::Wait(status);
        }
        // A met probe was already spent inside `ProbeGate::evaluate`, under
        // the task's own lock — this Fire is the one run it admits.
        ConditionGate::Fire
    }

    /// Check if a task's conditions are met at `now`.
    /// Returns (all_conditions_met, updated_status).
    ///
    /// Evaluates exactly the conditions named in [`EVALUATED_CONDITIONS`]:
    /// `timeout_minutes` first (a timed-out wait is reported without running
    /// anything else), then `require_idle`, `require_repo_inactive` and
    /// `require_probe` — ALL enabled ones must be met. `require_probe` is
    /// rate-limited by [`crate::scheduler_probe::ProbeGate`]; its result and a
    /// one-line outcome land in `probe_met` / `probe_detail`.
    async fn check_conditions_at(
        &self,
        task: &ScheduledTask,
        now: std::time::Instant,
    ) -> (bool, ConditionStatus) {
        let conditions = match &task.conditions {
            Some(c) => c,
            None => return (true, condition_status_default()),
        };

        // Check if any conditions are actually enabled
        if !task.has_conditions() {
            return (true, condition_status_default());
        }

        // Use existing status or create new one
        let mut status = task
            .condition_status
            .clone()
            .unwrap_or_else(condition_status_default);

        // Check timeout first
        if let Some(timeout_mins) = conditions.timeout_minutes {
            if let Ok(waiting_since) = chrono::DateTime::parse_from_rfc3339(&status.waiting_since) {
                let elapsed = chrono::Utc::now() - waiting_since.with_timezone(&chrono::Utc);
                if elapsed > chrono::Duration::minutes(timeout_mins as i64) {
                    status.timed_out = true;
                    return (false, status);
                }
            }
        }

        let mut all_met = true;

        // Check idle condition
        if let Some(idle_cond) = &conditions.require_idle {
            if idle_cond.enabled {
                let idle = self.check_idle().await;
                status.idle_met = Some(idle);
                if !idle {
                    all_met = false;
                }
            }
        }

        // Check repo inactive condition
        if let Some(repo_cond) = &conditions.require_repo_inactive {
            if repo_cond.enabled && !repo_cond.repositories.is_empty() {
                let repo_status = self.check_repos_inactive(&repo_cond.repositories);
                let all_repos_inactive = repo_status.iter().all(|(_, inactive)| *inactive);
                status.repo_inactive_met = Some(repo_status);
                if !all_repos_inactive {
                    all_met = false;
                }
            }
        }

        // Check probe condition — last, and only when everything else is met:
        // the probe is the one condition that costs a process spawn, and its
        // answer cannot change the verdict when another condition already
        // says no.
        if let Some(probe) = &conditions.require_probe {
            if probe.enabled && !all_met {
                status.probe_met = None;
                status.probe_detail = Some("not run: another condition is not met".to_string());
            } else if probe.enabled {
                let verdict = self.probe_gate.evaluate(&task.id, probe, now).await;
                status.probe_met = Some(verdict.met);
                status.probe_detail = Some(verdict.detail);
                if !verdict.met {
                    all_met = false;
                }
            }
        }

        (all_met, status)
    }

    /// Check if runner is idle (not executing workflows or AI tasks)
    async fn check_idle(&self) -> bool {
        let client = reqwest::Client::new();
        let status_url = format!("{}/status", self.self_base_url());
        match client.get(&status_url).send().await {
            Ok(resp) => {
                if let Ok(json) = resp.json::<serde_json::Value>().await {
                    let executor_state = json
                        .get("executor_state")
                        .and_then(|v| v.as_str())
                        .unwrap_or("Unknown");
                    let ai_running = json
                        .get("ai_analysis_running")
                        .and_then(|v| v.as_bool())
                        .unwrap_or(false);

                    // Idle = Ready state and no AI analysis running
                    executor_state == "Ready" && !ai_running
                } else {
                    false
                }
            }
            Err(e) => {
                warn!("Failed to check idle status: {}", e);
                false
            }
        }
    }

    /// Check if repositories have been inactive for the required duration
    fn check_repos_inactive(&self, repos: &[RepositoryWatch]) -> Vec<(String, bool)> {
        let now = std::time::SystemTime::now();

        repos
            .iter()
            .map(|repo| {
                let inactive = match get_most_recent_modification(&repo.path) {
                    Ok(last_modified) => {
                        let elapsed = now.duration_since(last_modified).unwrap_or_default();
                        elapsed.as_secs() >= (repo.inactive_minutes as u64 * 60)
                    }
                    Err(e) => {
                        warn!(
                            "Failed to check repository inactivity for '{}': {}",
                            repo.path, e
                        );
                        // If we can't read, assume not inactive (safer)
                        false
                    }
                };
                (repo.path.clone(), inactive)
            })
            .collect()
    }

    /// Record a condition timeout execution
    async fn record_condition_timeout(&self, task: &ScheduledTask) {
        let pg = match self.pg() {
            Ok(pg) => pg,
            Err(e) => {
                error!("record_condition_timeout: {}", e);
                return;
            }
        };
        // Clear the wait state FIRST, conditional on the snapshot the timeout
        // was judged on. If a user edit landed since (the row's modified_at
        // moved), nothing is recorded: the verdict was about a task that no
        // longer exists in that form, and the next tick re-reads and
        // re-evaluates it. (An edit does NOT necessarily reset the wait — a
        // PUT without `conditions` keeps `condition_status` — which is exactly
        // why the lost race must not record a Skipped run on stale grounds.)
        match pg
            .update_task_condition_status(&task.id, None, &task.modified_at)
            .await
        {
            Ok(true) => {}
            Ok(false) => {
                info!(
                    "Scheduler: task '{}' was edited since this tick judged its condition wait \
                     timed out; recording nothing — re-evaluating next tick",
                    task.name
                );
                return;
            }
            Err(e) => {
                error!("Failed to clear condition status: {}", e);
                return;
            }
        }

        let record = condition_timeout_record(task);
        // last_run points at the history row, so it moves only when that row
        // exists — otherwise it would name an execution id with no record.
        match pg.insert_execution_record(&task.id, &record).await {
            Ok(_) => {
                if let Err(e) = pg
                    .update_task_last_run(&task.id, Some(&record.execution_id))
                    .await
                {
                    error!("Failed to update task last_run: {}", e);
                }
            }
            Err(e) => error!("Failed to record condition timeout: {}", e),
        }

        // Update next_run
        self.update_task_next_run_db(&task.id).await;
    }
}

// ============================================================================
// Phase B — Missed-run reconciler
// ============================================================================

/// One reconciler-issued action for a single missed slot.
///
/// Returned by [`plan_catch_up_actions`] — extracted as a pure data type so
/// the policy logic can be unit-tested without a database or HTTP server.
#[derive(Debug, Clone, PartialEq, Eq)]
enum CatchUpAction {
    /// Enqueue a catch-up execution for the given slot.
    Enqueue { scheduled_for: DateTime<Utc> },
    /// Insert a `MissedRunnerDown` history row for the given slot, no
    /// dispatch.
    Skip { scheduled_for: DateTime<Utc> },
}

/// What [`SchedulerService::next_catch_up`] says about a task's next catch-up.
enum NextCatchUp {
    Start,
    /// Not now: a run is under way, the drain gate is closed, the scheduler is
    /// switched off, or the row could not be read. Ask again after [`CATCH_UP_RECHECK`].
    Wait,
    /// Never: the sequence ends, and this is why.
    End(&'static str),
}

/// A task's entry in [`SchedulerService::catching_up`], removed on drop.
struct CatchingUp(Arc<SchedulerService>, String);

impl Drop for CatchingUp {
    fn drop(&mut self) {
        self.0.catching_up().remove(&self.1);
    }
}

/// How often a waiting catch-up asks again.
#[cfg(not(test))]
const CATCH_UP_RECHECK: std::time::Duration = std::time::Duration::from_secs(5);
#[cfg(test)]
const CATCH_UP_RECHECK: std::time::Duration = std::time::Duration::from_millis(50);

/// Apply a [`CatchUpPolicy`] to a list of missed slots and return the
/// concrete actions to take.
///
/// The input is expected to be in chronological order (oldest first). For
/// `RunOnce` we collapse to the most recent slot, matching the documented
/// "the latest missed run wins" semantics.
fn plan_catch_up_actions(
    missed_slots: &[DateTime<Utc>],
    policy: CatchUpPolicy,
) -> Vec<CatchUpAction> {
    if missed_slots.is_empty() {
        return Vec::new();
    }

    match policy {
        CatchUpPolicy::Run => missed_slots
            .iter()
            .map(|slot| CatchUpAction::Enqueue {
                scheduled_for: *slot,
            })
            .collect(),
        CatchUpPolicy::RunOnce => {
            // Last slot in chronological order is the most recent. Use that
            // as the representative scheduled_for so history reflects "we
            // covered up through this slot".
            let latest = *missed_slots.last().expect("non-empty checked above");
            vec![CatchUpAction::Enqueue {
                scheduled_for: latest,
            }]
        }
        CatchUpPolicy::Skip => missed_slots
            .iter()
            .map(|slot| CatchUpAction::Skip {
                scheduled_for: *slot,
            })
            .collect(),
    }
}

/// Yield all expected fire times within the closed interval `[from, to]`
/// for the given schedule expression.
///
/// - `Cron`: uses [`cron::Schedule::after(&from)`] to seek strictly past
///   `from`, then takes while `t <= to`, evaluating the expression in
///   `zone` (see [`ScheduleZone`]). Times are returned in `Utc`, matching
///   the runner's convention (see [`compute_next_run`](crate::scheduler::compute_next_run)).
/// - `Interval(secs)`: synthesises slots at `from + secs`, `from + 2*secs`,
///   …, while each is `<= to`.
/// - `Once(iso)`: returns the single parsed timestamp if it lies in
///   `[from, to]`, else empty.
/// - `Condition(_)`: condition-based scheduling has no time slots, so
///   returns empty.
///
/// The cron crate's `after(&from)` excludes `from` itself, which is what
/// we want — the reconciler treats the last successful run's scheduled
/// timestamp as already-handled and only catches up *future* slots from
/// that point.
pub(crate) fn iter_slots_in_window(
    schedule: &ScheduleExpression,
    from: DateTime<Utc>,
    to: DateTime<Utc>,
    zone: ScheduleZone,
) -> Vec<DateTime<Utc>> {
    if to <= from {
        return Vec::new();
    }

    match schedule {
        ScheduleExpression::Cron(cron_expr) => {
            // The SAME normalization and the SAME zone as `compute_next_run`
            // (`crate::scheduler::cron_after`), so the reconciler agrees with
            // the live scheduler about which slots exist — Phase 5a's second
            // site: with only the live side zone-aware, a catch-up across a
            // DST boundary would walk slots the scheduler never scheduled.
            match crate::scheduler::cron_after(cron_expr, from, zone) {
                Some(iter) => iter
                    .take_while(|t| *t <= to)
                    // Hard cap to avoid pathological loops with sub-second
                    // crons; matching the spec's grace-window semantics any
                    // expression that would emit > 100k slots is almost
                    // certainly malformed for our use case.
                    .take(100_000)
                    .collect(),
                // `cron_after` logged the reason.
                None => Vec::new(),
            }
        }
        ScheduleExpression::Interval(secs) => {
            let secs = *secs;
            if secs == 0 {
                return Vec::new();
            }
            let step = chrono::Duration::seconds(secs as i64);
            let mut out = Vec::new();
            let mut cursor = from + step;
            // Same defensive cap as the cron branch.
            while cursor <= to && out.len() < 100_000 {
                out.push(cursor);
                cursor += step;
            }
            out
        }
        ScheduleExpression::Once(iso) => match chrono::DateTime::parse_from_rfc3339(iso) {
            Ok(dt) => {
                let dt_utc = dt.with_timezone(&Utc);
                if dt_utc > from && dt_utc <= to {
                    vec![dt_utc]
                } else {
                    Vec::new()
                }
            }
            Err(_) => Vec::new(),
        },
        ScheduleExpression::Condition(_) => Vec::new(),
    }
}

impl SchedulerService {
    /// Phase B — reconcile missed runs at scheduler startup.
    ///
    /// For each enabled task:
    /// 1. Look up the last successful run's `scheduled_for` (or `started_at`
    ///    as a fallback for legacy rows). If none, fall back to the task's
    ///    `created_at`.
    /// 2. Compute candidate slots in the window `[lookback_start, now -
    ///    catch_up_grace_seconds]` from the task's schedule expression.
    /// 3. Diff candidates against `scheduler_history.scheduled_for` to find
    ///    slots that have no matching history row.
    /// 4. Apply the task's [`CatchUpPolicy`] (Run / RunOnce / Skip) and
    ///    either enqueue executions (with `catch_up_run=true` and
    ///    `scheduled_for` stamped) or insert `MissedRunnerDown` history
    ///    rows.
    ///
    /// Errors per-task are logged and swallowed so one broken task can't
    /// block the entire fleet from reconciling.
    pub async fn reconcile_missed_runs(self: Arc<Self>) -> Result<(), String> {
        let _pass = self.pass_lock.lock().await;
        self.clone().reconcile_pass().await
    }

    /// [`Self::reconcile_missed_runs`] unless a pass is already in progress:
    /// `Ok(false)` at once instead of waiting behind it. `/scheduler/reconcile-now`
    /// answers that with 409 rather than hanging for a whole sync run.
    pub async fn try_reconcile_missed_runs(self: Arc<Self>) -> Result<bool, String> {
        let Ok(_pass) = self.pass_lock.try_lock() else {
            return Ok(false);
        };
        self.clone().reconcile_pass().await.map(|()| true)
    }

    /// The reconciler's body; the caller holds [`Self::pass_lock`].
    async fn reconcile_pass(self: Arc<Self>) -> Result<(), String> {
        let pg = self.pg()?;

        let settings = match pg.get_scheduler_settings().await {
            Ok(s) => s,
            Err(e) => {
                warn!(
                    "Scheduler reconciler: skipping (failed to load settings): {}",
                    e
                );
                return Ok(());
            }
        };

        if !settings.enabled {
            info!("Scheduler reconciler: scheduler disabled, skipping");
            return Ok(());
        }

        let tasks = pg
            .get_all_scheduled_tasks()
            .await
            .map_err(|e| format!("reconcile_missed_runs: load tasks: {}", e))?;

        let now = Utc::now();
        let zone = ScheduleZone::from_settings(&settings);

        for task in tasks {
            if !task.enabled {
                continue;
            }
            // Condition-only schedules have no time slots; nothing to
            // reconcile.
            if matches!(task.schedule, ScheduleExpression::Condition(_)) {
                continue;
            }

            // The task's own zone ahead of the scheduler's (plan 2026-10-29
            // D5). An unusable one skips the catch-up for this task rather
            // than walking its slots in a zone it was not declared in.
            let task_zone = match ScheduleZone::for_task(task.timezone.as_deref(), zone) {
                Ok(z) => z,
                Err(e) => {
                    error!(
                        "Scheduler reconciler: task '{}' (id={}) has an unusable {}; not reconciled",
                        task.name, task.id, e
                    );
                    continue;
                }
            };
            if let Err(e) = self.clone().reconcile_task(&task, now, task_zone).await {
                error!(
                    "Scheduler reconciler: task '{}' (id={}) failed: {}",
                    task.name, task.id, e
                );
            }
        }

        Ok(())
    }

    /// Reconcile a single task. Extracted so per-task errors don't kill the
    /// fleet-level loop.
    async fn reconcile_task(
        self: Arc<Self>,
        task: &ScheduledTask,
        now: DateTime<Utc>,
        zone: ScheduleZone,
    ) -> Result<(), String> {
        let pg = self.pg()?;

        // A slot that waits and that nothing has run for stays with the
        // ordinary pass, which starts it in its turn (`scheduler_slots`). Not
        // while the task is running: the end of that run moves `next_run`, so
        // the slot is recorded below instead.
        if !self.is_task_running(&task.id).await && self.keeps_waiting_slot(pg, task, now).await {
            debug!(
                task_id = %task.id,
                "scheduler reconciler: the waiting slot is left to the next pass"
            );
            return Ok(());
        }

        if self.catching_up().contains_key(&task.id) {
            debug!(
                task_id = %task.id,
                "scheduler reconciler: its catch-ups are already under way"
            );
            return Ok(());
        }

        // Coord device drain: a catch-up of an AI-spawning task is autonomous.
        // Returning before `find_missed_slots` records nothing. Nothing runs
        // this again when the drain lifts: the slots are looked for at the next
        // start of the service or the next `/scheduler/reconcile-now`.
        if task_spawns_ai_session(&task.task) {
            if let crate::coord_drain_state::DrainGate::Defer { reason, .. } =
                crate::coord_drain_state::drain_gate_for_work(
                    crate::coord_drain_state::SpawnOrigin::Scheduler,
                    &format!("scheduled_task:{}", task.id),
                )
            {
                debug!(
                    task_id = %task.id,
                    "scheduler reconciler: catch-up held — {reason}"
                );
                return Ok(());
            }
        }

        let grace = chrono::Duration::seconds(task.catch_up_grace_seconds as i64);
        let window_end = now - grace;

        // Lookback start: the most recent successful run's scheduled_for
        // (preferred) or started_at (fallback for legacy rows). If no
        // success yet, fall back to created_at.
        let lookback_start = match self.last_successful_run_anchor(&task.id).await {
            Ok(Some(dt)) => dt,
            Ok(None) => match chrono::DateTime::parse_from_rfc3339(&task.created_at) {
                Ok(dt) => dt.with_timezone(&Utc),
                Err(e) => {
                    return Err(format!(
                        "task created_at '{}' is not RFC3339: {}",
                        task.created_at, e
                    ));
                }
            },
            Err(e) => return Err(format!("last_successful_run_anchor: {}", e)),
        };

        if window_end <= lookback_start {
            // Either the grace window covers everything since the last
            // success, or the task is brand-new. Nothing to reconcile.
            return Ok(());
        }

        let candidates = iter_slots_in_window(&task.schedule, lookback_start, window_end, zone);
        if candidates.is_empty() {
            return Ok(());
        }

        let missed = pg
            .find_missed_slots(&task.id, &candidates)
            .await
            .map_err(|e| format!("find_missed_slots: {}", e))?;

        if missed.is_empty() {
            return Ok(());
        }

        let mut actions = plan_catch_up_actions(&missed, task.catch_up_policy);
        let policy = task.catch_up_policy;

        // A catch-up is a run like any other: a task with conditions goes
        // through the same gate the tick uses (a met probe is spent on it).
        // Not admitted now -> the slots are recorded MissedRunnerDown.
        // A task that is running right now gets no concurrent catch-up either
        // way (the tick skips a running task for the same reason).
        let wants_run = actions
            .iter()
            .any(|a| matches!(a, CatchUpAction::Enqueue { .. }));
        if wants_run && self.is_task_running(&task.id).await {
            info!(
                task_id = %task.id,
                "scheduler reconciler: task is running — recording missed slots instead \
                 of a concurrent catch-up run"
            );
            actions = gate_catch_up_actions(actions, false);
        } else if wants_run && task.has_conditions() {
            let fire = matches!(
                self.gate_conditions(task, std::time::Instant::now()).await,
                ConditionGate::Fire
            );
            if !fire {
                info!(
                    task_id = %task.id,
                    "scheduler reconciler: conditions not met — recording missed slots \
                     instead of a catch-up run"
                );
            }
            actions = gate_catch_up_actions(actions, fire);
        }

        info!(
            task_id = %task.id,
            slot_count = missed.len(),
            policy = ?policy,
            "scheduler reconciler: catch-up enqueued"
        );

        let mut to_run = Vec::new();
        for action in actions {
            match action {
                CatchUpAction::Enqueue { scheduled_for } => to_run.push(scheduled_for),
                CatchUpAction::Skip { scheduled_for } => {
                    if let Err(e) = self
                        .insert_missed_runner_down(&task.id, scheduled_for, now)
                        .await
                    {
                        error!(
                            "Scheduler reconciler: failed to insert MissedRunnerDown row \
                             for task {} slot {}: {}",
                            task.id, scheduled_for, e
                        );
                    }
                }
            }
        }
        if !to_run.is_empty() {
            // In the background, so the reconciler doesn't block on
            // long-running work.
            self.catching_up().insert(task.id.clone(), false);
            let svc = self.clone();
            let task = task.clone();
            tokio::spawn(async move {
                // Dropped at the end of the sequence, a panic included.
                let _entry = CatchingUp(svc.clone(), task.id.clone());
                svc.run_catch_ups_in_turn(task, to_run).await;
            });
        }

        Ok(())
    }

    fn catching_up(&self) -> std::sync::MutexGuard<'_, std::collections::HashMap<String, bool>> {
        self.catching_up.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Run one task's catch-ups one after another, oldest first: one run of a
    /// task is admitted at a time, so side by side all but one would end
    /// without a row. Each start waits until no run of the task is under way.
    /// Every start after the first asks the drain gate and re-reads the row,
    /// because the machine may have been drained and the task edited while the
    /// run before it was going. With one seat a long backlog holds it most of
    /// the time: a pass looks for a free seat once a minute.
    async fn run_catch_ups_in_turn(
        self: Arc<Self>,
        task: ScheduledTask,
        slots: Vec<DateTime<Utc>>,
    ) {
        // The reconciler asked the gate and read the row just now.
        let mut admitted = true;
        for (done, scheduled_for) in slots.iter().copied().enumerate() {
            loop {
                if self.stop_signal.load(Ordering::SeqCst) {
                    return;
                }
                if !admitted {
                    match self.next_catch_up(&task).await {
                        NextCatchUp::Start => {}
                        NextCatchUp::Wait => {
                            tokio::time::sleep(CATCH_UP_RECHECK).await;
                            continue;
                        }
                        NextCatchUp::End(why) => {
                            info!(
                                "Scheduler: {} of {} catch-up runs of task '{}' not started — {}",
                                slots.len() - done,
                                slots.len(),
                                task.name,
                                why
                            );
                            return;
                        }
                    }
                }
                admitted = false;
                let ctx = CatchUpContext { scheduled_for };
                if self
                    .clone()
                    .execute_task_with_context(task.clone(), Some(ctx))
                    .await
                {
                    break;
                }
                // The only catch-up lost the start to another run of the task,
                // which covers it. (A task with conditions is here too: its one
                // admission must not be spent on a second run.)
                if slots.len() == 1 {
                    return;
                }
            }
        }
    }

    /// Whether the next catch-up of `task` may start now. A row that cannot be
    /// read waits: UNKNOWN is not "unchanged".
    async fn next_catch_up(&self, task: &ScheduledTask) -> NextCatchUp {
        if self.is_task_running(&task.id).await {
            return NextCatchUp::Wait;
        }
        // Its slots stay missed, for the next reconcile to find: a launch into
        // an exhausted account would only use one up.
        if self.catching_up().get(&task.id) == Some(&true) {
            return NextCatchUp::End("its last run ended on an account limit");
        }
        let row = match self.pg() {
            Ok(pg) => pg.get_scheduled_task(&task.id).await,
            Err(e) => Err(e),
        };
        match row {
            Ok(None) => return NextCatchUp::End("the task was deleted"),
            Ok(Some(t)) if !t.enabled => return NextCatchUp::End("the task was disabled"),
            Ok(Some(t)) if t.modified_at != task.modified_at => {
                return NextCatchUp::End("the task was edited")
            }
            // Going on would lengthen the backoff once per slot.
            Ok(Some(t)) if t.consecutive_launch_failures > 0 => {
                return NextCatchUp::End("its last launch failed")
            }
            Ok(Some(_)) => {}
            Err(e) => {
                warn!(
                    "Scheduler: task {} could not be re-read before its next catch-up: {e}",
                    task.id
                );
                return NextCatchUp::Wait;
            }
        }
        // A scheduler that was switched off starts nothing, and the slots wait
        // as a due task's does. An unread setting waits too, and so does a
        // catch-up while other tasks hold every seat.
        match self.pg() {
            Ok(pg) => match pg.get_scheduler_settings().await {
                Ok(settings)
                    if settings.enabled
                        && self.get_running_tasks().await.len()
                            < settings.max_concurrent as usize => {}
                _ => return NextCatchUp::Wait,
            },
            Err(_) => return NextCatchUp::Wait,
        }
        // Last, so that nothing awaits between the gate's answer and the start.
        if task_spawns_ai_session(&task.task)
            && !crate::coord_drain_state::drain_gate_for_work(
                crate::coord_drain_state::SpawnOrigin::Scheduler,
                &format!("scheduled_task:{}", task.id),
            )
            .allows()
        {
            return NextCatchUp::Wait;
        }
        NextCatchUp::Start
    }

    /// Find the most recent successful execution's `scheduled_for` (preferred)
    /// or `started_at` (fallback) timestamp for the given task. Returns
    /// `None` if the task has no successful runs yet.
    async fn last_successful_run_anchor(
        &self,
        task_id: &str,
    ) -> Result<Option<DateTime<Utc>>, String> {
        let pg = self.pg()?;
        // Pull a generous batch and pick the most recent successful one.
        // The reconciler only runs at startup (or via explicit invocation),
        // so the cost is not on the hot path.
        let history = pg.get_execution_history(task_id, 100).await?;

        for record in history {
            if !record.success {
                continue;
            }
            // Prefer scheduled_for (the original slot), fall back to
            // started_at for legacy rows that pre-date the v12 migration.
            if let Some(ref s) = record.scheduled_for {
                if let Ok(dt) = chrono::DateTime::parse_from_rfc3339(s) {
                    return Ok(Some(dt.with_timezone(&Utc)));
                }
            }
            if let Ok(dt) = chrono::DateTime::parse_from_rfc3339(&record.started_at) {
                return Ok(Some(dt.with_timezone(&Utc)));
            }
        }

        Ok(None)
    }

    /// Insert a `MissedRunnerDown` history row for a slot the reconciler
    /// has decided to skip (per [`CatchUpPolicy::Skip`]). Both `started_at`
    /// and `ended_at` are set to `now` so the row sorts naturally with
    /// other start-time-ordered queries.
    async fn insert_missed_runner_down(
        &self,
        task_id: &str,
        scheduled_for: DateTime<Utc>,
        now: DateTime<Utc>,
    ) -> Result<(), String> {
        let pg = self.pg()?;
        let now_iso = now.to_rfc3339();

        let mut record = <TaskExecutionRecord as TaskExecutionRecordExt>::new();
        record.started_at = now_iso.clone();
        record.ended_at = Some(now_iso);
        record.status = ScheduledTaskStatus::MissedRunnerDown;
        record.success = false;
        record.scheduled_for = Some(scheduled_for.to_rfc3339());
        record.catch_up_run = true;

        pg.insert_execution_record(task_id, &record).await
    }
}

// ============================================================================
// File System Helpers
// ============================================================================

/// Get the most recent modification time of any file in a directory tree
fn get_most_recent_modification(path: &str) -> Result<std::time::SystemTime, std::io::Error> {
    let mut most_recent = std::time::SystemTime::UNIX_EPOCH;

    for entry in WalkDir::new(path)
        .follow_links(false)
        .into_iter()
        .filter_entry(|e| !is_ignored_path(e.path()))
        .flatten()
    {
        if let Ok(metadata) = entry.metadata() {
            if let Ok(modified) = metadata.modified() {
                if modified > most_recent {
                    most_recent = modified;
                }
            }
        }
    }

    if most_recent == std::time::SystemTime::UNIX_EPOCH {
        // No files found - return current time (treat as not inactive)
        return Ok(std::time::SystemTime::now());
    }

    Ok(most_recent)
}

/// Check if a path should be ignored (common build/cache directories)
fn is_ignored_path(path: &std::path::Path) -> bool {
    let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
    matches!(
        name,
        "node_modules"
            | ".git"
            | "target"
            | "__pycache__"
            | ".venv"
            | "venv"
            | "dist"
            | "build"
            | ".next"
            | ".cache"
            | ".turbo"
            | ".nuxt"
            | ".svelte-kit"
            | "coverage"
            | ".pytest_cache"
            | ".mypy_cache"
            | ".ruff_cache"
    )
}

// ============================================================================
// Global Instance
// ============================================================================

use once_cell::sync::Lazy;
use tokio::sync::Mutex;

/// Global scheduler service instance
static SCHEDULER_SERVICE: Lazy<Mutex<Option<Arc<SchedulerService>>>> =
    Lazy::new(|| Mutex::new(None));

/// Start the global scheduler service
pub async fn start_scheduler_service(pg_db: Arc<PgDb>, app_state: Arc<AppState>) {
    let mut service_guard = SCHEDULER_SERVICE.lock().await;

    if service_guard.is_some() {
        warn!("Scheduler service already running");
        return;
    }

    let service = Arc::new(SchedulerService::with_app_state(pg_db, app_state));
    *service_guard = Some(service.clone());
    drop(service_guard);

    // Start the service loop in a background task
    tokio::spawn(async move {
        service.start().await;
    });

    info!("Scheduler service started");

    // The on-start arm of the unfinished-session sweep: once, after the boot
    // restore completes.
    tokio::spawn(run_post_boot_restore_trigger());
}

/// The scheduled task the post-boot-restore trigger fires: the every-30-minute
/// unfinished-session sweep, registered by
/// `qontinui-claude-config/scripts/schedule-sweep-unfinished.sh` under this name
/// (its upsert key).
pub const BOOT_RESTORE_TRIGGER_TASK: &str = "sweep-unfinished";

/// How often the trigger polls the boot-restore latch, and how long it waits
/// for it. A runner whose restore is withheld by a coord drain keeps waiting;
/// the cap only ends the wait for a runner whose frontend never asks.
const BOOT_RESTORE_POLL: std::time::Duration = std::time::Duration::from_secs(2);
const BOOT_RESTORE_WAIT_CAP: std::time::Duration = std::time::Duration::from_secs(6 * 3600);

/// PURE: the task to fire after the boot restore - the ENABLED task of that
/// name. A disabled or absent one is `None`: the trigger only ever runs what an
/// operator registered and left on.
fn select_boot_restore_task<'a>(
    tasks: &'a [ScheduledTask],
    name: &str,
) -> Option<&'a ScheduledTask> {
    tasks.iter().find(|t| t.enabled && t.name == name)
}

/// Fire [`BOOT_RESTORE_TRIGGER_TASK`] ONCE, as soon as this process's boot
/// restore has run (plan
/// `2026-10-06-closed-sessions-whose-work-is-unfinished-are-found-fleet-wide-and-resumed`
/// Phase 6: "once after each boot restore completes"). The cron schedule alone
/// only gives a catch-up run at the next slot; this is the on-start arm.
///
/// Spawned detached from `start_scheduler_service`; never fails the service.
/// The launch goes through [`run_task_now`] under `SpawnOrigin::Scheduler`, so
/// the coord device drain still holds it (the sweep itself also defers any
/// resume while drained), and a run already in flight (the catch-up arm got
/// there first) is a no-op, not an error worth more than a log line.
async fn run_post_boot_restore_trigger() {
    use crate::session::session_lifecycle_store::{boot_restore_phase, BootRestorePhase};
    let waited_from = std::time::Instant::now();
    while boot_restore_phase() != BootRestorePhase::Ran {
        if waited_from.elapsed() >= BOOT_RESTORE_WAIT_CAP {
            info!(
                "scheduler: boot restore never reported complete in {:?}; \
                 not firing '{BOOT_RESTORE_TRIGGER_TASK}' on boot",
                BOOT_RESTORE_WAIT_CAP
            );
            return;
        }
        tokio::time::sleep(BOOT_RESTORE_POLL).await;
    }
    let Some(service) = get_scheduler_service().await else {
        return;
    };
    let tasks = match service.pg().map(|pg| pg.get_all_scheduled_tasks()) {
        Ok(fut) => match fut.await {
            Ok(t) => t,
            Err(e) => {
                warn!("scheduler: post-boot-restore trigger could not list tasks: {e}");
                return;
            }
        },
        Err(e) => {
            warn!("scheduler: post-boot-restore trigger has no task store: {e}");
            return;
        }
    };
    let Some(task) = select_boot_restore_task(&tasks, BOOT_RESTORE_TRIGGER_TASK) else {
        debug!("scheduler: no enabled '{BOOT_RESTORE_TRIGGER_TASK}' task; nothing to fire on boot");
        return;
    };
    match run_task_now(&task.id, crate::coord_drain_state::SpawnOrigin::Scheduler).await {
        Ok(()) => info!(
            "scheduler: boot restore complete - fired '{BOOT_RESTORE_TRIGGER_TASK}' ({})",
            task.id
        ),
        Err(e) => {
            info!("scheduler: boot restore complete - '{BOOT_RESTORE_TRIGGER_TASK}' not fired: {e}")
        }
    }
}

/// Stop the global scheduler service
pub async fn stop_scheduler_service() {
    let mut service_guard = SCHEDULER_SERVICE.lock().await;

    if let Some(service) = service_guard.take() {
        service.stop();
        info!("Scheduler service stopped");
    }
}

/// Get the global scheduler service (if running)
pub async fn get_scheduler_service() -> Option<Arc<SchedulerService>> {
    let service_guard = SCHEDULER_SERVICE.lock().await;
    service_guard.clone()
}

/// Run a task immediately (outside its schedule)
/// Run a scheduled task now, on behalf of `origin`: the HTTP route passes
/// `unknown` (autonomous), the runner UI's `scheduler_run_task_now` an operator
/// origin, whose launch then reaches the spawn doors in-process with it.
pub async fn run_task_now(
    task_id: &str,
    origin: crate::coord_drain_state::SpawnOrigin,
) -> Result<(), String> {
    let service_guard = SCHEDULER_SERVICE.lock().await;
    let service = service_guard
        .as_ref()
        .ok_or("Scheduler service not running")?
        .clone();
    drop(service_guard);

    // Look up the task from PG via the service's pg_db handle
    let pg = service.pg()?;
    let task = pg
        .get_scheduled_task(task_id)
        .await
        .map_err(|e| format!("Failed to look up task: {}", e))?
        .ok_or_else(|| format!("Task not found: {}", task_id))?;

    // Check if already running
    if service.is_task_running(task_id).await {
        return Err("Task is already running".to_string());
    }

    // Coord device drain: an autonomous caller's AI-spawning task is refused
    // while autonomous spawns are paused; an operator's always runs. Its
    // schedule is untouched either way.
    if task_spawns_ai_session(&task.task) {
        if let crate::coord_drain_state::DrainGate::Defer { reason, class } =
            crate::coord_drain_state::drain_gate(origin)
        {
            return Err(format!("{}: {reason}", class.code()));
        }
    }

    // Execute in background, under `origin` so the launch reaches the door with
    // it.
    tokio::spawn(LAUNCH_ORIGIN.scope(origin, async move {
        service.execute_task(task).await;
    }));

    Ok(())
}

/// The origin this launch is running under: the operator origin when
/// [`LAUNCH_ORIGIN`] is in scope, else `Scheduler`.
///
/// Extracted from `post_self` so the PROPAGATION is testable. The chain holds
/// today only because every hop between the operator entry point and the door
/// either awaits inline or re-enters the scope explicitly
/// (`tokio::spawn(LAUNCH_ORIGIN.scope(origin, ..))` in `run_task_now`). A bare
/// `tokio::spawn` inserted anywhere on that path for "don't block the tick"
/// silently downgrades the operator to `Scheduler`, and the visible symptom is
/// the operator's Run-now button starting to answer 409 while the device is
/// drained — the dead-button outcome D3 exists to prevent. There is no compiler
/// error for that, so `launch_origin_survives_a_scoped_spawn_and_is_lost_by_a_bare_one`
/// is the thing that says it.
fn launch_origin() -> crate::coord_drain_state::SpawnOrigin {
    LAUNCH_ORIGIN
        .try_with(|o| *o)
        .unwrap_or(crate::coord_drain_state::SpawnOrigin::Scheduler)
}

// ============================================================================
// Tests
// ============================================================================

/// Whether running `task` spawns an AI (Claude) session — the scheduler arms
/// coord's device drain holds (plan `2026-09-13-drained-runner-never-reaches-idle`,
/// Phase 3). A unified workflow (`workflow_id`), a prompt, an auto-fix, a remote
/// agent and a watcher (whose evaluation POSTs `/prompts/run`) do; a legacy
/// config-path workflow runs automation through `action_service`, and background
/// capture spawns nothing.
fn task_spawns_ai_session(task: &ScheduledTaskType) -> bool {
    match task {
        ScheduledTaskType::Workflow { workflow_id, .. } => workflow_id.is_some(),
        ScheduledTaskType::Prompt { .. }
        | ScheduledTaskType::AutoFix { .. }
        | ScheduledTaskType::RemoteAgent { .. }
        | ScheduledTaskType::Watcher { .. } => true,
        // A Script runs a shell command in-binary and a Command execs an argv
        // in-binary; neither spawns an AI session.
        ScheduledTaskType::BackgroundCapture { .. }
        | ScheduledTaskType::Script { .. }
        | ScheduledTaskType::Command { .. } => false,
    }
}

/// PURE: replace `prev` (the ids held by the previous pass) with `held` and
/// return the ids that are held now but were not before — the ones to log. A
/// pass that holds nothing clears `prev`, so the next hold episode logs again.
fn hold_transitions(prev: &mut std::collections::HashSet<String>, held: &[String]) -> Vec<String> {
    let newly: Vec<String> = held
        .iter()
        .filter(|id| !prev.contains(*id))
        .cloned()
        .collect();
    prev.clear();
    prev.extend(held.iter().cloned());
    newly
}

/// PURE: split due items into `(runnable, held)` under the drain gate. Under
/// `Allow` nothing is held; under `Defer` every item for which `spawns_ai` is
/// true is held. Order is preserved within each half.
fn partition_for_drain<T>(
    items: Vec<T>,
    gate: &crate::coord_drain_state::DrainGate,
    spawns_ai: impl Fn(&T) -> bool,
) -> (Vec<T>, Vec<T>) {
    if gate.allows() {
        return (items, Vec::new());
    }
    items.into_iter().partition(|item| !spawns_ai(item))
}

/// PURE: the route and body that run a SAVED prompt. The runner registers one
/// prompt-run route, `POST /prompts/run` (`mcp/ai_session.rs`), whose mode 1 is
/// a body naming `prompt_id`; there is no `/prompts/{id}/run`.
fn saved_prompt_run_request(prompt_id: &str, max_sessions: Option<u32>) -> serde_json::Value {
    let mut body = serde_json::json!({ "prompt_id": prompt_id });
    if let Some(max) = max_sessions {
        body["max_sessions"] = serde_json::json!(max);
    }
    body
}

/// The runner's one prompt-run route (`mcp/ai_session.rs`).
const RUN_PROMPT_PATH: &str = "/prompts/run";

tokio::task_local! {
    /// The origin a scheduler launch runs under. Set by [`run_task_now`] around
    /// its execution; absent (every tick and catch-up) means `scheduler`. Read
    /// by `SchedulerService::post_self`, which calls a door in-process only for
    /// an operator origin.
    static LAUNCH_ORIGIN: crate::coord_drain_state::SpawnOrigin;
}

/// PURE: the session id out of a `/prompts/run` response. The route answers in
/// the `ApiResponse` envelope (`{success, data: {session_id, …}}`); a bare
/// top-level `session_id` is accepted too.
fn run_prompt_session_id(response: &serde_json::Value) -> Option<String> {
    response
        .get("data")
        .and_then(|d| d.get("session_id"))
        .or_else(|| response.get("session_id"))
        .and_then(|v| v.as_str())
        .map(String::from)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test(flavor = "multi_thread")]
    async fn launch_origin_survives_a_scoped_spawn_and_is_lost_by_a_bare_one() {
        use crate::coord_drain_state::SpawnOrigin;

        // 1. No scope at all: a scheduler tick. Autonomous, so the door's own gate
        //    judges it — the behaviour the drain relies on.
        assert_eq!(launch_origin(), SpawnOrigin::Scheduler);

        // 2. In scope, awaited INLINE — the shape every hop between the operator
        //    entry point and `post_self` uses today.
        let inline = LAUNCH_ORIGIN
            .scope(SpawnOrigin::OperatorTerminal, async { launch_origin() })
            .await;
        assert_eq!(
            inline,
            SpawnOrigin::OperatorTerminal,
            "an inline await must carry the operator origin to the door"
        );

        // 3. Across a spawn that RE-ENTERS the scope — what `run_task_now` does, and
        //    the reason the operator's Run-now button still works while drained.
        let scoped = tokio::spawn(
            LAUNCH_ORIGIN.scope(SpawnOrigin::OperatorTerminal, async { launch_origin() }),
        )
        .await
        .expect("scoped spawn");
        assert_eq!(
            scoped,
            SpawnOrigin::OperatorTerminal,
            "tokio::spawn(LAUNCH_ORIGIN.scope(origin, ..)) must preserve the operator origin"
        );

        // 4. THE REGRESSION, pinned: a BARE `tokio::spawn` inside the scope does not
        //    inherit the task-local, so the operator silently becomes `Scheduler` —
        //    autonomous — and the Run-now button starts answering 409 while the
        //    device is drained. Nothing in the type system says this; this does.
        let bare = LAUNCH_ORIGIN
            .scope(SpawnOrigin::OperatorTerminal, async {
                tokio::spawn(async { launch_origin() })
                    .await
                    .expect("bare spawn")
            })
            .await;
        assert_eq!(
            bare,
            SpawnOrigin::Scheduler,
            "a bare tokio::spawn LOSES the task-local — if this ever reads OperatorTerminal \
             the propagation changed and the comment on `launch_origin` needs rewriting; if a \
             hop on the operator path ever adopts this shape, the operator is silently \
             downgraded to autonomous"
        );
        assert!(
            bare.is_autonomous() && !scoped.is_autonomous(),
            "the downgrade is exactly a move from operator to autonomous"
        );
    }

    use crate::test_env::{env_lock, EnvVarRestore};

    #[test]
    fn boot_restore_trigger_selects_only_an_enabled_task_of_that_name() {
        let mk = |name: &str, enabled: bool| {
            let mut t = ScheduledTask::new(
                name.to_string(),
                None,
                crate::scheduler::schedule_expression_default(),
                crate::scheduler::scheduled_task_type_default(),
            );
            t.enabled = enabled;
            t
        };
        let tasks = vec![
            mk("other", true),
            mk(BOOT_RESTORE_TRIGGER_TASK, false),
            mk("other-2", true),
        ];
        assert!(select_boot_restore_task(&tasks, BOOT_RESTORE_TRIGGER_TASK).is_none());
        let mut tasks = tasks;
        tasks.push(mk(BOOT_RESTORE_TRIGGER_TASK, true));
        let hit = select_boot_restore_task(&tasks, BOOT_RESTORE_TRIGGER_TASK).unwrap();
        assert!(hit.enabled && hit.name == BOOT_RESTORE_TRIGGER_TASK);
        assert!(select_boot_restore_task(&[], BOOT_RESTORE_TRIGGER_TASK).is_none());
    }

    #[tokio::test]
    async fn test_scheduler_service_creation() {
        let service = SchedulerService::new(None);
        assert_eq!(service.check_interval_secs, 60);
    }

    #[tokio::test]
    async fn test_running_tasks_tracking() {
        let service = SchedulerService::new(None);

        // Initially empty
        let running = service.get_running_tasks().await;
        assert!(running.is_empty());

        // Add a task
        {
            let mut running = service.running_tasks.write().await;
            running.push("test-task".to_string());
        }

        // Should be running
        assert!(service.is_task_running("test-task").await);
        assert!(!service.is_task_running("other-task").await);
    }

    // ========================================================================
    // `/prompts/run` launch tests (launch_prompt / launch_auto_fix). The
    // RemoteAgent dispatcher no longer goes through this route — Phase 5b of
    // plan `2026-09-13-nightly-return-to-main-sweep` moved it onto the in-binary
    // spawn seam (`crate::scheduler_remote_agent`), whose pure parts are tested
    // there.
    //
    // These exercise the HTTP boundary only — we never actually spawn Claude.
    // A tiny axum mock listens on a random port; QONTINUI_PORT is set so
    // `self_base_url()` (env-only path; AppState is None in tests) targets
    // it. Each test asserts the shape of the request body and the
    // success/error mapping of the response.
    //
    // Tests are serialized via a process-wide mutex because they all
    // mutate the QONTINUI_PORT env var.
    // ========================================================================

    /// Each test sets `QONTINUI_PORT` to its mock's random port. `EnvVarRestore`
    /// (below, via `restore_port()`) restores the *prior* value on drop —
    /// including the panic path — so the test neither leaks its mock's
    /// (now-closed) port nor wipes a `QONTINUI_PORT` the developer already had
    /// set, which any later test in this binary that reads it (via
    /// `launch_env::RunnerLaunchEnv::read`, `mcp::types::get_mcp_api_port`)
    /// would otherwise observe as missing/dead. The shared `env_lock()` gives
    /// serialization; this restore gives cleanup.
    ///
    /// Note: these `#[tokio::test]`s hold `env_lock()` across the mock-server
    /// round-trip because `launch_prompt` reads `QONTINUI_PORT` *during*
    /// the awaited HTTP call, so the read must stay inside the lock. The mock
    /// is on localhost (sub-ms), so the extra serialization against other env
    /// tests in the binary is negligible — and correctness (no cross-module
    /// env race) is worth it.
    fn restore_port() -> EnvVarRestore {
        EnvVarRestore::capture(&["QONTINUI_PORT"])
    }

    /// Spin up a tiny axum mock on a random localhost port that captures
    /// the most recent `/prompts/run` body and replies with `response`.
    /// Returns `(port, captured_body)` so the test can assert on the body
    /// after `launch_prompt` returns.
    async fn spawn_prompts_run_mock(
        response: axum::response::Response,
    ) -> (u16, Arc<tokio::sync::Mutex<Option<serde_json::Value>>>) {
        use axum::{extract::State, routing::post, Router};

        let captured = Arc::new(tokio::sync::Mutex::new(None::<serde_json::Value>));
        // The axum response is consumed once, so we wrap it in an Option +
        // Mutex and take() it on the first request.
        let response_slot = Arc::new(tokio::sync::Mutex::new(Some(response)));

        async fn handler(
            State((captured, response_slot)): State<(
                Arc<tokio::sync::Mutex<Option<serde_json::Value>>>,
                Arc<tokio::sync::Mutex<Option<axum::response::Response>>>,
            )>,
            axum::Json(body): axum::Json<serde_json::Value>,
        ) -> axum::response::Response {
            *captured.lock().await = Some(body);
            response_slot.lock().await.take().unwrap_or_else(|| {
                axum::response::Response::builder()
                    .status(500)
                    .body(axum::body::Body::from("mock response already consumed"))
                    .unwrap()
            })
        }

        let app = Router::new()
            .route("/prompts/run", post(handler))
            .with_state((captured.clone(), response_slot));

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();

        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });

        // Best-effort wait for the listener to be accepting.
        tokio::time::sleep(tokio::time::Duration::from_millis(50)).await;

        (port, captured)
    }

    fn ok_response(body: serde_json::Value) -> axum::response::Response {
        axum::response::Response::builder()
            .status(200)
            .header("content-type", "application/json")
            .body(axum::body::Body::from(serde_json::to_vec(&body).unwrap()))
            .unwrap()
    }

    /// Scheduler defect fixed in plan `2026-09-13-drained-runner-never-reaches-idle`
    /// Phase 3: `launch_prompt` POSTed `/prompts/{id}/run`, which no router
    /// registers. The mock registers ONLY `/prompts/run` (the real route) and
    /// answers in the real `ApiResponse` envelope, so this is red against the
    /// old path and the old top-level-only session-id read.
    #[tokio::test]
    async fn test_launch_prompt_runs_a_saved_prompt_through_the_registered_route() {
        let _env_lock = env_lock();
        let _env = restore_port();

        let envelope = serde_json::to_value(crate::mcp::types::ApiResponse::success(
            serde_json::json!({ "session_id": "sid-saved", "task_run_id": "sid-saved" }),
        ))
        .unwrap();
        let (port, captured) = spawn_prompts_run_mock(ok_response(envelope)).await;
        std::env::set_var("QONTINUI_PORT", port.to_string());

        let service = SchedulerService::new(None);
        let result = service.launch_prompt("prompt-42", Some(3)).await;

        assert_eq!(result.unwrap(), "sid-saved");
        let body = captured.lock().await.clone().expect("no body captured");
        assert_eq!(body["prompt_id"], "prompt-42");
        assert_eq!(body["max_sessions"], 3);
    }

    #[test]
    fn saved_prompt_run_request_matches_the_run_prompt_route_contract() {
        let body = saved_prompt_run_request("p1", None);
        assert_eq!(RUN_PROMPT_PATH, "/prompts/run");
        assert_eq!(body, serde_json::json!({ "prompt_id": "p1" }));
        // The body deserializes as the route's own request type, mode 1.
        let req: crate::mcp::ai_session::RunPromptRequest =
            serde_json::from_value(saved_prompt_run_request("p1", Some(2))).unwrap();
        assert_eq!(req.prompt_id.as_deref(), Some("p1"));
        assert_eq!(req.max_sessions, Some(2));
        // And that route is the one the runner actually registers.
        let routes = include_str!("mcp/ai_session.rs");
        assert!(routes.contains(r#".route("/prompts/run", post(run_prompt_http))"#));
    }

    #[test]
    fn run_prompt_session_id_reads_the_envelope_and_a_bare_body() {
        assert_eq!(
            run_prompt_session_id(
                &serde_json::json!({"success": true, "data": {"session_id": "a"}})
            ),
            Some("a".to_string())
        );
        assert_eq!(
            run_prompt_session_id(&serde_json::json!({"session_id": "b"})),
            Some("b".to_string())
        );
        assert_eq!(
            run_prompt_session_id(&serde_json::json!({"success": true})),
            None
        );
    }

    #[test]
    fn only_ai_spawning_task_types_are_held_by_the_drain() {
        let spawning = [
            ScheduledTaskType::Prompt {
                prompt_id: "p".into(),
                max_sessions: None,
            },
            ScheduledTaskType::AutoFix {
                check_findings: true,
                force_run: false,
            },
            ScheduledTaskType::Watcher {
                watcher_id: "w".into(),
            },
            ScheduledTaskType::Workflow {
                workflow_name: "wf".into(),
                config_path: None,
                monitor_index: None,
                workflow_id: Some("id".into()),
            },
        ];
        let quiet = [
            ScheduledTaskType::Workflow {
                workflow_name: "legacy".into(),
                config_path: Some("c.json".into()),
                monitor_index: None,
                workflow_id: None,
            },
            ScheduledTaskType::Script {
                command: "bash x.sh".into(),
                working_directory: None,
                timeout_seconds: None,
            },
            ScheduledTaskType::Command {
                program: "terraform".into(),
                args: vec!["plan".into()],
                working_directory: None,
                timeout_seconds: None,
                output: qontinui_types::scheduler::CommandOutput::Discard,
                detach: false,
            },
            ScheduledTaskType::BackgroundCapture {
                monitor_index: None,
                capture_interval_secs: 60,
                capture_on_focus_change: true,
            },
        ];
        assert!(spawning.iter().all(task_spawns_ai_session));
        assert!(!quiet.iter().any(task_spawns_ai_session));

        let items: Vec<ScheduledTaskType> = spawning.iter().chain(quiet.iter()).cloned().collect();
        let (runnable, held) = partition_for_drain(
            items.clone(),
            &crate::coord_drain_state::DrainGate::Allow,
            task_spawns_ai_session,
        );
        assert_eq!((runnable.len(), held.len()), (8, 0));
        let (runnable, held) = partition_for_drain(
            items,
            &crate::coord_drain_state::DrainGate::Defer {
                reason: "drained".into(),
                class: crate::coord_drain_state::DeferClass::Drained,
            },
            task_spawns_ai_session,
        );
        assert_eq!((runnable.len(), held.len()), (4, 4));
        assert!(!runnable.iter().any(task_spawns_ai_session));
    }

    #[test]
    fn a_hold_is_logged_once_per_episode() {
        let ids = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        let mut prev = std::collections::HashSet::new();
        // First pass: both tasks enter the hold.
        assert_eq!(
            hold_transitions(&mut prev, &ids(&["a", "b"])),
            ids(&["a", "b"])
        );
        // Same hold on the next tick: nothing new to log.
        assert!(hold_transitions(&mut prev, &ids(&["a", "b"])).is_empty());
        // A third task joins: only it is new.
        assert_eq!(
            hold_transitions(&mut prev, &ids(&["a", "b", "c"])),
            ids(&["c"])
        );
        // The gate opens (nothing held): the episode ends...
        assert!(hold_transitions(&mut prev, &[]).is_empty());
        assert!(prev.is_empty());
        // ...so the next hold logs again.
        assert_eq!(hold_transitions(&mut prev, &ids(&["a"])), ids(&["a"]));
    }

    // ========================================================================
    // Phase B — Missed-run reconciler tests
    //
    // These exercise the pure helpers (`iter_slots_in_window`,
    // `plan_catch_up_actions`) which carry the policy logic. The DB-driven
    // `reconcile_missed_runs` orchestration is integration-tested via the
    // existing live-PG harness (`new_blocking_for_test`); see the
    // `proj_pg_dual_schema_runner_public.md` memory entry for fixture setup.
    // ========================================================================

    /// Build an `Interval` schedule for the given seconds.
    fn interval(secs: u64) -> ScheduleExpression {
        ScheduleExpression::Interval(secs)
    }

    #[test]
    fn reconciler_iter_slots_interval_basic() {
        // 1h interval, 6h window → 6 slots.
        let now = Utc::now();
        let from = now - chrono::Duration::hours(6);
        let to = now;
        let slots = iter_slots_in_window(&interval(3600), from, to, ScheduleZone::Utc);
        assert_eq!(slots.len(), 6, "expected 6 hourly slots in 6h window");
        // First slot should be from + 1h, last should be from + 6h == to.
        assert_eq!(
            slots.first().copied(),
            Some(from + chrono::Duration::hours(1))
        );
        assert_eq!(
            slots.last().copied(),
            Some(from + chrono::Duration::hours(6))
        );
    }

    #[test]
    fn reconciler_iter_slots_interval_empty_window() {
        // to <= from → empty.
        let now = Utc::now();
        let slots = iter_slots_in_window(&interval(60), now, now, ScheduleZone::Utc);
        assert!(slots.is_empty());

        let slots = iter_slots_in_window(
            &interval(60),
            now,
            now - chrono::Duration::seconds(1),
            ScheduleZone::Utc,
        );
        assert!(slots.is_empty());
    }

    #[test]
    fn reconciler_iter_slots_cron_5_field_normalized() {
        // Hourly at minute 0. From 00:30 to 07:00 (390 min later) the
        // top-of-hour slots strictly after `from` and `<= to` are
        // 01:00..=07:00 = 7 slots. The window-end is inclusive, matching
        // the doc-comment's `[from, to]` semantics.
        let from = chrono::DateTime::parse_from_rfc3339("2026-01-01T00:30:00Z")
            .unwrap()
            .with_timezone(&Utc);
        let to = from + chrono::Duration::minutes(390); // exactly 07:00
        let slots = iter_slots_in_window(
            &ScheduleExpression::Cron("0 * * * *".to_string()),
            from,
            to,
            ScheduleZone::Utc,
        );
        assert_eq!(slots.len(), 7, "expected 01:00..=07:00 inclusive");
        // First slot is 01:00.
        let first = chrono::DateTime::parse_from_rfc3339("2026-01-01T01:00:00Z")
            .unwrap()
            .with_timezone(&Utc);
        assert_eq!(slots[0], first);
        // Last slot is exactly 07:00 (== to).
        let last = chrono::DateTime::parse_from_rfc3339("2026-01-01T07:00:00Z")
            .unwrap()
            .with_timezone(&Utc);
        assert_eq!(slots.last().copied(), Some(last));
    }

    /// Phase 5a: a missed-slot reconcile across a DST boundary walks one slot
    /// per LOCAL day, at the UTC instant each side of the transition puts
    /// 04:20 local — the reconciler and the live scheduler share the one
    /// zone-aware door (`crate::scheduler::cron_after`).
    #[test]
    fn reconciler_iter_slots_cron_across_a_dst_boundary_in_a_named_zone() {
        let utc = |s: &str| {
            chrono::DateTime::parse_from_rfc3339(s)
                .expect("rfc3339")
                .with_timezone(&Utc)
        };
        let berlin = ScheduleZone::Named(chrono_tz::Europe::Berlin);
        let slots = iter_slots_in_window(
            &ScheduleExpression::Cron("20 4 * * *".to_string()),
            utc("2026-03-27T12:00:00Z"),
            utc("2026-03-30T12:00:00Z"),
            berlin,
        );
        assert_eq!(
            slots,
            vec![
                utc("2026-03-28T03:20:00Z"), // CET, UTC+1
                utc("2026-03-29T02:20:00Z"), // CEST from 01:00Z that morning
                utc("2026-03-30T02:20:00Z"),
            ]
        );
        // The same window in UTC is what the pre-5a reconciler produced —
        // 04:20Z every day, i.e. 06:20 local after the transition.
        let in_utc = iter_slots_in_window(
            &ScheduleExpression::Cron("20 4 * * *".to_string()),
            utc("2026-03-27T12:00:00Z"),
            utc("2026-03-30T12:00:00Z"),
            ScheduleZone::Utc,
        );
        assert_eq!(in_utc[1], utc("2026-03-29T04:20:00Z"));
    }

    #[test]
    fn reconciler_iter_slots_once_inside_window() {
        let from = chrono::DateTime::parse_from_rfc3339("2026-01-01T00:00:00Z")
            .unwrap()
            .with_timezone(&Utc);
        let to = from + chrono::Duration::hours(2);
        let target = from + chrono::Duration::hours(1);
        let slots = iter_slots_in_window(
            &ScheduleExpression::Once(target.to_rfc3339()),
            from,
            to,
            ScheduleZone::Utc,
        );
        assert_eq!(slots, vec![target]);
    }

    #[test]
    fn reconciler_iter_slots_once_outside_window_returns_empty() {
        let from = chrono::DateTime::parse_from_rfc3339("2026-01-01T00:00:00Z")
            .unwrap()
            .with_timezone(&Utc);
        let to = from + chrono::Duration::hours(2);

        // Before window.
        let before = from - chrono::Duration::hours(1);
        assert!(iter_slots_in_window(
            &ScheduleExpression::Once(before.to_rfc3339()),
            from,
            to,
            ScheduleZone::Utc
        )
        .is_empty());

        // After window.
        let after = to + chrono::Duration::hours(1);
        assert!(iter_slots_in_window(
            &ScheduleExpression::Once(after.to_rfc3339()),
            from,
            to,
            ScheduleZone::Utc
        )
        .is_empty());

        // Exactly at `from` is excluded (same convention as cron's
        // `after(&from)`).
        assert!(iter_slots_in_window(
            &ScheduleExpression::Once(from.to_rfc3339()),
            from,
            to,
            ScheduleZone::Utc
        )
        .is_empty());
    }

    #[test]
    fn reconciler_iter_slots_condition_returns_empty() {
        use crate::scheduler::ConditionScheduleConfig;
        let now = Utc::now();
        let slots = iter_slots_in_window(
            &ScheduleExpression::Condition(ConditionScheduleConfig::default()),
            now - chrono::Duration::hours(6),
            now,
            ScheduleZone::Utc,
        );
        assert!(slots.is_empty());
    }

    /// Build six hourly slots ending at `now` for a task that's been down
    /// for 6h, used as a fixture by the policy tests.
    fn six_hourly_missed_slots() -> Vec<DateTime<Utc>> {
        let now = chrono::DateTime::parse_from_rfc3339("2026-04-26T12:00:00Z")
            .unwrap()
            .with_timezone(&Utc);
        (1..=6)
            .map(|h| now - chrono::Duration::hours(7 - h as i64))
            .collect()
    }

    #[test]
    fn reconciler_policy_run_once_collapses_to_latest() {
        let missed = six_hourly_missed_slots();
        let actions = plan_catch_up_actions(&missed, CatchUpPolicy::RunOnce);
        assert_eq!(actions.len(), 1, "RunOnce must collapse to one enqueue");
        match &actions[0] {
            CatchUpAction::Enqueue { scheduled_for } => {
                assert_eq!(*scheduled_for, *missed.last().unwrap());
            }
            other => panic!("expected Enqueue, got {:?}", other),
        }
    }

    #[test]
    fn reconciler_policy_run_enqueues_all() {
        let missed = six_hourly_missed_slots();
        let actions = plan_catch_up_actions(&missed, CatchUpPolicy::Run);
        assert_eq!(actions.len(), 6);
        for (i, action) in actions.iter().enumerate() {
            match action {
                CatchUpAction::Enqueue { scheduled_for } => {
                    assert_eq!(*scheduled_for, missed[i]);
                }
                other => panic!("expected Enqueue, got {:?}", other),
            }
        }
    }

    #[test]
    fn reconciler_policy_skip_inserts_missed_runner_down() {
        let missed = six_hourly_missed_slots();
        let actions = plan_catch_up_actions(&missed, CatchUpPolicy::Skip);
        assert_eq!(actions.len(), 6);
        for (i, action) in actions.iter().enumerate() {
            match action {
                CatchUpAction::Skip { scheduled_for } => {
                    assert_eq!(*scheduled_for, missed[i]);
                }
                other => panic!("expected Skip, got {:?}", other),
            }
        }
    }

    #[test]
    fn reconciler_policy_empty_missed_yields_no_actions() {
        let actions = plan_catch_up_actions(&[], CatchUpPolicy::Run);
        assert!(actions.is_empty());
        let actions = plan_catch_up_actions(&[], CatchUpPolicy::RunOnce);
        assert!(actions.is_empty());
        let actions = plan_catch_up_actions(&[], CatchUpPolicy::Skip);
        assert!(actions.is_empty());
    }

    #[test]
    fn reconciler_grace_window_excludes_recent_slots() {
        // Simulate the reconciler's window computation: window_end =
        // now - grace. A slot 4 minutes ago should fall *after* window_end
        // (i.e. excluded) given a 5-minute grace, while 6 minutes ago is
        // before window_end (included).
        let now = chrono::DateTime::parse_from_rfc3339("2026-04-26T12:00:00Z")
            .unwrap()
            .with_timezone(&Utc);
        let grace = chrono::Duration::seconds(300);
        let window_end = now - grace; // = 11:55:00

        // The lookback start needs to bracket both candidates strictly.
        let lookback_start = now - chrono::Duration::hours(1);

        // Use a 1-minute interval so the window emits slots at every minute
        // inside (lookback_start, window_end]. The "4 minutes ago" slot
        // (11:56) should be absent; the "6 minutes ago" slot (11:54)
        // should be present.
        let slots =
            iter_slots_in_window(&interval(60), lookback_start, window_end, ScheduleZone::Utc);

        let four_min_ago = now - chrono::Duration::minutes(4);
        let six_min_ago = now - chrono::Duration::minutes(6);

        assert!(
            !slots.contains(&four_min_ago),
            "slot 4 minutes ago must NOT be in [start, now-grace]"
        );
        assert!(
            slots.contains(&six_min_ago),
            "slot 6 minutes ago MUST be in [start, now-grace]"
        );
    }

    #[test]
    fn reconciler_first_time_task_window_starts_at_created_at() {
        // For a task with no successful runs, the lookback start is
        // `created_at`. Verify the slot iterator yields slots strictly after
        // `created_at` (not at it) so we don't double-count the initial
        // tick. This is enforced by `cron::Schedule::after(&from)` and the
        // interval branch's `from + step` initialiser — assert here so a
        // future refactor can't silently break the contract.
        let created_at = chrono::DateTime::parse_from_rfc3339("2026-04-26T00:00:00Z")
            .unwrap()
            .with_timezone(&Utc);
        let now = created_at + chrono::Duration::hours(3);
        let grace = chrono::Duration::seconds(300);
        let window_end = now - grace;

        let slots =
            iter_slots_in_window(&interval(3600), created_at, window_end, ScheduleZone::Utc);
        // 3h - 5min = 2h55min. With hourly slots from created_at + 1h, we
        // get slots at +1h, +2h. (+3h would land at exactly `now`, which is
        // past window_end.)
        assert_eq!(slots.len(), 2);
        assert!(slots.iter().all(|s| *s > created_at));
        assert!(slots.iter().all(|s| *s <= window_end));
    }

    // ========================================================================
    // Phase C — Failure-aware rescheduling tests
    //
    // The DB-driven `apply_launch_failure_backoff` orchestration is
    // covered indirectly by the integration harness (a live PG via
    // `new_blocking_for_test`). The pure `compute_launch_failed_next_run`
    // helper plus `ScheduledTaskExt::{record_launch_failure,
    // launch_failure_backoff, reset_launch_failures}` carry the actual
    // policy and are unit-tested here without a database.
    // ========================================================================

    use crate::scheduler::{
        compute_next_run, schedule_expression_default, scheduled_task_type_default,
    };

    fn fixture_task(base_backoff: u32) -> ScheduledTask {
        let mut task = ScheduledTask::new(
            "Phase C fixture".to_string(),
            None,
            schedule_expression_default(),
            scheduled_task_type_default(),
        );
        task.launch_failure_backoff_seconds = base_backoff;
        task
    }

    #[test]
    fn launch_fail_compute_next_run_picks_backoff_when_later() {
        // Cron is hourly; backoff is 240s (4 min). The hourly cron will
        // fire much later than `now + 4min`, so the cron wins.
        let now = chrono::DateTime::parse_from_rfc3339("2026-04-26T12:30:00Z")
            .unwrap()
            .with_timezone(&Utc);
        let normal_next = Some(now + chrono::Duration::minutes(30)); // top of next hour
        let backoff = Some(chrono::Duration::seconds(240));

        let next =
            compute_launch_failed_next_run(normal_next, backoff, now).expect("next_run is Some");
        assert_eq!(next, normal_next.unwrap());
        // Distance from now should be > backoff (cron-driven)
        assert!((next - now).num_seconds() > 240);
    }

    #[test]
    fn launch_fail_compute_next_run_picks_backoff_when_earlier_normal() {
        // Cron's natural fire is in 30s; backoff is 60s. Backoff wins —
        // we never want to *pull in* the schedule earlier than it would
        // naturally be, but we do want to push it back to at least
        // `now + backoff`.
        let now = chrono::DateTime::parse_from_rfc3339("2026-04-26T12:00:00Z")
            .unwrap()
            .with_timezone(&Utc);
        let normal_next = Some(now + chrono::Duration::seconds(30));
        let backoff = Some(chrono::Duration::seconds(60));

        let next =
            compute_launch_failed_next_run(normal_next, backoff, now).expect("next_run is Some");
        assert_eq!((next - now).num_seconds(), 60);
    }

    #[test]
    fn launch_fail_compute_next_run_no_normal_uses_backoff() {
        // `Once` schedule already fired → normal_next = None. With a
        // backoff present we still set a future fire time to preserve
        // any one-shot retry semantics.
        let now = chrono::DateTime::parse_from_rfc3339("2026-04-26T12:00:00Z")
            .unwrap()
            .with_timezone(&Utc);
        let next = compute_launch_failed_next_run(None, Some(chrono::Duration::seconds(120)), now)
            .expect("next_run is Some");
        assert_eq!((next - now).num_seconds(), 120);
    }

    #[test]
    fn launch_fail_compute_next_run_no_normal_no_backoff_yields_none() {
        let now = Utc::now();
        assert!(compute_launch_failed_next_run(None, None, now).is_none());
    }

    #[test]
    fn launch_fail_compute_next_run_no_backoff_keeps_normal() {
        // Defensive case: `launch_failure_backoff()` returned None even
        // though we're on the LaunchFailed path (e.g., misconfigured
        // base of 0). Don't lose the normal schedule.
        let now = Utc::now();
        let normal = Some(now + chrono::Duration::hours(1));
        let next = compute_launch_failed_next_run(normal, None, now).expect("next_run is Some");
        assert_eq!(next, normal.unwrap());
    }

    #[test]
    fn launch_fail_three_consecutive_pushes_next_run_by_240s() {
        // Plan check: 3 consecutive launch failures → backoff = 60 *
        // 2^(3-1) = 240s. With a far-future cron's normal next run, the
        // backoff is the floor; with no schedule (Once already fired),
        // it's also exactly 240s. Use an Interval(7200) (2h) so the
        // backoff path exercised here is the "backoff < normal_next"
        // case — next_run distance from now must be ~7200s, NOT 240s.
        let now = chrono::DateTime::parse_from_rfc3339("2026-04-26T12:00:00Z")
            .unwrap()
            .with_timezone(&Utc);

        let mut task = fixture_task(60);
        task.schedule = ScheduleExpression::Interval(7200);

        // Simulate three consecutive launch failures.
        task.record_launch_failure();
        task.record_launch_failure();
        task.record_launch_failure();
        assert_eq!(task.consecutive_launch_failures, 3);

        let backoff = task.launch_failure_backoff().expect("backoff present");
        assert_eq!(backoff.num_seconds(), 240);

        let normal_next = compute_next_run(&task.schedule, now, ScheduleZone::Utc);
        let next = compute_launch_failed_next_run(normal_next, Some(backoff), now)
            .expect("next_run is Some");
        // Cron/interval far-future wins, not the 240s backoff.
        assert_eq!((next - now).num_seconds(), 7200);
    }

    #[test]
    fn launch_fail_three_consecutive_with_short_schedule_uses_backoff() {
        // Same 3-failure scenario but with a 30s interval — backoff is
        // 240s, normal_next is 30s away → backoff wins.
        let now = chrono::DateTime::parse_from_rfc3339("2026-04-26T12:00:00Z")
            .unwrap()
            .with_timezone(&Utc);

        let mut task = fixture_task(60);
        task.schedule = ScheduleExpression::Interval(30);

        task.record_launch_failure();
        task.record_launch_failure();
        task.record_launch_failure();

        let backoff = task.launch_failure_backoff().expect("backoff present");
        let normal_next = compute_next_run(&task.schedule, now, ScheduleZone::Utc);
        let next = compute_launch_failed_next_run(normal_next, Some(backoff), now)
            .expect("next_run is Some");

        // 240s backoff overrides the 30s natural cadence.
        assert_eq!((next - now).num_seconds(), 240);
    }

    #[test]
    fn launch_fail_then_success_then_fail_resets_streak() {
        // The "failure → success → failure" resilience pattern from the
        // plan: after a successful start the counter is zeroed, so the
        // next failure starts the sequence over from base (60s), not
        // from 480s as it would if we kept counting.
        let mut task = fixture_task(60);

        // 3 failures
        for _ in 0..3 {
            task.record_launch_failure();
        }
        assert_eq!(task.launch_failure_backoff().unwrap().num_seconds(), 240);

        // Success — counter reset.
        task.reset_launch_failures();
        assert!(task.launch_failure_backoff().is_none());

        // Next failure starts the sequence over.
        task.record_launch_failure();
        assert_eq!(task.launch_failure_backoff().unwrap().num_seconds(), 60);
    }

    #[test]
    fn launch_fail_records_carry_status_through_execution_record() {
        // `mark_launch_failed` must set status to LaunchFailed (distinct
        // from runtime Failed). This is what drives the backoff trigger
        // in `finalize_sync_execution` and `launch_and_poll`.
        let mut record = <TaskExecutionRecord as TaskExecutionRecordExt>::new();
        record.mark_launch_failed(Some("workflow file missing".to_string()));
        assert!(matches!(record.status, ScheduledTaskStatus::LaunchFailed));
        assert!(!record.success);
        assert_eq!(
            record.error_message.as_deref(),
            Some("workflow file missing")
        );
        assert!(record.ended_at.is_some());

        // Distinct from `complete(false, _)` which yields runtime Failed.
        let mut runtime_record = <TaskExecutionRecord as TaskExecutionRecordExt>::new();
        runtime_record.complete(false, Some("runtime error".to_string()));
        assert!(matches!(runtime_record.status, ScheduledTaskStatus::Failed));
    }

    // ========================================================================
    // `require_probe` (plan 2026-09-29-quiet-is-measured-by-session-existence-
    // and-machine-wide-so-a-24x7-box-never-gets-one, Phase 4b). Each "tick"
    // below walks the same path `tick()` does for one task — `task_is_due`,
    // the Condition rearm check, `gate_conditions` — minus the database, with
    // the probe's rate-limit clock driven one 60 s tick per iteration.
    // ========================================================================

    use crate::scheduler::{ProbeCondition, ScheduleConditions, ScheduleZone};

    /// A probe that exits 0 only from its `flip_at`-th run on, counting runs
    /// in `counter`.
    #[cfg(unix)]
    fn counting_probe(counter: &std::path::Path, flip_at: u32) -> ProbeCondition {
        let c = counter.display();
        ProbeCondition {
            enabled: true,
            command: vec![
                "sh".into(),
                "-c".into(),
                format!(
                    "n=$(cat '{c}' 2>/dev/null || echo 0); n=$((n+1)); echo $n > '{c}'; \
                     [ \"$n\" -ge {flip_at} ]"
                ),
            ],
            poll_seconds: 60,
            timeout_seconds: 10,
        }
    }

    #[cfg(unix)]
    fn probe_runs(counter: &std::path::Path) -> u32 {
        std::fs::read_to_string(counter)
            .ok()
            .and_then(|s| s.trim().parse().ok())
            .unwrap_or(0)
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_cron_task_waits_for_its_probe_and_runs_exactly_once() {
        let dir = tempfile::tempdir().unwrap();
        let counter = dir.path().join("runs");
        let service = SchedulerService::new(None);
        let mut task = ScheduledTask::new(
            "probe-gated cron".to_string(),
            None,
            ScheduleExpression::Cron("0 20 7 * * *".to_string()),
            scheduled_task_type_default(),
        );
        task.conditions = Some(ScheduleConditions {
            require_probe: Some(counting_probe(&counter, 3)),
            timeout_minutes: Some(180),
            ..Default::default()
        });
        assert!(task.has_conditions());
        // The cron slot has just passed.
        task.next_run = Some((Utc::now() - chrono::Duration::seconds(1)).to_rfc3339());

        let t0 = std::time::Instant::now();
        let mut fired_on = Vec::new();
        for tick in 0..8u64 {
            let now = Utc::now();
            if !task_is_due(&task, now) {
                continue;
            }
            let at = t0 + std::time::Duration::from_secs(60 * tick);
            match service.gate_conditions(&task, at).await {
                ConditionGate::Fire => {
                    fired_on.push(tick);
                    task.condition_status = None;
                    task.next_run = compute_next_run(&task.schedule, now, ScheduleZone::Utc)
                        .map(|dt| dt.to_rfc3339());
                }
                ConditionGate::Wait(status) => {
                    assert_eq!(status.probe_met, Some(false));
                    assert_eq!(status.probe_detail.as_deref(), Some("exit 1"));
                    task.condition_status = Some(status);
                }
                ConditionGate::TimedOut => panic!("no timeout inside 8 minutes"),
            }
        }
        assert_eq!(
            fired_on,
            vec![2],
            "fires on the tick the probe first exits 0, once"
        );
        assert_eq!(
            probe_runs(&counter),
            3,
            "no probe runs after the slot fired"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_cron_wait_times_out_and_forgets_the_probe() {
        let service = SchedulerService::new(None);
        let mut task = ScheduledTask::new(
            "probe-gated cron".to_string(),
            None,
            ScheduleExpression::Cron("0 20 7 * * *".to_string()),
            scheduled_task_type_default(),
        );
        task.conditions = Some(ScheduleConditions {
            require_probe: Some(ProbeCondition {
                enabled: true,
                command: vec!["false".into()],
                poll_seconds: 60,
                timeout_seconds: 5,
            }),
            timeout_minutes: Some(30),
            ..Default::default()
        });
        let mut status = condition_status_default();
        status.waiting_since = (Utc::now() - chrono::Duration::minutes(31)).to_rfc3339();
        task.condition_status = Some(status);
        let gate = service
            .gate_conditions(&task, std::time::Instant::now())
            .await;
        assert!(matches!(gate, ConditionGate::TimedOut), "{gate:?}");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_condition_task_fires_when_its_probe_is_met_and_honours_rearm_delay() {
        let dir = tempfile::tempdir().unwrap();
        let counter = dir.path().join("runs");
        let service = SchedulerService::new(None);
        let mut task = ScheduledTask::new(
            "probe-gated condition".to_string(),
            None,
            ScheduleExpression::Condition(crate::scheduler::ConditionScheduleConfig {
                rearm_delay_minutes: 3,
            }),
            scheduled_task_type_default(),
        );
        // Always met from the first run.
        task.conditions = Some(ScheduleConditions {
            require_probe: Some(counting_probe(&counter, 1)),
            ..Default::default()
        });

        let t0 = std::time::Instant::now();
        let mut fired_on: Vec<u64> = Vec::new();
        for tick in 0..10u64 {
            let now = Utc::now();
            task.next_run =
                compute_next_run(&task.schedule, now, ScheduleZone::Utc).map(|dt| dt.to_rfc3339());
            // The last run ended `tick - last_fire` simulated minutes ago.
            if let Some(&last) = fired_on.last() {
                let mut record = <TaskExecutionRecord as TaskExecutionRecordExt>::new();
                record.complete(true, None);
                record.ended_at =
                    Some((now - chrono::Duration::minutes((tick - last) as i64)).to_rfc3339());
                task.last_run = Some(record);
            }
            if !task_is_due(&task, now) || !task.is_rearm_ready() {
                continue;
            }
            let at = t0 + std::time::Duration::from_secs(60 * tick);
            match service.gate_conditions(&task, at).await {
                ConditionGate::Fire => fired_on.push(tick),
                other => panic!("an always-met probe must fire when rearmed, got {other:?}"),
            }
        }
        assert_eq!(
            fired_on,
            vec![0, 3, 6, 9],
            "one run per 3-minute rearm delay"
        );
        assert_eq!(
            probe_runs(&counter),
            4,
            "the probe runs only when the rearm delay lets the task be evaluated"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn the_probe_is_not_run_while_another_condition_is_unmet() {
        let dir = tempfile::tempdir().unwrap();
        let counter = dir.path().join("runs");
        let watched = dir.path().join("repo");
        std::fs::create_dir(&watched).unwrap();
        std::fs::write(watched.join("fresh"), "just now").unwrap();
        let service = SchedulerService::new(None);
        let mut task = ScheduledTask::new(
            "two conditions".to_string(),
            None,
            ScheduleExpression::Cron("0 20 7 * * *".to_string()),
            scheduled_task_type_default(),
        );
        task.conditions = Some(ScheduleConditions {
            require_repo_inactive: Some(crate::scheduler::RepositoryInactiveCondition {
                enabled: true,
                repositories: vec![RepositoryWatch {
                    path: watched.display().to_string(),
                    inactive_minutes: 60,
                }],
            }),
            require_probe: Some(counting_probe(&counter, 1)),
            ..Default::default()
        });
        match service
            .gate_conditions(&task, std::time::Instant::now())
            .await
        {
            ConditionGate::Wait(status) => {
                assert_eq!(status.probe_met, None);
                assert_eq!(
                    status.probe_detail.as_deref(),
                    Some("not run: another condition is not met")
                );
            }
            other => panic!("a freshly modified repo must hold the task, got {other:?}"),
        }
        assert_eq!(probe_runs(&counter), 0);
    }

    #[test]
    fn an_enabled_probe_with_no_command_still_gates_the_task() {
        let mut task = fixture_task(60);
        task.conditions = Some(ScheduleConditions {
            require_probe: Some(ProbeCondition {
                enabled: true,
                command: Vec::new(),
                poll_seconds: 60,
                timeout_seconds: 5,
            }),
            ..Default::default()
        });
        assert!(
            task.has_conditions(),
            "dropping a broken probe would run the task ungated"
        );
    }

    /// `EVALUATED_CONDITIONS` is the capability list `/health` serves; it must
    /// name exactly the fields `ScheduleConditions` carries, so a schema field
    /// added without an evaluator (or the reverse) fails here.
    #[test]
    fn evaluated_conditions_match_the_schedule_conditions_shape() {
        let full = ScheduleConditions {
            require_idle: Some(crate::scheduler::IdleCondition { enabled: true }),
            require_repo_inactive: Some(crate::scheduler::RepositoryInactiveCondition {
                enabled: true,
                repositories: Vec::new(),
            }),
            require_probe: Some(ProbeCondition {
                enabled: true,
                command: vec!["true".into()],
                poll_seconds: 60,
                timeout_seconds: 5,
            }),
            timeout_minutes: Some(1),
        };
        let value = serde_json::to_value(&full).unwrap();
        let mut fields: Vec<String> = value
            .as_object()
            .expect("ScheduleConditions serializes as an object")
            .keys()
            .map(|camel| {
                camel.chars().fold(String::new(), |mut acc, ch| {
                    if ch.is_ascii_uppercase() {
                        acc.push('_');
                        acc.push(ch.to_ascii_lowercase());
                    } else {
                        acc.push(ch);
                    }
                    acc
                })
            })
            .collect();
        fields.sort();
        let mut evaluated: Vec<String> =
            EVALUATED_CONDITIONS.iter().map(|s| s.to_string()).collect();
        evaluated.sort();
        assert_eq!(fields, evaluated);
    }

    /// Two concurrent passes (the tick loop and the wake handler) gating the
    /// same task on a met probe: exactly one Fire.
    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn concurrent_gates_on_a_met_probe_fire_exactly_once() {
        let service = Arc::new(SchedulerService::new(None));
        let mut task = ScheduledTask::new(
            "probe-gated".to_string(),
            None,
            ScheduleExpression::Cron("0 20 7 * * *".to_string()),
            scheduled_task_type_default(),
        );
        task.conditions = Some(ScheduleConditions {
            require_probe: Some(ProbeCondition {
                enabled: true,
                command: vec!["sh".into(), "-c".into(), "sleep 1; exit 0".into()],
                poll_seconds: 60,
                timeout_seconds: 10,
            }),
            ..Default::default()
        });
        let at = std::time::Instant::now();
        let spawn_gate = |service: Arc<SchedulerService>, task: ScheduledTask| {
            tokio::spawn(async move { service.gate_conditions(&task, at).await })
        };
        let (a, b) = tokio::join!(
            spawn_gate(service.clone(), task.clone()),
            spawn_gate(service.clone(), task.clone())
        );
        let fires = [a.unwrap(), b.unwrap()]
            .iter()
            .filter(|g| matches!(g, ConditionGate::Fire))
            .count();
        assert_eq!(fires, 1);
    }

    #[test]
    fn a_condition_timeout_is_stamped_with_the_slot_it_was_waiting_for() {
        let slot = "2026-09-29T07:20:00+00:00";
        let mut cron = fixture_task(60);
        cron.schedule = ScheduleExpression::Cron("0 20 7 * * *".to_string());
        cron.next_run = Some(slot.to_string());
        let record = condition_timeout_record(&cron);
        assert!(matches!(record.status, ScheduledTaskStatus::Skipped));
        assert_eq!(
            record
                .scheduled_for
                .as_deref()
                .and_then(|s| chrono::DateTime::parse_from_rfc3339(s).ok()),
            chrono::DateTime::parse_from_rfc3339(slot).ok(),
            "an unstamped timeout reads as a missed slot and is caught up on restart"
        );

        let mut condition = fixture_task(60);
        condition.schedule =
            ScheduleExpression::Condition(crate::scheduler::ConditionScheduleConfig {
                rearm_delay_minutes: 60,
            });
        condition.next_run = Some(slot.to_string());
        assert_eq!(condition_timeout_record(&condition).scheduled_for, None);
    }

    #[test]
    fn a_conditioned_catch_up_the_gate_does_not_admit_is_recorded_missed() {
        let slots = six_hourly_missed_slots();
        let actions = plan_catch_up_actions(&slots, CatchUpPolicy::RunOnce);
        assert!(matches!(
            actions.as_slice(),
            [CatchUpAction::Enqueue { .. }]
        ));
        assert_eq!(gate_catch_up_actions(actions.clone(), true), actions);
        let held = gate_catch_up_actions(actions, false);
        assert!(
            held.iter().all(|a| matches!(a, CatchUpAction::Skip { .. })),
            "{held:?}"
        );
        assert_eq!(held.len(), 1);
    }

    /// `reconcile_task` gates a conditioned catch-up through `gate_conditions`
    /// before acting on it (source-scan: the reconciler needs a database).
    #[test]
    fn the_reconciler_gates_catch_up_for_conditioned_tasks() {
        let src = include_str!("scheduler_service.rs");
        let (_, body) = src
            .split_once("async fn reconcile_task(")
            .expect("reconcile_task exists");
        let (body, _) = body.split_once("\n    }\n").expect("reconcile_task closes");
        let (before_gate, _) = body
            .split_once("task.has_conditions()")
            .expect("reconcile_task checks for conditions");
        let (before_act, _) = body
            .split_once("for action in actions")
            .expect("reconcile_task acts on its actions");
        assert!(
            before_gate.len() < before_act.len(),
            "the gate must run before any catch-up is enqueued"
        );
        assert!(body.contains("self.gate_conditions(task,"));
        assert!(body.contains("gate_catch_up_actions(actions, fire)"));
    }

    /// `CatchUpPolicy::Run` with 3 missed slots and one gate admission: exactly
    /// one run (the latest slot); the other two are recorded missed.
    #[test]
    fn one_admission_runs_one_catch_up_under_the_run_policy() {
        let slots: Vec<DateTime<Utc>> = six_hourly_missed_slots().into_iter().take(3).collect();
        assert_eq!(slots.len(), 3);
        let actions = plan_catch_up_actions(&slots, CatchUpPolicy::Run);
        assert_eq!(
            actions
                .iter()
                .filter(|a| matches!(a, CatchUpAction::Enqueue { .. }))
                .count(),
            3
        );
        let gated = gate_catch_up_actions(actions, true);
        let runs: Vec<_> = gated
            .iter()
            .filter_map(|a| match a {
                CatchUpAction::Enqueue { scheduled_for } => Some(*scheduled_for),
                CatchUpAction::Skip { .. } => None,
            })
            .collect();
        assert_eq!(runs, vec![slots[2]], "only the latest slot runs");
        assert_eq!(gated.len(), 3);
    }

    /// A pass in progress makes the try-variants return at once instead of
    /// waiting (the wake handler skips; `/scheduler/reconcile-now` answers 409).
    #[tokio::test]
    async fn try_variants_do_not_wait_behind_a_pass_in_progress() {
        let service = Arc::new(SchedulerService::new(None));
        let held = service.pass_lock.lock().await;
        let started = std::time::Instant::now();
        assert!(!service.clone().try_tick().await);
        assert_eq!(service.clone().try_reconcile_missed_runs().await, Ok(false));
        assert!(started.elapsed() < std::time::Duration::from_secs(1));
        drop(held);
        // Free: the pass runs (and, with no database, reports that).
        assert!(service.clone().try_tick().await);
        assert!(service.clone().try_reconcile_missed_runs().await.is_err());
    }

    /// `/health` `schedulerConditions` advertises a condition only when the
    /// task store round-trips it — derived from the store's own column list.
    /// Since Phase 4c the store persists `conditions`, so the capability is
    /// the evaluator's full list.
    #[test]
    fn enforced_conditions_are_the_full_list_now_the_store_persists_them() {
        assert!(crate::database::pg::scheduler::task_store_persists_conditions());
        assert_eq!(enforced_conditions(), EVALUATED_CONDITIONS);
        assert_eq!(
            enforced_conditions(),
            &[
                "require_idle",
                "require_repo_inactive",
                "require_probe",
                "timeout_minutes"
            ]
        );
    }

    /// Marking a task running is one atomic check-and-insert: concurrent
    /// starters of the same task get exactly one `true`.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn only_one_starter_marks_a_task_running() {
        let service = Arc::new(SchedulerService::new(None));
        let mut handles = Vec::new();
        for _ in 0..8 {
            let service = service.clone();
            handles.push(tokio::spawn(
                async move { service.try_mark_running("t").await },
            ));
        }
        let mut marked = 0;
        for handle in handles {
            if handle.await.unwrap() {
                marked += 1;
            }
        }
        assert_eq!(marked, 1);
        assert_eq!(service.get_running_tasks().await, vec!["t".to_string()]);
        assert!(!service.try_mark_running("t").await);
        assert!(service.try_mark_running("other").await);
    }

    /// Offer `due` (true = it starts) with `slots`; returns the candidates
    /// offered, in order, and the ones that started.
    async fn walk_start_due_tasks(
        due: &[(&'static str, bool)],
        slots: usize,
    ) -> (Vec<&'static str>, Vec<&'static str>) {
        let offered = std::cell::RefCell::new(Vec::new());
        let started = std::cell::RefCell::new(Vec::new());
        start_due_tasks(due.to_vec(), slots, |(name, starts)| {
            offered.borrow_mut().push(name);
            if starts {
                started.borrow_mut().push(name);
            }
            std::future::ready(starts)
        })
        .await;
        (offered.into_inner(), started.into_inner())
    }

    /// The incident: `return-to-main`, parked on its probe, sat first in the
    /// queue with one slot available, and nothing behind it ran.
    #[tokio::test]
    async fn a_task_waiting_on_conditions_does_not_starve_the_tasks_behind_it() {
        let (_, started) =
            walk_start_due_tasks(&[("return-to-main", false), ("fleet-bundle-sync", true)], 1)
                .await;
        assert_eq!(started, vec!["fleet-bundle-sync"]);
    }

    /// The slot limit still binds: once it is spent nothing further is offered,
    /// so a later task's conditions are not evaluated for a slot it cannot have.
    #[tokio::test]
    async fn starting_stops_once_the_slots_are_spent() {
        let (offered, started) =
            walk_start_due_tasks(&[("parked", false), ("a", true), ("b", true)], 1).await;
        assert_eq!(offered, vec!["parked", "a"]);
        assert_eq!(started, vec!["a"]);

        let (offered, started) =
            walk_start_due_tasks(&[("a", true), ("b", true), ("c", true)], 2).await;
        assert_eq!(offered, vec!["a", "b"]);
        assert_eq!(started, vec!["a", "b"]);
    }

    #[tokio::test]
    async fn every_candidate_is_offered_when_none_starts() {
        let (offered, started) =
            walk_start_due_tasks(&[("a", false), ("b", false), ("c", false)], 1).await;
        assert_eq!(offered, vec!["a", "b", "c"]);
        assert!(started.is_empty());
    }

    fn ordered_task(name: &str, next_run: &str, waiting_since: Option<&str>) -> ScheduledTask {
        use crate::scheduler::{schedule_expression_default, scheduled_task_type_default};
        let mut task = ScheduledTask::new(
            name.to_string(),
            None,
            schedule_expression_default(),
            scheduled_task_type_default(),
        );
        task.next_run = Some(next_run.to_string());
        task.condition_status = waiting_since.map(|since| {
            let mut status = condition_status_default();
            status.waiting_since = since.to_string();
            status
        });
        task
    }

    /// A task parked on its conditions is offered ahead of an overdue cron
    /// task, even one due long before it started waiting, so a waiter whose
    /// condition has just passed takes the first slot.
    #[test]
    fn a_waiting_task_sorts_ahead_of_an_overdue_cron_task() {
        let mut due = vec![
            ordered_task("overdue-cron", "2026-10-28T02:47:00Z", None),
            ordered_task("later-cron", "2026-10-29T02:47:00Z", None),
            ordered_task(
                "parked-late",
                "2026-10-30T00:00:00Z",
                Some("2026-10-30T00:00:00Z"),
            ),
            ordered_task(
                "parked-early",
                "2026-10-30T00:00:00Z",
                Some("2026-10-29T00:00:00Z"),
            ),
        ];
        due.sort_by(due_task_order);
        let names: Vec<&str> = due.iter().map(|t| t.name.as_str()).collect();
        assert_eq!(
            names,
            vec!["parked-early", "parked-late", "overdue-cron", "later-cron"]
        );
    }

    /// `tick_pass` orders its candidates with [`due_task_order`] and nothing
    /// else, so the order the test above pins is the order a tick uses.
    #[test]
    fn the_tick_orders_due_tasks_with_due_task_order() {
        let src = include_str!("scheduler_service.rs");
        let (_, tick) = src.split_once("async fn tick_pass(").expect("tick_pass");
        let (tick, _) = tick
            .split_once("async fn try_start_due_task(")
            .expect("try_start_due_task follows tick_pass");
        assert_eq!(tick.matches(".sort_by(").count(), 1);
        assert!(tick.contains("due_tasks.sort_by(due_task_order);"));
        let sort_at = tick.find("due_tasks.sort_by(due_task_order);").unwrap();
        let walk_at = tick
            .find("start_due_tasks(due_tasks, available_slots,")
            .unwrap();
        assert!(sort_at < walk_at, "the sort must precede the slot walk");
    }

    /// `tick_pass` goes through the slot walk, and only a started task reports
    /// true, so a skip or a condition wait never spends a slot.
    #[test]
    fn the_tick_spends_a_slot_only_on_a_task_it_started() {
        let src = include_str!("scheduler_service.rs");
        let (_, tick) = src.split_once("async fn tick_pass(").expect("tick_pass");
        let (tick, _) = tick
            .split_once("async fn try_start_due_task(")
            .expect("try_start_due_task follows tick_pass");
        assert!(tick.contains("start_due_tasks(due_tasks, available_slots,"));
        let (_, body) = src
            .split_once("async fn try_start_due_task(")
            .expect("try_start_due_task");
        let (body, _) = body
            .split_once("/// Record a skipped execution")
            .expect("fn ends");
        assert_eq!(body.matches("\n        true\n").count(), 1);
        assert!(
            !body.contains("return true"),
            "a skip or a condition wait must not spend a slot"
        );
        let (before_true, _) = body.split_once("\n        true\n").expect("started arm");
        assert!(before_true.trim_end().ends_with(
            "if verdict != Some(SlotRecheck::Start) {\n            return false;\n        }\n        \
             info!(\"Scheduler: Executing task '{}'\", task.name);\n        \
             self.clone().run_marked_task(task, catch_up).await;"
        ));
        assert!(before_true
            .contains(".mark_and_recheck_slot(&task, || pg.get_scheduled_task(&task.id))"));
    }

    /// Every site that releases a run's mark writes `next_run` BEFORE it
    /// releases: the tick's slot re-check (`scheduler_start_recheck`) relies
    /// on a free mark meaning the previous run's `next_run` has landed.
    #[test]
    fn every_release_writes_next_run_before_the_mark() {
        let src = include_str!("scheduler_service.rs");
        let (src, _) = src.split_once("\nmod tests {").expect("tests follow");
        let release = "running.retain(|id| id != ";
        let releases: Vec<usize> = src.match_indices(release).map(|(at, _)| at).collect();
        assert_eq!(
            releases.len(),
            6,
            "five run releases plus release_unstarted_mark"
        );
        let writes = [
            "self.apply_launch_failure_backoff(",
            "self.update_task_next_run_db(",
            "self.write_next_run_after_limit(",
        ];
        let mut checked = 0;
        for at in releases {
            let (head, _) = src.split_at(at);
            // `rsplit_once` / `split_once`, not byte-index slicing: the lib
            // denies `clippy::string_slice`.
            let (_, fn_head) = head.rsplit_once("async fn ").expect("enclosing fn");
            if fn_head.starts_with("release_unstarted_mark(") {
                continue;
            }
            assert!(
                writes.iter().any(|w| fn_head.contains(w)),
                "a release with no next_run write before it: {}",
                fn_head.split_once('(').map_or(fn_head, |(name, _)| name)
            );
            checked += 1;
        }
        assert_eq!(checked, 5);
    }

    /// The drain gate is read again for each task, before its condition
    /// checks: one read at the top of the tick goes stale across the checks
    /// of the tasks ahead of it, and a met probe verdict must not be spent on
    /// a task the drain then holds.
    #[test]
    fn a_task_rereads_the_drain_gate_before_its_conditions() {
        let src = include_str!("scheduler_service.rs");
        let (_, body) = src
            .split_once("async fn try_start_due_task(")
            .expect("try_start_due_task");
        let (body, _) = body
            .split_once("/// Record a skipped execution")
            .expect("fn ends");
        let (before_conditions, _) = body
            .split_once("if task.has_conditions() {")
            .expect("condition checks");
        let (_, recheck) = before_conditions
            .split_once("if task_spawns_ai_session(&task.task) {")
            .expect("the drain gate is re-read before the condition checks");
        let (hold, _) = recheck
            .split_once("// For Condition schedule tasks")
            .expect("the re-read precedes the rearm check");
        assert!(hold.contains(
            "if let crate::coord_drain_state::DrainGate::Defer { reason, .. } =\n                crate::coord_drain_state::drain_gate_for_work("
        ));
        assert_eq!(
            hold.matches("return false;").count(),
            1,
            "a held task must return"
        );
    }

    /// A limited slot's relaunch re-reads the drain gate and the task row
    /// (`relaunch_hold`) before it starts a new session, and a hold ends the
    /// slot instead of relaunching it.
    #[test]
    fn a_relaunch_rereads_the_drain_gate_and_the_task_before_it_spawns() {
        let src = include_str!("scheduler_service.rs");
        let (_, body) = src
            .split_once("async fn settle_attempts(")
            .expect("settle_attempts");
        let (_, relaunch) = body
            .split_once("if let RelaunchDecision::Relaunch { account } = &decision {")
            .expect("the relaunch branch");
        let (before_spawn, _) = relaunch
            .split_once(".relaunch_on(spec, ctx.bound_port, account.clone())")
            .expect("the relaunch spawn, pinned to the decided account");
        // Termination by construction: the decided account is tried BEFORE
        // the spawn, not only once its child reports a dir.
        assert!(
            before_spawn.contains("tried.push(account.clone());"),
            "the decided account joins `tried` before the spawn"
        );
        let (_, held) = before_spawn
            .split_once("if let Some(hold) = self.relaunch_hold(&task_id).await {")
            .expect("relaunch_hold is consulted before the spawn");
        let (held, _) = held
            .split_once("let mut next =")
            .expect("the hold precedes the new execution");
        assert!(
            held.contains("return settlement;"),
            "a hold must end the slot"
        );

        let (_, hold_fn) = src
            .split_once("async fn relaunch_hold(")
            .expect("relaunch_hold");
        let (hold_fn, _) = hold_fn.split_once("\n    }\n").expect("fn ends");
        assert!(hold_fn.contains("self.limit_recovery.drain_hold(task_id)"));
        assert!(hold_fn.contains("!t.enabled"));
    }

    /// A task runs only through the atomic mark: `execute_task_with_context`
    /// marks then runs, and `run_marked_task` is otherwise reached only from
    /// the tick's started arm, after `mark_and_recheck_slot` kept the mark.
    #[test]
    fn execute_task_starts_only_through_the_atomic_mark() {
        let src = include_str!("scheduler_service.rs");
        let (_, body) = src
            .split_once("async fn execute_task_with_context(")
            .expect("execute_task_with_context");
        let (wrapper, _) = body
            .split_once("async fn run_marked_task(")
            .expect("run_marked_task follows the wrapper");
        let mark = wrapper
            .find("if !self.try_mark_running(&task.id).await {")
            .expect("the wrapper marks");
        let run = wrapper
            .find("self.run_marked_task(task, catch_up).await")
            .expect("the wrapper runs");
        assert!(mark < run);
        assert!(!wrapper.contains("running.push("));

        let (code, _) = src.split_once("\nmod tests {").expect("tests follow");
        assert_eq!(
            code.matches("run_marked_task(").count(),
            3,
            "def + two calls"
        );
        let (_, arm) = code
            .split_once("async fn try_start_due_task(")
            .expect("try_start_due_task");
        let (arm, _) = arm
            .split_once("/// Record a skipped execution")
            .expect("fn ends");
        assert_eq!(
            arm.matches("self.clone().run_marked_task(task, catch_up).await;")
                .count(),
            1
        );
        let check = arm
            .find(".mark_and_recheck_slot(")
            .expect("the slot re-check");
        let start = arm.find("run_marked_task(").unwrap();
        assert!(check < start);
    }

    /// A condition timeout records its Skipped row and last_run ONLY after the
    /// snapshot-conditional clear lands; a lost race records nothing.
    #[test]
    fn a_condition_timeout_records_only_after_the_conditional_clear_lands() {
        let src = include_str!("scheduler_service.rs");
        let (_, body) = src
            .split_once("async fn record_condition_timeout(")
            .expect("record_condition_timeout");
        let (body, _) = body.split_once("\n    }\n").expect("fn ends");
        let (before_insert, _) = body
            .split_once("pg.insert_execution_record(")
            .expect("records a history row");
        assert!(before_insert
            .contains(".update_task_condition_status(&task.id, None, &task.modified_at)"));
        let (_, lost_race) = before_insert
            .split_once("Ok(false) => {")
            .expect("lost-race arm");
        let (lost_race, _) = lost_race.split_once("Err(e) =>").expect("arm ends");
        assert!(
            lost_race.contains("return;"),
            "a lost race must record nothing"
        );
    }

    // ========================================================================
    // Plan `2026-11-13-devops-scheduled-remote-agent-relaunches-into-an-exhausted-account`:
    // a RemoteAgent attempt that dies on an account limit cools the account
    // it ran under and relaunches the slot, through the real settle path
    // (`settle_launched_child` → `settle_attempts`) with a fake
    // `LimitRecovery` in place of the probe, picker and spawn. Outcomes are
    // built by the real `classify_exit` from a real banner tail.
    // ========================================================================

    mod limit_relaunch {
        use super::*;
        use crate::ai_provider::limit_hit::{CoolOutcome, Cooling, LimitHit, ResetSource};
        use crate::commands::ai_settings::AccountUsageInfo;
        use crate::scheduler_limit_relaunch::{
            AccountAvailability, LimitRecovery, RelaunchCtx, Roster,
        };
        use crate::scheduler_remote_agent::{
            classify_exit, RemoteAgentLaunch, RemoteAgentOutcome, RemoteAgentSpec,
        };
        use chrono::TimeZone;
        use std::collections::VecDeque;
        use std::sync::Mutex;
        use std::time::Duration;

        const PAKTIS: &str = "/h/.claude-paktis";
        const BEN: &str = "/h/.claude-ben";

        fn weekly_reset() -> DateTime<Utc> {
            Utc.with_ymd_and_hms(2099, 11, 18, 21, 0, 0).unwrap()
        }

        /// The outcome the real `classify_exit` makes of a child that exited 1
        /// on a weekly-limit banner, run under `dir`.
        fn limited(dir: &str) -> RemoteAgentOutcome {
            let out = classify_exit(
                Ok(Some(1)),
                false,
                Duration::from_secs(600),
                Some("You've hit your weekly limit \u{b7} resets Nov 18, 10pm (Europe/Berlin)\n"),
                Some(dir),
            );
            assert!(
                out.rate_limited.is_some(),
                "fixture must classify as limited"
            );
            out
        }

        fn plain_failure() -> RemoteAgentOutcome {
            classify_exit(
                Ok(Some(1)),
                false,
                Duration::from_secs(600),
                Some("error: something unrelated broke\n"),
                Some(PAKTIS),
            )
        }

        fn success() -> RemoteAgentOutcome {
            classify_exit(Ok(Some(0)), false, Duration::from_secs(600), None, None)
        }

        fn launch_of(outcome: RemoteAgentOutcome) -> RemoteAgentLaunch {
            RemoteAgentLaunch {
                session_id: uuid::Uuid::new_v4().to_string(),
                workdir: "/tmp".into(),
                log_path: None,
                completion: Box::pin(async move { outcome }),
            }
        }

        fn spec() -> RemoteAgentSpec {
            RemoteAgentSpec {
                task_name: "dev-ops-steward".into(),
                execution_id: String::new(),
                prompt: "/dev-ops-steward --scheduled".into(),
                working_directory: None,
                model: None,
                allowed_tools: vec![],
                mcp_connections: vec![],
                max_turns: 50,
                timeout: Duration::from_secs(600),
            }
        }

        /// A roster of accounts that start usable unless named exhausted
        /// (with a probe reset); `cool` marks the dir cooled until
        /// `weekly_reset()`; `relaunch` replays queued outcomes.
        struct Fake {
            dirs: Vec<&'static str>,
            probe_exhausted: Vec<(&'static str, DateTime<Utc>)>,
            /// `false`: the probe confirms nothing, so `cool` cools nothing.
            confirms: bool,
            cool_calls: Mutex<Vec<String>>,
            cooled: Mutex<Vec<String>>,
            relaunched: Mutex<Vec<RemoteAgentSpec>>,
            /// The account each relaunch was pinned to (`relaunch_on`).
            pinned: Mutex<Vec<String>>,
            /// Accounts whose usage probe FAILED (UNKNOWN, not exhausted).
            probe_failed: Vec<&'static str>,
            queued: Mutex<VecDeque<RemoteAgentOutcome>>,
            /// `true`: a relaunch fails to START (a launch `Err`).
            fail_relaunch: bool,
            /// `Some`: the drain gate holds every relaunch.
            drain: Option<&'static str>,
        }

        impl Fake {
            fn new(dirs: Vec<&'static str>) -> Self {
                Self {
                    dirs,
                    probe_exhausted: vec![],
                    confirms: true,
                    cool_calls: Mutex::new(vec![]),
                    cooled: Mutex::new(vec![]),
                    relaunched: Mutex::new(vec![]),
                    pinned: Mutex::new(vec![]),
                    probe_failed: vec![],
                    queued: Mutex::new(VecDeque::new()),
                    fail_relaunch: false,
                    drain: None,
                }
            }
        }

        impl LimitRecovery for Fake {
            fn cool<'a>(
                &'a self,
                dir: &'a str,
                _hit: &'a LimitHit,
            ) -> futures::future::BoxFuture<'a, CoolOutcome> {
                self.cool_calls.lock().unwrap().push(dir.to_string());
                let until = weekly_reset();
                let cooling = self.confirms.then(|| {
                    self.cooled.lock().unwrap().push(dir.to_string());
                    Cooling {
                        duration: (until - Utc::now()).to_std().unwrap(),
                        until,
                        source: ResetSource::SevenDayProbe,
                    }
                });
                Box::pin(async move {
                    CoolOutcome {
                        cooling,
                        probe: Vec::<AccountUsageInfo>::new(),
                    }
                })
            }

            fn drain_hold(&self, _task_id: &str) -> Option<String> {
                self.drain.map(str::to_string)
            }

            fn roster(&self, _probe: &[AccountUsageInfo], _tried: &[String]) -> Roster {
                let cooled = self.cooled.lock().unwrap().clone();
                Roster {
                    accounts: self
                        .dirs
                        .iter()
                        .map(|d| {
                            let probe_reset = self
                                .probe_exhausted
                                .iter()
                                .find(|(x, _)| x == d)
                                .map(|(_, t)| *t);
                            AccountAvailability {
                                dir: d.to_string(),
                                valid_credentials: true,
                                cooled_for: cooled
                                    .iter()
                                    .any(|c| c == d)
                                    .then(|| (weekly_reset() - Utc::now()).to_std().unwrap()),
                                known_exhausted: probe_reset.is_some(),
                                probe_failed: self.probe_failed.contains(d),
                                known_reset: probe_reset,
                            }
                        })
                        .collect(),
                    picker_block: None,
                }
            }

            fn relaunch_on(
                &self,
                spec: RemoteAgentSpec,
                _bound_port: Option<u16>,
                account: String,
            ) -> futures::future::BoxFuture<'static, Result<RemoteAgentLaunch, String>>
            {
                self.relaunched.lock().unwrap().push(spec);
                self.pinned.lock().unwrap().push(account);
                if self.fail_relaunch {
                    return Box::pin(async { Err("no account could be resolved".to_string()) });
                }
                let next = self
                    .queued
                    .lock()
                    .unwrap()
                    .pop_front()
                    .expect("a relaunch nobody queued an outcome for");
                Box::pin(async move { Ok(launch_of(next)) })
            }
        }

        async fn settle(
            fake: Arc<Fake>,
            first: RemoteAgentOutcome,
            auto_fix_on_failure: bool,
        ) -> Settlement {
            let mut service = SchedulerService::new(None);
            service.limit_recovery = fake;
            let service = Arc::new(service);
            assert!(service.try_mark_running("task-1").await);
            let record = <TaskExecutionRecord as TaskExecutionRecordExt>::new();
            let handle = service
                .clone()
                .settle_launched_child(
                    "RemoteAgent",
                    "task-1".into(),
                    "dev-ops-steward".into(),
                    auto_fix_on_failure,
                    record,
                    Ok(launch_of(first)),
                    Some(RelaunchCtx {
                        spec: spec(),
                        bound_port: None,
                        catch_up: None,
                    }),
                )
                .await
                .expect("a launched child is settled by a detached task");
            let settlement = handle.await.expect("settle task panicked");
            assert!(
                !service.is_task_running("task-1").await,
                "the slot is released once settled"
            );
            settlement
        }

        /// THE ARMING TEST: red against `main`, where a limited child is just
        /// "exited with code 1", nothing is cooled and nothing relaunched.
        #[tokio::test]
        async fn a_limited_attempt_cools_its_own_dir_and_relaunches_the_slot_elsewhere() {
            let fake = Arc::new(Fake::new(vec![PAKTIS, BEN]));
            fake.queued.lock().unwrap().push_back(success());
            let s = settle(fake.clone(), limited(PAKTIS), false).await;

            // (d) the dir cooled is the one the CHILD ran under — carried on
            // its outcome from its own spawn preconditions, not the global.
            assert_eq!(*fake.cooled.lock().unwrap(), vec![PAKTIS.to_string()]);
            assert_eq!(s.cooled, vec![PAKTIS.to_string()]);

            // One relaunch, as a NEW execution with its own row.
            let relaunched = fake.relaunched.lock().unwrap().clone();
            assert_eq!(relaunched.len(), 1);
            assert_eq!(s.rows.len(), 2);
            assert_ne!(s.rows[0].execution_id, s.rows[1].execution_id);
            assert_eq!(relaunched[0].execution_id, s.rows[1].execution_id);

            assert!(!s.rows[0].success);
            assert_eq!(
                s.rows[0].error_message.as_deref(),
                Some("scheduled session hit the usage limit of /h/.claude-paktis (resets 2099-11-18T21:00:00Z)")
            );
            assert!(s.rows[1].success);
            assert_eq!(s.decision, None, "a relaunched slot moves no next_run");
            // The spawn receives the account `decide` chose as its override.
            assert_eq!(*fake.pinned.lock().unwrap(), vec![BEN.to_string()]);
        }

        /// THE PHASE 2 ARMING TEST, through the production settle entry:
        /// with one probe-FAILED account among uncooled probe-EXHAUSTED ones,
        /// the relaunch is pinned to the failed one (UNKNOWN, so still a
        /// target) — never re-picked by a picker whose snapshot reads a failed
        /// probe as exhausted, and never a "bound reached" stop.
        #[tokio::test]
        async fn a_relaunch_is_pinned_to_the_probe_failed_account_not_an_exhausted_one() {
            const HOTMAIL: &str = "/h/.claude-hotmail";
            const NIKLAS: &str = "/h/.claude-niklas";
            let reset = Utc.with_ymd_and_hms(2099, 11, 14, 20, 0, 0).unwrap();
            let mut fake = Fake::new(vec![PAKTIS, BEN, HOTMAIL, NIKLAS]);
            fake.probe_exhausted = vec![(BEN, reset), (HOTMAIL, reset)];
            fake.probe_failed = vec![NIKLAS];
            let fake = Arc::new(fake);
            fake.queued.lock().unwrap().push_back(success());
            let s = settle(fake.clone(), limited(PAKTIS), false).await;

            assert_eq!(*fake.pinned.lock().unwrap(), vec![NIKLAS.to_string()]);
            assert_eq!(fake.relaunched.lock().unwrap().len(), 1);
            assert_eq!(s.rows.len(), 2);
            let first = s.rows[0].error_message.as_deref().unwrap();
            assert!(!first.contains("bound reached"), "{first}");
            assert!(!first.contains("exhausted (tried"), "{first}");
            assert!(s.rows[1].success);
            assert_eq!(s.decision, None);
        }

        /// Termination by construction: a relaunched child that reports a
        /// DIFFERENT dir than the account it was pinned to still uses that
        /// account up (it joined `tried` before the spawn), so the slot walks
        /// every account once, ends, and claims "all N exhausted" only once
        /// no account is left untried.
        #[tokio::test]
        async fn a_child_reporting_another_dir_than_its_pin_terminates_with_no_account_untried() {
            const NIKLAS: &str = "/h/.claude-niklas";
            let fake = Arc::new(Fake::new(vec![PAKTIS, BEN, NIKLAS]));
            // Both relaunched children report PAKTIS, not the dir they were
            // pinned to.
            fake.queued.lock().unwrap().push_back(limited(PAKTIS));
            fake.queued.lock().unwrap().push_back(limited(PAKTIS));
            let s = settle(fake.clone(), limited(PAKTIS), false).await;

            assert_eq!(
                *fake.pinned.lock().unwrap(),
                vec![BEN.to_string(), NIKLAS.to_string()],
                "each relaunch lands on a distinct, untried account"
            );
            assert_eq!(s.rows.len(), 3, "bounded: one attempt per account");
            let last = s.rows[2].error_message.as_deref().unwrap();
            assert!(
                last.contains(
                    "; all 3 accounts exhausted (tried: .claude-paktis, .claude-ben, .claude-niklas)"
                ),
                "{last}"
            );
            assert!(!last.contains("bound reached"), "{last}");
            match s.decision.expect("the slot ended on a decision") {
                crate::scheduler_limit_relaunch::RelaunchDecision::Exhausted { tried, .. } => {
                    for d in [PAKTIS, BEN, NIKLAS] {
                        assert!(tried.iter().any(|t| t == d), "{d} untried: {tried:?}");
                    }
                }
                other => panic!("expected Exhausted, got {other:?}"),
            }
        }

        /// A drain that landed while attempt 1 ran holds the relaunch: no new
        /// session, the slot ends on its cron cadence, and the row says why.
        #[tokio::test]
        async fn a_drain_landing_mid_slot_holds_the_relaunch() {
            let mut fake = Fake::new(vec![PAKTIS, BEN]);
            fake.drain = Some("device drained");
            let fake = Arc::new(fake);
            let s = settle(fake.clone(), limited(PAKTIS), true).await;
            assert_eq!(*fake.cooled.lock().unwrap(), vec![PAKTIS.to_string()]);
            assert!(fake.relaunched.lock().unwrap().is_empty());
            assert_eq!(s.rows.len(), 1);
            assert!(!s.rows[0].success);
            assert!(s.rows[0].auto_fix_session_id.is_none());
            let err = s.rows[0].error_message.as_deref().unwrap();
            assert!(err.contains("relaunch held: device drained"), "{err}");
            assert_eq!(s.decision, None);
        }

        /// A relaunch that cannot START is a LaunchFailed row: the slot is
        /// released (asserted by `settle`), and no auto-fix is launched even
        /// with `auto_fix_on_failure` set.
        #[tokio::test]
        async fn a_relaunch_that_cannot_start_releases_the_slot_without_auto_fix() {
            let mut fake = Fake::new(vec![PAKTIS, BEN]);
            fake.fail_relaunch = true;
            let fake = Arc::new(fake);
            let s = settle(fake.clone(), limited(PAKTIS), true).await;
            assert_eq!(fake.relaunched.lock().unwrap().len(), 1);
            assert_eq!(s.rows.len(), 2);
            assert!(!s.rows[0].success);
            assert!(!s.rows[1].success);
            assert_eq!(
                s.rows[1].error_message.as_deref(),
                Some("no account could be resolved")
            );
            assert_eq!(s.decision, None);
        }

        /// (c) Relaunch excludes the cooled dir; when the relaunch ALSO hits
        /// a limit, no account remains and the slot waits for the soonest reset.
        #[tokio::test]
        async fn every_account_limited_stops_with_all_n_exhausted_and_the_soonest_reset() {
            let fake = Arc::new(Fake::new(vec![PAKTIS, BEN]));
            fake.queued.lock().unwrap().push_back(limited(BEN));
            let s = settle(fake.clone(), limited(PAKTIS), false).await;

            assert_eq!(
                *fake.cooled.lock().unwrap(),
                vec![PAKTIS.to_string(), BEN.to_string()]
            );
            assert_eq!(
                fake.relaunched.lock().unwrap().len(),
                1,
                "bounded: no third attempt"
            );
            assert_eq!(s.rows.len(), 2);
            // No store in this harness (`SchedulerService::new(None)`), so
            // nothing of ours lands in `next_run` and the row claims no time:
            // UNKNOWN, while the decision still carries the known reset.
            let last = s.rows[1].error_message.as_deref().unwrap();
            assert!(
                last.ends_with(
                    "; all 2 accounts exhausted (tried: .claude-paktis, .claude-ben); next attempt UNKNOWN"
                ),
                "{last}"
            );
            assert!(!last.contains("next attempt at"), "{last}");
            let decision = s.decision.expect("the slot ended on a decision");
            assert_eq!(
                decision.next_run_override(Some(Utc::now())),
                Some(weekly_reset()),
                "next_run moves to the soonest KNOWN reset, even past the cron slot"
            );
        }

        /// Phase 0 (nawa): a pool the probe already shows exhausted is not
        /// relaunched into at all — the record goes straight to "all N
        /// accounts exhausted", next_run at the soonest PROBE reset.
        #[tokio::test]
        async fn a_probe_exhausted_pool_is_not_relaunched_and_waits_for_its_soonest_reset() {
            let ben_reset = Utc.with_ymd_and_hms(2099, 11, 14, 20, 0, 0).unwrap();
            let mut fake = Fake::new(vec![PAKTIS, BEN]);
            fake.probe_exhausted = vec![(BEN, ben_reset)];
            let fake = Arc::new(fake);
            let s = settle(fake.clone(), limited(PAKTIS), false).await;

            assert!(fake.relaunched.lock().unwrap().is_empty());
            assert_eq!(s.rows.len(), 1);
            // No store here: the row says UNKNOWN; the time is the decision's.
            let row = s.rows[0].error_message.as_deref().unwrap();
            assert!(
                row.ends_with(
                    "; all 2 accounts exhausted (tried: .claude-paktis); next attempt UNKNOWN"
                ),
                "{row}"
            );
            assert!(!row.contains("next attempt at"), "{row}");
            assert_eq!(
                s.decision.unwrap().next_run_override(Some(Utc::now())),
                Some(ben_reset)
            );
        }

        /// (b) A plain non-zero exit is settled as before: unchanged message,
        /// nothing cooled, nothing relaunched.
        #[tokio::test]
        async fn a_plain_failure_is_unchanged_and_neither_cools_nor_relaunches() {
            let fake = Arc::new(Fake::new(vec![PAKTIS, BEN]));
            let s = settle(fake.clone(), plain_failure(), false).await;
            assert!(fake.cooled.lock().unwrap().is_empty());
            assert!(fake.relaunched.lock().unwrap().is_empty());
            assert_eq!(s.rows.len(), 1);
            assert_eq!(
                s.rows[0].error_message.as_deref(),
                Some("scheduled session exited with code 1")
            );
        }

        /// A1: a catch-all phrase ("limit reached") in an unrelated failure's
        /// stderr that the probe does not confirm and that states no reset is
        /// a plain failure: nothing cooled, nothing relaunched.
        #[tokio::test]
        async fn an_unconfirmed_catch_all_phrase_neither_cools_nor_relaunches() {
            let out = classify_exit(
                Ok(Some(1)),
                false,
                Duration::from_secs(600),
                Some("error: retry limit reached while fetching origin\n"),
                Some(PAKTIS),
            );
            assert_eq!(
                out.rate_limited.as_ref().unwrap().hit.pattern,
                "limit reached"
            );
            let mut fake = Fake::new(vec![PAKTIS, BEN]);
            fake.confirms = false;
            let fake = Arc::new(fake);
            fake.queued.lock().unwrap().push_back(success());
            let s = settle(fake.clone(), out, false).await;

            assert_eq!(*fake.cool_calls.lock().unwrap(), vec![PAKTIS.to_string()]);
            assert!(fake.cooled.lock().unwrap().is_empty(), "nothing cooled");
            assert!(s.cooled.is_empty());
            assert!(
                fake.relaunched.lock().unwrap().is_empty(),
                "nothing relaunched"
            );
            assert_eq!(s.rows.len(), 1);
            assert_eq!(
                s.rows[0].error_message.as_deref(),
                Some(
                    "scheduled session exited with code 1 (the usage-limit phrase 'limit reached' \
                     appeared in its log, but neither the usage probe nor a banner reset confirmed it)"
                )
            );
            assert_eq!(s.decision, None);
        }

        /// (e) A limited outcome never launches auto-fix, even with
        /// `auto_fix_on_failure` set; a plain failure still does (control).
        /// The auto-fix door is the real `/prompts/run`, mocked.
        #[tokio::test]
        async fn a_limited_outcome_never_launches_auto_fix() {
            let _env_lock = env_lock();
            let _env = restore_port();

            let envelope = serde_json::to_value(crate::mcp::types::ApiResponse::success(
                serde_json::json!({ "session_id": "sid-fix" }),
            ))
            .unwrap();
            let (port, captured) = spawn_prompts_run_mock(ok_response(envelope.clone())).await;
            std::env::set_var("QONTINUI_PORT", port.to_string());

            // Pool exhausted after the first limit: the slot ends here.
            let mut fake = Fake::new(vec![PAKTIS]);
            fake.probe_exhausted = vec![];
            let s = settle(Arc::new(fake), limited(PAKTIS), true).await;
            assert!(
                captured.lock().await.is_none(),
                "auto-fix was launched for a limit hit"
            );
            assert!(s.rows[0].auto_fix_session_id.is_none());

            // Control: the same task failing for a non-limit reason does.
            let (port, captured) = spawn_prompts_run_mock(ok_response(envelope)).await;
            std::env::set_var("QONTINUI_PORT", port.to_string());
            let s = settle(Arc::new(Fake::new(vec![PAKTIS])), plain_failure(), true).await;
            assert!(
                captured.lock().await.is_some(),
                "control: a plain failure fires auto-fix"
            );
            assert_eq!(s.rows[0].auto_fix_session_id.as_deref(), Some("sid-fix"));
        }

        /// A2/A3/A8: the value the limited slot's writer hands verbatim to
        /// `update_task_next_run`. A known reset overrides the cron slot; a
        /// guess never does; a partly-known pool keeps only an earlier reset.
        #[test]
        fn the_next_run_written_after_a_limit_is_a_known_reset_or_the_cron_slot() {
            use crate::scheduler_limit_relaunch::{NextAttempt, RelaunchDecision};
            let mut task = fixture_task(0);
            task.schedule = ScheduleExpression::Interval(3600);
            let now = Utc::now();
            let zone = ScheduleZone::Utc;
            let cron = compute_task_next_run(&task, now, zone)
                .unwrap()
                .expect("an interval task has a next run");
            let exhausted = |soonest_known, unknown_for: Vec<String>| RelaunchDecision::Exhausted {
                exhausted: vec!["/a".into()],
                tried: vec!["/a".into()],
                probe_failed: vec![],
                available_untried: vec![],
                next_attempt: NextAttempt {
                    soonest_known,
                    unknown_for,
                },
            };
            let cron_s = Some(cron.to_rfc3339());

            // Every return known: the known reset, even days past the cron slot.
            let later = cron + chrono::Duration::days(4);
            assert_eq!(
                next_run_after_limit(&task, Some(&exhausted(Some(later), vec![])), now, zone),
                Some(later.to_rfc3339())
            );
            // Nothing known (a floor or unrelated cooldown): the cron slot.
            assert_eq!(
                next_run_after_limit(&task, Some(&exhausted(None, vec!["/a".into()])), now, zone),
                cron_s
            );
            // Partly known: only an EARLIER-than-cron known reset is kept.
            let earlier = cron - chrono::Duration::minutes(10);
            assert_eq!(
                next_run_after_limit(
                    &task,
                    Some(&exhausted(Some(earlier), vec!["/b".into()])),
                    now,
                    zone
                ),
                Some(earlier.to_rfc3339())
            );
            assert_eq!(
                next_run_after_limit(
                    &task,
                    Some(&exhausted(Some(later), vec!["/b".into()])),
                    now,
                    zone
                ),
                cron_s
            );
            // No decision (an ambient-account hit): the cron slot.
            assert_eq!(next_run_after_limit(&task, None, now, zone), cron_s);

            // A schedule with no future slot (a spent `Once`) is not re-armed
            // at the reset: no next run stays no next run.
            let mut spent = fixture_task(0);
            spent.schedule =
                ScheduleExpression::Once((now - chrono::Duration::hours(1)).to_rfc3339());
            assert_eq!(compute_task_next_run(&spent, now, zone).unwrap(), None);
            assert_eq!(
                next_run_after_limit(&spent, Some(&exhausted(Some(later), vec![])), now, zone),
                None
            );
        }

        /// A8: the limited slot's DB path is `write_next_run_after_limit`,
        /// which writes exactly `next_run_after_limit`'s value. Pinned at the
        /// source so a refactor cannot route the settle path past it.
        #[test]
        fn the_limited_settle_path_writes_next_run_through_next_run_after_limit() {
            let src = include_str!("scheduler_service.rs");
            let (_, writer) = src
                .split_once("async fn write_next_run_after_limit(")
                .expect("writer");
            let writer = writer.split_once("\n    }\n").expect("writer body").0;
            assert!(writer.contains("let next = next_run_after_limit(&task, decision, now, zone);"));
            assert!(writer.contains("let applied = limit_override(&task, decision, now, zone);"));
            assert!(writer
                .contains(".update_task_next_run(task_id, next.as_deref(), &task.modified_at)"));
            assert!(writer.contains("override_if_stored(&written, applied)"));
            let (_, fin) = src
                .split_once("async fn finalize_limited_execution(")
                .expect("finalize");
            let fin = fin.split_once("\n    }\n").expect("finalize body").0;
            // The write precedes the render, and the render precedes the row:
            // the suffix is rendered against the override just stored and
            // nothing else, so no path claims a time never stored.
            let (before_write, after_write) = fin
                .split_once(
                    "let applied = self.write_next_run_after_limit(task_id, decision).await;",
                )
                .expect("finalize writes next_run");
            assert!(
                !before_write.contains(".message("),
                "nothing is rendered before the write"
            );
            assert!(
                !before_write.contains("record.complete("),
                "the row is not closed before the write"
            );
            let (render, after_render) = after_write
                .split_once("d.message(dir, applied)")
                .expect("the suffix is rendered after the write");
            assert!(render.contains("let applied = applied.flatten();"));
            assert!(after_render.contains("record.complete(false, Some(error));"));

            // And the settle loop renders no suffix of its own.
            let (_, settle) = src
                .split_once("async fn settle_attempts(")
                .expect("settle_attempts");
            let settle = settle.split_once("\n    }\n").expect("settle body").0;
            assert!(!settle.contains(".message("), "settle renders no suffix");
        }

        /// Only a next_run write that LANDED is reported as stored. A lost
        /// race (`Ok(false)`) or a failed write (`Err`) stores nothing of
        /// ours, so the row must not claim "next attempt at T" for it.
        #[test]
        fn override_if_stored_reports_only_a_landed_write() {
            let t = Utc.with_ymd_and_hms(2099, 11, 14, 20, 0, 0).unwrap();
            // Ok(true): what the write carried — a time, or the cron slot.
            assert_eq!(
                override_if_stored::<String>(&Ok(true), Some(t)),
                Some(Some(t))
            );
            assert_eq!(override_if_stored::<String>(&Ok(true), None), Some(None));
            // Ok(false): a concurrent edit kept its own value.
            assert_eq!(override_if_stored::<String>(&Ok(false), Some(t)), None);
            // Err: the write failed.
            assert_eq!(
                override_if_stored(&Err("db down".to_string()), Some(t)),
                None
            );
        }

        /// What the row then says: an all-known pool whose write was lost
        /// renders "; next attempt UNKNOWN"; a partly-known pool with no store
        /// renders the UNKNOWN form naming the soonest known reset.
        #[test]
        fn a_lost_next_run_write_renders_unknown_not_a_time() {
            use crate::scheduler_limit_relaunch::{NextAttempt, RelaunchDecision};
            let t = Utc.with_ymd_and_hms(2099, 11, 14, 20, 0, 0).unwrap();
            let exhausted = |unknown_for: Vec<String>| RelaunchDecision::Exhausted {
                exhausted: vec!["/a".into()],
                tried: vec!["/a".into()],
                probe_failed: vec![],
                available_untried: vec![],
                next_attempt: NextAttempt {
                    soonest_known: Some(t),
                    unknown_for,
                },
            };

            let all_known = exhausted(vec![]);
            let lost = all_known
                .message(
                    "/a",
                    override_if_stored::<String>(&Ok(false), Some(t)).flatten(),
                )
                .unwrap();
            assert!(lost.ends_with("; next attempt UNKNOWN"), "{lost}");
            let failed = all_known
                .message(
                    "/a",
                    override_if_stored(&Err("db down".to_string()), Some(t)).flatten(),
                )
                .unwrap();
            assert!(failed.ends_with("; next attempt UNKNOWN"), "{failed}");
            let landed = all_known
                .message(
                    "/a",
                    override_if_stored::<String>(&Ok(true), Some(t)).flatten(),
                )
                .unwrap();
            assert!(
                landed.ends_with("; next attempt at 2099-11-14T20:00:00Z"),
                "{landed}"
            );

            // Partly known, no store (`write_next_run_after_limit` -> None).
            let none_stored: Option<Option<DateTime<Utc>>> = None;
            let partly = exhausted(vec!["/b".into()])
                .message("/a", none_stored.flatten())
                .unwrap();
            assert!(
                partly.ends_with(
                    "; next attempt UNKNOWN (no known reset for: b; soonest known reset \
                     2099-11-14T20:00:00Z)"
                ),
                "{partly}"
            );
        }

        /// The landed-write path, through `finalize_limited_execution`'s own
        /// composition: the row names the time only when the writer reports
        /// it stored one (`Some(Some(T))`); the cron slot standing
        /// (`Some(None)`) or no landed write (`None`) renders UNKNOWN. Fails
        /// if the value the write returned were dropped before the render.
        #[tokio::test]
        async fn finalize_renders_the_next_run_the_write_landed() {
            use crate::scheduler_limit_relaunch::{NextAttempt, RelaunchDecision};
            let t = Utc.with_ymd_and_hms(2099, 11, 14, 20, 0, 0).unwrap();
            let decision = RelaunchDecision::Exhausted {
                exhausted: vec!["/a".into()],
                tried: vec!["/a".into()],
                probe_failed: vec![],
                available_untried: vec![],
                next_attempt: NextAttempt {
                    soonest_known: Some(t),
                    unknown_for: vec![],
                },
            };
            for (stub, expected) in [
                (Some(Some(t)), "; next attempt at 2099-11-14T20:00:00Z"),
                (Some(None), "; next attempt UNKNOWN"),
                (None, "; next attempt UNKNOWN"),
            ] {
                let mut service = SchedulerService::new(None);
                service.next_run_write_stub = Some(stub);
                assert!(service.try_mark_running("task-1").await);
                let record = <TaskExecutionRecord as TaskExecutionRecordExt>::new();
                let execution_id = record.execution_id.clone();
                let row = service
                    .finalize_limited_execution(
                        "task-1",
                        &execution_id,
                        record,
                        "limit hit".to_string(),
                        Some((&decision, "/a")),
                    )
                    .await;
                let error = row.error_message.as_deref().unwrap();
                assert!(
                    error.ends_with(&format!("1 account exhausted (tried: a){expected}")),
                    "stub {stub:?}: {error}"
                );
                assert!(!service.is_task_running("task-1").await);
            }
        }
    }
}

/// The tick's real start path against a real row: the stale-snapshot defect
/// (plan `2026-11-27-devops-runner-scheduler-relaunches-a-cron-task-from-a-stale-tick-snapshot`)
/// entered through `try_start_due_task`, the call `tick_pass` makes.
#[cfg(test)]
mod stale_snapshot_tests {
    use super::*;
    use crate::scheduler::ScheduledTaskExt;

    /// The tick read the row while the slot was 05:27; before the walk reached
    /// it, that slot's run finalized and moved `next_run` to 06:27. Starting
    /// from the stale copy would run the 05:27 slot a second time.
    #[tokio::test(flavor = "multi_thread")]
    async fn the_tick_does_not_start_a_task_from_a_stale_snapshot() {
        let pg = PgDb::new_for_test().await;
        let mut stored = <ScheduledTask as ScheduledTaskExt>::new(
            "stale-snapshot-probe".to_string(),
            None,
            crate::scheduler::schedule_expression_default(),
            ScheduledTaskType::Script {
                command: "true".to_string(),
                working_directory: None,
                timeout_seconds: Some(30),
            },
        );
        stored.enabled = true;
        stored.next_run = Some("2026-11-27T06:27:00+00:00".to_string());
        pg.insert_scheduled_task(&stored)
            .await
            .expect("insert the task row");

        let mut snapshot = pg
            .get_scheduled_task(&stored.id)
            .await
            .expect("read the row back")
            .expect("the row exists");
        snapshot.next_run = Some("2026-11-27T05:27:00+00:00".to_string());

        let svc = Arc::new(SchedulerService::new(pg.clone()));
        let started = SchedulerService::try_start_due_task(svc.clone(), &pg, snapshot).await;

        assert!(
            !started,
            "a slot consumed since the tick's read must not be started again"
        );
        assert!(
            svc.get_running_tasks().await.is_empty(),
            "no mark is left behind"
        );
    }

    /// Positive control for the stale-snapshot refusals: an UNCHANGED real
    /// row is started through the same path. (A Script run releases its
    /// mark from its own poller, after this call returns.)
    #[tokio::test(flavor = "multi_thread")]
    async fn the_tick_starts_a_task_whose_row_is_unchanged() {
        // The started Script run resolves the workspace root; keep it off
        // the operator's config.
        let _amb = crate::test_env::isolated_ambient();
        let pg = PgDb::new_for_test().await;
        let mut stored = <ScheduledTask as ScheduledTaskExt>::new(
            "unchanged-snapshot-control".to_string(),
            None,
            crate::scheduler::schedule_expression_default(),
            ScheduledTaskType::Script {
                command: "true".to_string(),
                working_directory: None,
                timeout_seconds: Some(30),
            },
        );
        stored.enabled = true;
        stored.next_run = Some("2026-11-27T05:27:00+00:00".to_string());
        pg.insert_scheduled_task(&stored)
            .await
            .expect("insert the task row");
        let snapshot = pg
            .get_scheduled_task(&stored.id)
            .await
            .expect("read the row back")
            .expect("the row exists");

        let svc = Arc::new(SchedulerService::new(pg.clone()));
        let started = SchedulerService::try_start_due_task(svc.clone(), &pg, snapshot).await;

        assert!(started, "an unchanged row is started");
    }

    /// A probe-gated copy whose slot is already gone is refused BEFORE its
    /// probe runs: a met probe verdict is spent by the condition gate, so
    /// running the probe for a slot that will be refused wastes it.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_stale_probe_gated_copy_does_not_run_its_probe() {
        let marker =
            std::env::temp_dir().join(format!("stale-snapshot-probe-{}", uuid::Uuid::new_v4()));
        let pg = PgDb::new_for_test().await;
        let mut stored = <ScheduledTask as ScheduledTaskExt>::new(
            "stale-snapshot-probe-gated".to_string(),
            None,
            crate::scheduler::schedule_expression_default(),
            ScheduledTaskType::Script {
                command: "true".to_string(),
                working_directory: None,
                timeout_seconds: Some(30),
            },
        );
        stored.enabled = true;
        stored.next_run = Some("2026-11-27T06:27:00+00:00".to_string());
        stored.conditions = Some(crate::scheduler::ScheduleConditions {
            require_probe: Some(crate::scheduler::ProbeCondition {
                enabled: true,
                command: vec!["touch".to_string(), marker.to_string_lossy().into_owned()],
                poll_seconds: 60,
                timeout_seconds: 10,
            }),
            ..Default::default()
        });
        pg.insert_scheduled_task(&stored)
            .await
            .expect("insert the task row");

        let mut snapshot = pg
            .get_scheduled_task(&stored.id)
            .await
            .expect("read the row back")
            .expect("the row exists");
        snapshot.next_run = Some("2026-11-27T05:27:00+00:00".to_string());

        let svc = Arc::new(SchedulerService::new(pg.clone()));
        let started = SchedulerService::try_start_due_task(svc.clone(), &pg, snapshot).await;

        let probed = marker.exists();
        let _ = std::fs::remove_file(&marker);
        assert!(!started);
        assert!(!probed, "the probe must not run for a consumed slot");
    }
}

/// A waiting slot survives a start (`scheduler_slots`).
#[cfg(all(test, unix))]
#[path = "scheduler_slots_tests.rs"]
mod waiting_slot_tests;

/// `Command` tasks through the scheduler service (plan
/// `2026-09-13-move-fleet-scheduling-into-qontinui` Phase 2): the async arm,
/// overlap, catch-up and the fire-time policy. No database: the service's
/// row writes are no-ops without one, and the settle handle or
/// `running_tasks` is what each test reads.
#[cfg(all(test, unix))]
mod command_task_tests {
    use super::*;
    use crate::scheduler::{CatchUpPolicy, ScheduleExpression, ScheduledTaskStatus};
    use qontinui_types::scheduler::CommandOutput;
    use std::time::Duration;

    fn service_with_policy(policy: crate::security::SecurityPolicy) -> Arc<SchedulerService> {
        let mut svc = SchedulerService::new(None);
        svc.command_policy = Arc::new(move || policy.clone());
        Arc::new(svc)
    }

    fn command_task(name: &str, program: &str, args: &[&str]) -> ScheduledTask {
        ScheduledTask::new(
            name.to_string(),
            None,
            ScheduleExpression::Interval(21600),
            ScheduledTaskType::Command {
                program: program.into(),
                args: args.iter().map(|a| a.to_string()).collect(),
                working_directory: Some(std::env::temp_dir().to_string_lossy().to_string()),
                timeout_seconds: Some(60),
                output: CommandOutput::default(),
                detach: false,
            },
        )
    }

    /// A task whose child appends one line to `counter` per run, then sleeps.
    fn counting_task(name: &str, counter: &std::path::Path, sleep_secs: u32) -> ScheduledTask {
        let script = format!("echo run >> '{}'; sleep {sleep_secs}", counter.display());
        command_task(name, "sh", &["-c", &script])
    }

    fn runs(counter: &std::path::Path) -> usize {
        std::fs::read_to_string(counter)
            .map(|s| s.lines().count())
            .unwrap_or(0)
    }

    async fn wait_until(mut done: impl FnMut() -> bool, within: Duration) -> bool {
        let deadline = tokio::time::Instant::now() + within;
        while tokio::time::Instant::now() < deadline {
            if done() {
                return true;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        done()
    }

    /// `execute_task` hands a Command to the async arm and returns while the
    /// child still runs: a long command does not delay a second due task —
    /// the second one starts and FINISHES while the first is still running.
    #[tokio::test]
    async fn a_long_command_does_not_delay_a_second_due_task() {
        let dir = tempfile::tempdir().unwrap();
        let svc = service_with_policy(crate::security::SecurityPolicy::permissive());
        let long = counting_task("long", &dir.path().join("long"), 20);
        let short = counting_task("short", &dir.path().join("short"), 0);

        let t0 = std::time::Instant::now();
        svc.clone().execute_task(long.clone()).await;
        assert!(
            t0.elapsed() < Duration::from_secs(5),
            "execute_task waited on the command ({:?}) — it is on the sync path",
            t0.elapsed()
        );
        assert!(svc.is_task_running(&long.id).await);

        svc.clone().execute_task(short.clone()).await;
        let short_done = wait_until(
            || runs(&dir.path().join("short")) == 1,
            Duration::from_secs(10),
        )
        .await;
        assert!(short_done, "the second task never ran");
        let mut cleared = false;
        for _ in 0..200 {
            if !svc.is_task_running(&short.id).await {
                cleared = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        assert!(cleared, "the short task never settled");
        assert!(
            svc.is_task_running(&long.id).await,
            "the long task must still be running while the short one settled"
        );
        assert!(t0.elapsed() < Duration::from_secs(15));
    }

    /// Overlap: a second start of a task still in `running_tasks` (what the
    /// tick's skip and `execute_task`'s atomic mark both read) spawns nothing.
    #[tokio::test]
    async fn a_running_command_is_not_started_twice() {
        let dir = tempfile::tempdir().unwrap();
        let counter = dir.path().join("runs");
        let svc = service_with_policy(crate::security::SecurityPolicy::permissive());
        // Long enough that it is certainly still running when the second
        // starts arrive; the runtime's shutdown drops its tree guard.
        let task = counting_task("overlap", &counter, 30);
        svc.clone().execute_task(task.clone()).await;
        assert!(wait_until(|| runs(&counter) == 1, Duration::from_secs(10)).await);
        svc.clone().execute_task(task.clone()).await;
        svc.clone().execute_task(task.clone()).await;
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert_eq!(runs(&counter), 1, "an overlapping run was spawned");
        assert!(svc.is_task_running(&task.id).await);
    }

    /// Catch-up under `run_once`, through the REAL reconciler on a real
    /// database (the test harness's bundled PostgreSQL): a 6-hourly Command
    /// task created 20 h ago has three missed slots; `reconcile_missed_runs`
    /// collapses them to ONE late run of the command, recorded as a catch-up
    /// for the latest slot. A second pass finds nothing left to catch up.
    #[tokio::test]
    async fn reconcile_runs_a_missed_command_once_under_run_once() {
        let pg = crate::database::pg::PgDb::new_for_test().await;
        let mut settings = pg.get_scheduler_settings().await.unwrap();
        settings.enabled = true;
        pg.update_scheduler_settings(&settings).await.unwrap();

        let dir = tempfile::tempdir().unwrap();
        let counter = dir.path().join("runs");
        let mut task = counting_task("catch-up", &counter, 0);
        task.catch_up_policy = CatchUpPolicy::RunOnce;
        task.catch_up_grace_seconds = 60;
        let created = Utc::now() - chrono::Duration::hours(20);
        task.created_at = created.to_rfc3339();
        pg.insert_scheduled_task(&task).await.unwrap();

        let mut svc = SchedulerService::new(pg.clone());
        svc.command_policy = Arc::new(crate::security::SecurityPolicy::permissive);
        let svc = Arc::new(svc);
        svc.clone().reconcile_missed_runs().await.unwrap();

        let settled = |svc: Arc<SchedulerService>, id: String| async move {
            for _ in 0..400 {
                if !svc.is_task_running(&id).await {
                    if let Ok(h) = svc.pg().unwrap().get_execution_history(&id, 10).await {
                        if h.iter().all(|r| r.ended_at.is_some()) && !h.is_empty() {
                            return h;
                        }
                    }
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
            panic!("the catch-up run never settled");
        };
        let history = settled(svc.clone(), task.id.clone()).await;
        assert_eq!(runs(&counter), 1, "exactly one late run of the command");
        assert_eq!(history.len(), 1, "{history:?}");
        let row = &history[0];
        assert!(row.catch_up_run, "{row:?}");
        assert!(row.success, "{row:?}");
        assert!(
            matches!(row.status, ScheduledTaskStatus::Completed),
            "{row:?}"
        );
        let latest_slot = created + chrono::Duration::hours(18);
        let stamped = DateTime::parse_from_rfc3339(row.scheduled_for.as_deref().unwrap())
            .unwrap()
            .with_timezone(&Utc);
        assert_eq!(stamped.timestamp(), latest_slot.timestamp(), "{row:?}");

        // The latest slot is now covered: a second pass runs nothing.
        svc.clone().reconcile_missed_runs().await.unwrap();
        tokio::time::sleep(Duration::from_millis(500)).await;
        assert_eq!(
            runs(&counter),
            1,
            "a second reconcile re-ran a covered slot"
        );
    }

    /// The service judges a Command against the policy as it stands at FIRE
    /// time: tightened after registration, the task spawns nothing and its
    /// slot is released.
    #[tokio::test]
    async fn a_policy_tightened_after_registration_denies_at_fire_time() {
        let dir = tempfile::tempdir().unwrap();
        let marker = dir.path().join("ran");
        let task = command_task("denied", "touch", &[&marker.display().to_string()]);
        // Registered under the permissive default (create-time passes) …
        assert!(crate::scheduler_command::validate_command_task(
            &task.task,
            &crate::security::SecurityPolicy::permissive(),
            "permissive",
        )
        .is_ok());
        // … then the policy is tightened before it fires.
        let mut strict = crate::security::SecurityPolicy::permissive();
        strict.actions.blocked_commands = vec![r"^touch\b".to_string()];
        let svc = service_with_policy(strict);
        assert!(svc.try_mark_running(&task.id).await);
        let spec =
            crate::scheduler_command::CommandSpec::from_task(&task.name, &task.task).unwrap();
        let dispatch = svc
            .clone()
            .launch_and_await_command(task.id.clone(), task.name.clone(), true, None, spec)
            .await;
        let CommandDispatch::PolicyDenied(row) = dispatch else {
            panic!("a denied command must not run: {dispatch:?}");
        };
        let msg = row.error_message.as_deref().unwrap_or_default();
        assert!(msg.starts_with("policy denied: "), "{row:?}");
        assert!(matches!(row.status, ScheduledTaskStatus::Failed), "{row:?}");
        assert!(!row.triggered_auto_fix, "{row:?}");
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert!(!marker.exists(), "the child was spawned despite the denial");
        assert!(
            !svc.is_task_running(&task.id).await,
            "the slot was not released"
        );
    }

    /// A fire-time policy denial, on a real database, with
    /// `auto_fix_on_failure` set: the row is `Failed` with `policy denied: …`,
    /// no auto-fix session is attempted (an AI session cannot fix a policy
    /// denial), and no launch-failure backoff is applied — the streak counter
    /// is untouched and `next_run` stays on the task's own cadence.
    #[tokio::test]
    async fn a_fire_time_policy_denial_triggers_no_auto_fix_and_no_backoff() {
        let pg = crate::database::pg::PgDb::new_for_test().await;
        let dir = tempfile::tempdir().unwrap();
        let marker = dir.path().join("ran");
        let mut task = command_task("denied", "touch", &[&marker.display().to_string()]);
        task.auto_fix_on_failure = true;
        // A backoff base this large makes a backoff, had one been applied,
        // land at the 24 h cap — far past the task's own 6 h interval — so
        // the next_run bounds below can tell the two apart.
        task.launch_failure_backoff_seconds = 7 * 86_400;
        pg.insert_scheduled_task(&task).await.unwrap();

        let mut strict = crate::security::SecurityPolicy::permissive();
        strict.actions.blocked_commands = vec![r"^touch\b".to_string()];
        let mut svc = SchedulerService::new(pg.clone());
        svc.command_policy = Arc::new(move || strict.clone());
        let svc = Arc::new(svc);
        assert!(svc.try_mark_running(&task.id).await);
        let spec =
            crate::scheduler_command::CommandSpec::from_task(&task.name, &task.task).unwrap();
        let before = Utc::now();
        let dispatch = svc
            .clone()
            .launch_and_await_command(task.id.clone(), task.name.clone(), true, None, spec)
            .await;
        assert!(
            matches!(dispatch, CommandDispatch::PolicyDenied(_)),
            "{dispatch:?}"
        );
        assert!(!marker.exists());

        let history = pg.get_execution_history(&task.id, 10).await.unwrap();
        assert_eq!(history.len(), 1, "{history:?}");
        let row = &history[0];
        assert!(matches!(row.status, ScheduledTaskStatus::Failed), "{row:?}");
        assert!(
            row.error_message
                .as_deref()
                .unwrap_or_default()
                .starts_with("policy denied: "),
            "{row:?}"
        );
        assert!(
            !row.triggered_auto_fix && row.auto_fix_session_id.is_none(),
            "{row:?}"
        );

        let stored = pg.get_scheduled_task(&task.id).await.unwrap().unwrap();
        assert_eq!(
            stored.consecutive_launch_failures, 0,
            "a denial is no launch-failure streak"
        );
        // The task's own 6-hourly cadence (now + 6 h), not the 24 h backoff
        // the large base above would have produced.
        let next = DateTime::parse_from_rfc3339(stored.next_run.as_deref().expect("next_run"))
            .unwrap()
            .with_timezone(&Utc);
        let after = Utc::now();
        assert!(
            next >= before + chrono::Duration::seconds(21600 - 60)
                && next <= after + chrono::Duration::seconds(21600 + 60),
            "next_run {next} is not the task's own 6 h cadence from {before}..{after} \
             (a launch-failure backoff would put it ~24 h out)"
        );

        // And by construction: the denial path never reaches either lever.
        let src = include_str!("scheduler_service.rs");
        let (_, body) = src
            .split_once("    async fn record_policy_denial(")
            .expect("record_policy_denial");
        let (body, _) = body.split_once("\n    }\n").expect("fn end");
        assert!(!body.contains("launch_auto_fix"), "{body}");
        assert!(!body.contains("apply_launch_failure_backoff"), "{body}");
    }

    /// A detached Command is settled as launched and leaves `running_tasks`
    /// at once, though its child runs on.
    #[tokio::test]
    async fn a_detached_command_is_not_kept_running() {
        let dir = tempfile::tempdir().unwrap();
        let pidfile = dir.path().join("pid");
        let svc = service_with_policy(crate::security::SecurityPolicy::permissive());
        let mut task = command_task(
            "detached",
            "sh",
            &[
                "-c",
                &format!(
                    "echo $$ > '{p}.tmp' && mv '{p}.tmp' '{p}'; exec sleep 60",
                    p = pidfile.display()
                ),
            ],
        );
        if let ScheduledTaskType::Command { detach, .. } = &mut task.task {
            *detach = true;
        }
        assert!(svc.try_mark_running(&task.id).await);
        let spec =
            crate::scheduler_command::CommandSpec::from_task(&task.name, &task.task).unwrap();
        // Kills the detached sleeper even if an assert below fails first.
        let mut reaper = crate::scheduler_command::tests::PidFileReaper::new(&pidfile);
        let settled = svc
            .clone()
            .launch_and_await_command(task.id.clone(), task.name.clone(), false, None, spec)
            .await
            .settling()
            .expect("launched")
            .await
            .unwrap();
        assert!(settled.rows[0].success, "{:?}", settled.rows[0]);
        assert!(
            settled.rows[0]
                .error_message
                .as_deref()
                .is_some_and(|m| m.starts_with(crate::scheduler_command::DETACHED_LAUNCH_MESSAGE)),
            "history must tell a detached launch from an observed exit 0: {:?}",
            settled.rows[0].error_message
        );
        assert!(!svc.is_task_running(&task.id).await);
        assert!(wait_until(|| pidfile.exists(), Duration::from_secs(10)).await);
        let pid: i32 = std::fs::read_to_string(&pidfile)
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        reaper.pid = Some(pid);
        // SAFETY: signal 0 only checks existence.
        let alive = unsafe { libc::kill(pid, 0) } == 0;
        drop(reaper);
        assert!(
            alive,
            "the detached child is still running after settlement"
        );
    }
}
