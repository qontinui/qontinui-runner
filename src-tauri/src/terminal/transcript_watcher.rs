//! Transcript-tail populator for PTY-launched AI tabs (Phase 1.5).
//!
//! Watches Claude CLI's per-session JSONL transcripts on disk
//! (`<config_dir>/projects/<encoded-project>/<session_id>.jsonl`), parses
//! `Edit` / `Write` / `MultiEdit` `tool_use` blocks out of them, and calls
//! `pg.record_file_touched(session_id, file_path, None)` so that the
//! `project.session_touched_files` table populates for PTY tabs the same way
//! it already does for SDK chat sessions via `auto_register_file`.
//!
//! Why this exists: the dominant terminal-AI launch path
//! (`onLaunchAiSession` at `TerminalPage.tsx:389-424`) types `claude` into a
//! PTY shell. The Claude CLI runs as a child of the PTY, NOT of
//! `ClaudeSession::spawn`, so its tool-use stream is never read by the runner
//! and `auto_register_file` never fires for those tabs. Without this watcher,
//! the §1 traffic light has no rows to read for the dominant UX path.
//!
//! Reuses existing infrastructure:
//!   - `terminal::transcript::find_transcript_config_dirs(&qontinui_runner_lib::cli_profile::claude::PROFILE)` for config dirs.
//!   - `terminal::transcript::list_sessions()` for startup discovery.
//!   - `terminal::transcript::is_workflow_session_marker()` for the
//!     workflow-vs-interactive filter.
//!   - `terminal::transcript::parse_line_for_touched_files()` for parsing.
//!
//! Mirrors the `notify::RecommendedWatcher` + tokio-channel pattern from
//! `trigger_system/watchers/file_watcher.rs` and `wrappers/registry.rs`.

use notify::{Event, EventKind, RecommendedWatcher, RecursiveMode, Watcher};
use once_cell::sync::OnceCell;
use qontinui_runner_lib::wedge_diagnostics::spawn_blocking_tracked;
use serde_json::json;
use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime};
use tokio::io::{AsyncBufReadExt, AsyncSeekExt, BufReader};
use tokio::sync::{mpsc, Mutex as TokioMutex, Notify, Semaphore};
use tracing::{debug, info, warn};

use super::transcript::{
    find_transcript_config_dirs, first_command_of_line, is_workflow_session_marker, list_sessions,
    parse_line_for_agent_log, parse_line_for_touched_files, AgentLogObs, FirstCommandObservation,
};
use crate::claude_session::coord_register::{AgentLogEmitter, AiCoordRegistrar};
use crate::session::session_transcript_tailer::SessionTranscriptTailer;
use crate::settings::TranscriptWatcherSettings;

/// Ceiling for "recent enough to schedule a tail task on startup". Older
/// JSONLs are skipped — they belong to closed sessions whose tabs the user
/// can no longer act on.
const STARTUP_RECENCY: Duration = Duration::from_secs(24 * 60 * 60);

/// Per-tail-task fallback poll interval — the BASE of the backoff ladder in
/// [`next_fallback_tick`]. Defends a missed `Modify` event from `notify` by
/// ensuring the loop runs at least this often even without a wake, while the
/// file is actively being written to. A tail that has been idle longer backs
/// off (5 s after 30 s idle, 30 s after 5 min), and every tick carries ±20 %
/// jitter so a cohort of tails woken together de-phases instead of locking
/// into the 1 Hz spawn cascade that kept tokio's blocking pool from ever
/// retiring an idle thread (plan
/// `2026-09-21-runner-blocking-pool-ratchets-to-peak-because-transcript-tails-rotate-every-idle-thread`,
/// Evidence 4 and 7).
const TAIL_FALLBACK_TICK: Duration = Duration::from_secs(1);

/// Idle-for beyond which the fallback tick steps from 1 s to 5 s.
const TAIL_BACKOFF_STEP_1: Duration = Duration::from_secs(30);
/// Fallback tick between [`TAIL_BACKOFF_STEP_1`] and [`TAIL_BACKOFF_STEP_2`].
const TAIL_FALLBACK_TICK_MID: Duration = Duration::from_secs(5);
/// Idle-for beyond which the fallback tick steps from 5 s to 30 s.
const TAIL_BACKOFF_STEP_2: Duration = Duration::from_secs(5 * 60);
/// Fallback tick beyond [`TAIL_BACKOFF_STEP_2`].
const TAIL_FALLBACK_TICK_SLOW: Duration = Duration::from_secs(30);
/// Fraction of the base tick the jitter may add or subtract.
const TAIL_TICK_JITTER_FRACTION: f64 = 0.2;

/// Consecutive `tokio::fs::metadata` failures after which a tail parks
/// instead of retrying forever. A deleted transcript whose `Remove` event
/// never arrives (Windows delivers it late or not at all for a file another
/// process still holds open) used to keep its tail polling for the rest of
/// the process's life.
const METADATA_ERROR_PARK_STREAK: u32 = 3;

/// How often the orchestrator sweeps PARKED entries older than the retention
/// window out of the registry.
const PARKED_SWEEP_INTERVAL: Duration = Duration::from_secs(60);

/// Width of the window the cohort-wake detector counts wakes in.
const COHORT_WAKE_WINDOW: Duration = Duration::from_millis(250);

/// More than this many tails woken inside one [`COHORT_WAKE_WINDOW`] is a
/// "cohort wake" — the shape that minted the +51 / +125 pool-thread steps
/// nothing logged (plan Evidence 5). Recorded once per window at `info!`.
pub(crate) const COHORT_WAKE_THRESHOLD: usize = 25;

/// Where a freshly scheduled tail puts its byte cursor.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum TailStart {
    /// Offset 0 — a file we saw being created, so nothing has been read yet.
    Start,
    /// The file's current length — a file that predates this tail, whose
    /// earlier content belongs to a session we cannot attribute reads to.
    Eof,
    /// An exact byte offset — the cursor a PARKED tail left behind, so the
    /// append that revived it is read rather than skipped or re-read.
    At(u64),
}

/// Why a tail task returned.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum TailExit {
    /// The registry cancelled it (its transcript was removed).
    Cancelled,
    /// The in-task re-check found the workflow-session marker.
    WorkflowTornDown,
    /// Neither a wake nor byte growth for the configured idle timeout, or the
    /// file's metadata was unreadable [`METADATA_ERROR_PARK_STREAK`] times in
    /// a row. The task is gone; `cursor` is what the registry keeps so the
    /// next `Modify` revives the tail from exactly here. `seen_len` is the
    /// file length the tail last observed — which is NOT the cursor when the
    /// file ends in an unterminated fragment — and it is what the exit
    /// closure compares the on-disk length against to decide whether a
    /// `Modify` was lost between the idle check and the park. Comparing
    /// against the cursor instead revived every fragment-tailed file once per
    /// idle timeout, forever.
    Idle { cursor: u64, seen_len: u64 },
}

/// One step of a [`TailReader`].
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum TailStep {
    /// Fully-terminated lines appended past the cursor, in file order, each
    /// still carrying its `\n`. Never empty. `truncated` says the file shrank
    /// since the previous step and the cursor restarted at 0 before this read
    /// — the consumer resets any per-file prefix state. `file_start` is the
    /// FILE offset `bytes` begins at: the cursor this read started from,
    /// after any truncation reset, so 0 exactly when `bytes` is the file's
    /// head.
    Appended {
        bytes: String,
        truncated: bool,
        file_start: u64,
    },
    /// The reader is finished; nothing more will be delivered.
    Exit(TailExit),
}

/// Spawn-time tail configuration, derived once from
/// [`TranscriptWatcherSettings`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct TailConfig {
    /// Zero = never park.
    pub(crate) idle_timeout: Duration,
    /// How long a PARKED entry is kept before the sweep drops it.
    pub(crate) parked_retention: Duration,
}

impl From<&TranscriptWatcherSettings> for TailConfig {
    fn from(s: &TranscriptWatcherSettings) -> Self {
        Self {
            idle_timeout: Duration::from_secs(s.tail_idle_timeout_secs),
            parked_retention: Duration::from_secs(s.tail_parked_retention_secs),
        }
    }
}

/// Next fallback tick for a tail that has been idle for `idle_for`, with
/// `jitter` in `[-1, 1]` (values outside are clamped) spreading the result
/// across `[0.8, 1.2] × base`. Pure, so the ladder is unit-tested; the loop
/// draws `jitter` from `rand`.
///
/// Base: [`TAIL_FALLBACK_TICK`] (1 s) while `idle_for < 30 s`,
/// [`TAIL_FALLBACK_TICK_MID`] (5 s) until 5 min, [`TAIL_FALLBACK_TICK_SLOW`]
/// (30 s) beyond. With ~550 mostly-idle tails this takes the blocking-pool
/// spawn stream from ~450/s to well under 30/s — below the N/10 rotation
/// rate at which tokio's keep-alive starts retiring idle threads again.
pub(crate) fn next_fallback_tick(idle_for: Duration, jitter: f64) -> Duration {
    let base = if idle_for < TAIL_BACKOFF_STEP_1 {
        TAIL_FALLBACK_TICK
    } else if idle_for < TAIL_BACKOFF_STEP_2 {
        TAIL_FALLBACK_TICK_MID
    } else {
        TAIL_FALLBACK_TICK_SLOW
    };
    let jitter = if jitter.is_finite() {
        jitter.clamp(-1.0, 1.0)
    } else {
        0.0
    };
    base.mul_f64(1.0 + TAIL_TICK_JITTER_FRACTION * jitter)
}

/// A uniform draw in `[-1, 1)` for [`next_fallback_tick`].
fn random_jitter() -> f64 {
    rand::random::<f64>() * 2.0 - 1.0
}

// ── Process-wide gauge (served on `/health` as `transcriptWatcher`) ──────────
//
// The registry sits behind a tokio mutex, so the counts a sync, lock-free
// `health_snapshot` needs are kept in atomics that every registry mutation
// updates. There is exactly one registry per process (the `WATCHER`
// `OnceCell` rejects a second `start_transcript_watcher`), so the atomics
// describe it.

/// Live tail tasks in the registry.
static TAILS_LIVE: AtomicUsize = AtomicUsize::new(0);
/// Parked entries in the registry.
static TAILS_PARKED: AtomicUsize = AtomicUsize::new(0);
/// Tail tasks spawned since boot (revives included).
static TAILS_STARTED_SINCE_BOOT: AtomicU64 = AtomicU64::new(0);
/// Tail tasks that returned since boot, for any reason.
static TAILS_ENDED_SINCE_BOOT: AtomicU64 = AtomicU64::new(0);
/// Unix milliseconds of the last cohort wake; 0 = none since boot.
static LAST_COHORT_WAKE_UNIX_MS: AtomicU64 = AtomicU64::new(0);
/// Wake count of the last cohort wake's window.
static LAST_COHORT_WAKE_COUNT: AtomicUsize = AtomicUsize::new(0);
/// Monotonic id for tail tasks, so a task's exit only ever touches the
/// registry entry it was spawned for.
static NEXT_TASK_ID: AtomicU64 = AtomicU64::new(1);

/// The watcher's gauge, for `/health`'s `transcriptWatcher` key. Sync and
/// lock-free — reads atomics only.
///
/// `lastCohortWake` is `null` until the first cohort wake since boot; that is
/// "none observed", never "unknown" — the detector runs on every wake.
pub fn health_snapshot() -> serde_json::Value {
    let last_cohort_wake = match LAST_COHORT_WAKE_UNIX_MS.load(Ordering::Relaxed) {
        0 => serde_json::Value::Null,
        ms => {
            let at = chrono::DateTime::<chrono::Utc>::from(
                SystemTime::UNIX_EPOCH + Duration::from_millis(ms),
            )
            .to_rfc3339();
            json!({
                "at": at,
                "count": LAST_COHORT_WAKE_COUNT.load(Ordering::Relaxed),
            })
        }
    };
    json!({
        "tailsLive": TAILS_LIVE.load(Ordering::Relaxed),
        "tailsParked": TAILS_PARKED.load(Ordering::Relaxed),
        "tailsStartedSinceBoot": TAILS_STARTED_SINCE_BOOT.load(Ordering::Relaxed),
        "tailsEndedSinceBoot": TAILS_ENDED_SINCE_BOOT.load(Ordering::Relaxed),
        "lastCohortWake": last_cohort_wake,
    })
}

/// A cohort wake the detector reported for one window.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct CohortWake {
    /// Wakes counted in the window so far (grows as the window continues).
    pub(crate) count: usize,
    /// The first three session ids woken in the window.
    pub(crate) first_ids: Vec<String>,
    /// True on the observation that crossed the threshold — the one to log.
    pub(crate) newly_crossed: bool,
}

/// Counts tail wakes (a `Modify` delivered to a live tail, or a parked
/// revive) in fixed [`COHORT_WAKE_WINDOW`]s and reports when a window holds
/// more than [`COHORT_WAKE_THRESHOLD`] of them. Pure over an injected clock.
#[derive(Debug)]
pub(crate) struct CohortWakeDetector {
    window_start: Instant,
    count: usize,
    first_ids: Vec<String>,
    threshold: usize,
}

impl CohortWakeDetector {
    pub(crate) fn new(threshold: usize, now: Instant) -> Self {
        Self {
            window_start: now,
            count: 0,
            first_ids: Vec::with_capacity(3),
            threshold,
        }
    }

    /// Record one wake. Returns `Some` while the current window is over the
    /// threshold; `newly_crossed` is true exactly once per window.
    pub(crate) fn observe(&mut self, session_id: &str, now: Instant) -> Option<CohortWake> {
        if now.saturating_duration_since(self.window_start) > COHORT_WAKE_WINDOW {
            self.window_start = now;
            self.count = 0;
            self.first_ids.clear();
        }
        self.count += 1;
        if self.first_ids.len() < 3 {
            self.first_ids.push(session_id.to_string());
        }
        if self.count > self.threshold {
            Some(CohortWake {
                count: self.count,
                first_ids: self.first_ids.clone(),
                newly_crossed: self.count == self.threshold + 1,
            })
        } else {
            None
        }
    }
}

/// Record a cohort wake in the gauge and, on the crossing observation, log
/// it — the line Evidence 5 was missing.
fn record_cohort_wake(wake: &CohortWake) {
    LAST_COHORT_WAKE_COUNT.store(wake.count, Ordering::Relaxed);
    if wake.newly_crossed {
        let ms = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .map(|d| d.as_millis() as u64)
            .unwrap_or(0)
            .max(1);
        LAST_COHORT_WAKE_UNIX_MS.store(ms, Ordering::Relaxed);
        info!(
            count = wake.count,
            window_ms = COHORT_WAKE_WINDOW.as_millis() as u64,
            first_sessions = %wake.first_ids.join(", "),
            "transcript_watcher: cohort wake — more than {} tails woken inside one window",
            COHORT_WAKE_THRESHOLD
        );
    }
}

/// Hold the watcher for the app's lifetime. `notify::RecommendedWatcher` is
/// `Drop`-stop-the-watcher, so we keep it alive in a `OnceCell`. The watcher
/// is opaque to the rest of the program; its events flow through an
/// `mpsc::Sender` instead. The std::sync::Mutex is never actually locked
/// after `set()` — it's just a `Send + Sync` wrapper for the
/// not-necessarily-Sync watcher handle.
static WATCHER: OnceCell<std::sync::Mutex<Vec<RecommendedWatcher>>> = OnceCell::new();

/// The config dirs whose `projects/` root this process's watcher is actually
/// watching, set once when it starts. Empty until then (and forever on a
/// runner whose watcher never started).
static WATCHED_CONFIG_DIRS: OnceCell<Vec<PathBuf>> = OnceCell::new();

/// The config dirs the transcript watcher watches — the only roots a
/// `POST /sessions/transcript-bind` may bind a JSONL from, since a file
/// elsewhere would never be tailed after the bind.
pub fn watched_config_dirs() -> Vec<PathBuf> {
    WATCHED_CONFIG_DIRS.get().cloned().unwrap_or_default()
}

/// Errors a tail task can return. Non-fatal — the supervisor logs and
/// proceeds.
#[derive(Debug, thiserror::Error)]
enum TailError {
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),
}

/// Handle to a running tail task. Wakes the task on `notify`-fired events and
/// supports clean cancellation. `id` is the task's own [`NEXT_TASK_ID`]
/// draw: a task's exit path only parks or removes the entry if it still
/// carries this id, so a `Remove` + re-`Create` that raced the exit is never
/// clobbered by a stale writer.
struct TailHandle {
    wake: Arc<Notify>,
    cancel: Arc<Notify>,
    id: u64,
}

/// One registry entry per transcript session id.
enum TailEntry {
    /// A task is running and can be woken or cancelled.
    Live(TailHandle),
    /// The task exited on idle. No task exists; the cursor is what the next
    /// `Modify` revives from. Dropped by `Remove` or by the retention sweep.
    Parked {
        path: PathBuf,
        cursor: u64,
        parked_at: Instant,
    },
}

/// The per-session registry. Every mutation goes through a method here so
/// the [`TAILS_LIVE`] / [`TAILS_PARKED`] atomics `health_snapshot` reads
/// stay equal to the map's composition.
#[derive(Default)]
struct TailRegistry {
    entries: HashMap<String, TailEntry>,
}

type SharedRegistry = Arc<TokioMutex<TailRegistry>>;

fn account_inserted(entry: &TailEntry) {
    match entry {
        TailEntry::Live(_) => TAILS_LIVE.fetch_add(1, Ordering::Relaxed),
        TailEntry::Parked { .. } => TAILS_PARKED.fetch_add(1, Ordering::Relaxed),
    };
}

fn account_removed(entry: &TailEntry) {
    match entry {
        TailEntry::Live(_) => TAILS_LIVE.fetch_sub(1, Ordering::Relaxed),
        TailEntry::Parked { .. } => TAILS_PARKED.fetch_sub(1, Ordering::Relaxed),
    };
}

impl TailRegistry {
    fn get(&self, session_id: &str) -> Option<&TailEntry> {
        self.entries.get(session_id)
    }

    #[cfg(test)]
    fn len(&self) -> usize {
        self.entries.len()
    }

    /// Insert a live handle, displacing whatever was there (a parked entry
    /// being revived). Callers check for an existing `Live` first.
    fn insert_live(&mut self, session_id: String, handle: TailHandle) {
        let entry = TailEntry::Live(handle);
        account_inserted(&entry);
        if let Some(old) = self.entries.insert(session_id, entry) {
            account_removed(&old);
        }
    }

    /// Remove the entry outright (the `Remove` arm). Returns it so a live
    /// task can be cancelled.
    fn remove(&mut self, session_id: &str) -> Option<TailEntry> {
        let old = self.entries.remove(session_id)?;
        account_removed(&old);
        Some(old)
    }

    /// The exit path of task `task_id`: replace ITS live entry with a parked
    /// one carrying `cursor`. A no-op (returns false) when the entry is gone
    /// or belongs to a newer task.
    fn park_if_current(
        &mut self,
        session_id: &str,
        task_id: u64,
        path: PathBuf,
        cursor: u64,
        now: Instant,
    ) -> bool {
        if !self.is_current_live(session_id, task_id) {
            return false;
        }
        let parked = TailEntry::Parked {
            path,
            cursor,
            parked_at: now,
        };
        account_inserted(&parked);
        if let Some(old) = self.entries.insert(session_id.to_string(), parked) {
            account_removed(&old);
        }
        true
    }

    /// The exit path of task `task_id`: remove ITS live entry. A no-op
    /// (returns false) when the entry is gone or belongs to a newer task.
    fn remove_if_current(&mut self, session_id: &str, task_id: u64) -> bool {
        if !self.is_current_live(session_id, task_id) {
            return false;
        }
        self.remove(session_id).is_some()
    }

    fn is_current_live(&self, session_id: &str, task_id: u64) -> bool {
        matches!(
            self.entries.get(session_id),
            Some(TailEntry::Live(h)) if h.id == task_id
        )
    }

    /// Drop every parked entry parked longer than `retention` ago. Returns
    /// how many were dropped.
    fn sweep_parked(&mut self, retention: Duration, now: Instant) -> usize {
        let before = self.entries.len();
        self.entries.retain(|_, entry| match entry {
            TailEntry::Live(_) => true,
            TailEntry::Parked { parked_at, .. } => {
                let keep = now.saturating_duration_since(*parked_at) < retention;
                if !keep {
                    account_removed(entry);
                }
                keep
            }
        });
        before - self.entries.len()
    }
}

/// Public entry point. Spawns the watcher + tail tasks asynchronously and
/// returns immediately. The watcher lives until process exit; do not call
/// twice for the same process.
///
/// `workspace_paths` is the list of project paths the runner currently tracks
/// (typically a single workspace root). Each path is matched against every
/// discovered config dir's `projects/<encoded>/` folder.
///
/// `tailer` is the session-repository transcript tailer (plan
/// `2026-08-26-claude-code-session-repository-in-qontinui-web` Phase 2). It is
/// a SECOND consumer of the same byte-cursor read this watcher already
/// performs — deliberately not a second watcher, so there is one cursor, one
/// rotation/truncation handler and one workflow-session filter rather than two
/// that can disagree. `None` disables it entirely.
///
/// `settings` is read ONCE by the caller (`crate::settings::get_transcript_watcher_settings`)
/// — the idle-park and parked-retention knobs are spawn-time.
pub fn start_transcript_watcher(
    app_handle: tauri::AppHandle,
    pg: Arc<crate::database::pg::PgDb>,
    workspace_paths: Vec<String>,
    registrar: Option<Arc<AiCoordRegistrar>>,
    tailer: Option<Arc<SessionTranscriptTailer>>,
    settings: TranscriptWatcherSettings,
) -> Result<(), String> {
    if WATCHER.get().is_some() {
        return Err("transcript watcher already started".to_string());
    }

    let cfg = TailConfig::from(&settings);
    info!(
        tail_idle_timeout_secs = settings.tail_idle_timeout_secs,
        tail_parked_retention_secs = settings.tail_parked_retention_secs,
        "transcript_watcher: starting with {} workspace path(s)",
        workspace_paths.len()
    );
    // Phase 9 (plan 2026-09-18-notifications-are-agent-actions-and-alerts-are-
    // agent-work): record the notifier gate's value once per process.
    super::commit_report::log_action_notify_gate();

    // Spawn the orchestrator on the tokio runtime. It owns the channel, the
    // watcher, and the per-session task map.
    tauri::async_runtime::spawn(async move {
        if let Err(e) =
            run_orchestrator(app_handle, pg, workspace_paths, registrar, tailer, cfg).await
        {
            warn!("transcript_watcher: orchestrator exited with error: {}", e);
        }
    });

    Ok(())
}

/// Long-lived task: builds the `notify` watcher per config dir, schedules
/// startup tail tasks, and dispatches filesystem events to per-session
/// handles.
async fn run_orchestrator(
    app_handle: tauri::AppHandle,
    pg: Arc<crate::database::pg::PgDb>,
    workspace_paths: Vec<String>,
    registrar: Option<Arc<AiCoordRegistrar>>,
    tailer: Option<Arc<SessionTranscriptTailer>>,
    cfg: TailConfig,
) -> Result<(), String> {
    let config_dirs =
        find_transcript_config_dirs(&qontinui_runner_lib::cli_profile::claude::PROFILE);
    if config_dirs.is_empty() {
        info!("transcript_watcher: no Claude config dirs found; nothing to watch");
        return Ok(());
    }

    // session_id -> live handle or parked cursor
    let tasks: SharedRegistry = Arc::new(TokioMutex::new(TailRegistry::default()));

    // ── 0. Parked-retention sweep ─────────────────────────────────────────
    //
    // A parked entry older than the retention window is dropped, so the
    // registry is bounded by files touched within that window rather than
    // by files created since boot. Its own task so the dispatch loop below
    // stays a plain `recv`.
    {
        let tasks = tasks.clone();
        let retention = cfg.parked_retention;
        tauri::async_runtime::spawn(async move {
            let mut ticks = tokio::time::interval(PARKED_SWEEP_INTERVAL);
            ticks.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            loop {
                ticks.tick().await;
                let dropped = tasks.lock().await.sweep_parked(retention, Instant::now());
                if dropped > 0 {
                    debug!(
                        dropped,
                        retention_secs = retention.as_secs(),
                        "transcript_watcher: swept parked tails past retention"
                    );
                }
            }
        });
    }

    // The event channel is created BEFORE discovery: every tail task holds
    // a sender so an exit that parks a cursor with bytes already past it can
    // feed itself back through the dispatcher as a `Modify` (see the exit
    // closure in `schedule_tail`). One `mpsc` channel for all config dirs;
    // each `notify` callback runs in a sync context so it uses `try_send`.
    let (tx, mut rx) = mpsc::channel::<Event>(128);
    let revive_tx = tx.clone();

    // ── 1. Discovery on startup ───────────────────────────────────────────
    //
    // For every (config_dir × workspace_path) pair, list current sessions and
    // schedule a tail starting from EOF for any whose mtime is within the
    // last STARTUP_RECENCY.
    let now = SystemTime::now();
    let mut transcripts_on_disk = 0usize;
    let mut recent_transcripts = 0usize;
    for config_dir in &config_dirs {
        for project in &workspace_paths {
            let sessions = match list_sessions(config_dir, project) {
                Ok(s) => s,
                Err(e) => {
                    debug!(
                        "transcript_watcher: list_sessions({:?}, {}) failed: {}",
                        config_dir, project, e
                    );
                    continue;
                }
            };
            for s in sessions {
                let jsonl = startup_transcript_path(config_dir, project, &s.session_id);
                if !jsonl.exists() {
                    continue;
                }
                transcripts_on_disk += 1;
                let mtime_ok = std::fs::metadata(&jsonl)
                    .ok()
                    .and_then(|m| m.modified().ok())
                    .map(|t| now.duration_since(t).unwrap_or_default() <= STARTUP_RECENCY)
                    .unwrap_or(false);
                if !mtime_ok {
                    continue;
                }
                recent_transcripts += 1;
                schedule_tail(
                    &tasks,
                    s.session_id.clone(),
                    jsonl,
                    pg.clone(),
                    app_handle.clone(),
                    registrar.clone(),
                    tailer.clone(),
                    TailStart::Eof,
                    cfg,
                    revive_tx.clone(),
                )
                .await;
            }
        }
    }

    // ── 1a. Transcript-absence symptom check ──────────────────────────────
    //
    // This watcher is the ONLY populator of `project.session_touched_files` for
    // PTY-launched AI tabs, so "no transcripts" means coord's cross-session
    // file-conflict traffic light is blind for the dominant session type —
    // with no second writer to cover it. Nothing used to notice: a 2026-07-28
    // report of "13 live sessions, zero transcripts" ran for a week on a
    // misdiagnosed cause and was ultimately traced to a probe that searched
    // `$HOME/.claude` while the fleet sets `CLAUDE_CONFIG_DIR` per account —
    // i.e. it would have reported zero no matter what.
    //
    // So this logs the config dirs it ACTUALLY searched. That is the whole
    // point: it makes "we looked in the wrong place" distinguishable from
    // "persistence is off", which is exactly the distinction the original
    // investigation could not make.
    let searched: Vec<String> = config_dirs
        .iter()
        .map(|d| d.to_string_lossy().to_string())
        .collect();
    if workspace_paths.is_empty() {
        // Nothing was searched, so "zero found" carries no information —
        // emitting the warning here would be the same looked-in-the-wrong-place
        // false signal it exists to prevent.
        info!(
            config_dirs = %searched.join(", "),
            "transcript_watcher: no workspace paths tracked yet; transcript-absence check skipped"
        );
    } else if transcripts_on_disk == 0 {
        let account_env = qontinui_runner_lib::cli_profile::account_env_var(
            &qontinui_runner_lib::cli_profile::claude::PROFILE,
        )
        .unwrap_or("<no account env var>");
        warn!(
            config_dirs = %searched.join(", "),
            workspace_paths = %workspace_paths.join(", "),
            account_env,
            "transcript_watcher: ZERO Claude transcripts found for any watched workspace path. \
             project.session_touched_files will not populate for PTY tabs, so cross-session file \
             conflict detection is blind for them. Verify the config dirs listed here are the \
             ones the CLI actually writes to (the `account_env` variable is set per account) \
             BEFORE concluding that transcript persistence is off."
        );
    } else {
        info!(
            transcripts_on_disk,
            recent_transcripts,
            config_dirs = %searched.join(", "),
            "transcript_watcher: startup discovery complete"
        );
    }

    // ── 2. Live watching ──────────────────────────────────────────────────

    let mut watchers: Vec<RecommendedWatcher> = Vec::new();
    let mut watched_dirs: Vec<PathBuf> = Vec::new();
    for config_dir in &config_dirs {
        let projects_root = config_dir.join("projects");
        if !projects_root.exists() {
            continue;
        }
        let tx_for_handler = tx.clone();
        let watcher_result =
            notify::recommended_watcher(move |res: Result<Event, notify::Error>| {
                if let Ok(ev) = res {
                    let _ = tx_for_handler.try_send(ev);
                }
            });
        let mut watcher = match watcher_result {
            Ok(w) => w,
            Err(e) => {
                warn!(
                    "transcript_watcher: failed to create watcher for {:?}: {}",
                    projects_root, e
                );
                continue;
            }
        };
        if let Err(e) = watcher.watch(&projects_root, PROJECTS_WATCH_MODE) {
            warn!(
                "transcript_watcher: failed to watch {:?}: {}",
                projects_root, e
            );
            continue;
        }
        info!("transcript_watcher: watching {:?}", projects_root);
        watchers.push(watcher);
        watched_dirs.push(config_dir.clone());
    }

    // Record which config dirs are ACTUALLY watched, so
    // `POST /sessions/transcript-bind` binds only files this watcher tails.
    let _ = WATCHED_CONFIG_DIRS.set(watched_dirs);

    // Stash watchers so they live until process exit. Re-entry into
    // `start_transcript_watcher` is rejected by the `OnceCell` guard above.
    let _ = WATCHER.set(std::sync::Mutex::new(watchers));

    // ── 3. Event dispatch loop ────────────────────────────────────────────
    let mut cohort = CohortWakeDetector::new(COHORT_WAKE_THRESHOLD, Instant::now());
    while let Some(event) = rx.recv().await {
        for path in &event.paths {
            let Some(session_id) = tail_key_for_event_path(path) else {
                continue;
            };

            match event.kind {
                EventKind::Create(_) => {
                    // Create: read first 5 lines, run workflow filter; if
                    // interactive, schedule a tail starting at offset 0.
                    if path_looks_like_workflow_session(path) {
                        debug!(
                            "transcript_watcher: skipping workflow session {} ({})",
                            session_id,
                            path.display()
                        );
                        continue;
                    }
                    schedule_tail(
                        &tasks,
                        session_id.clone(),
                        path.clone(),
                        pg.clone(),
                        app_handle.clone(),
                        registrar.clone(),
                        tailer.clone(),
                        TailStart::Start,
                        cfg,
                        revive_tx.clone(),
                    )
                    .await;
                }
                EventKind::Modify(_) => {
                    // Wake a live task; revive a parked one from its cursor;
                    // if neither, treat as a create (the runner may have
                    // started after the file).
                    let action = {
                        let map = tasks.lock().await;
                        match map.get(&session_id) {
                            Some(TailEntry::Live(h)) => {
                                h.wake.notify_one();
                                ModifyAction::Woken
                            }
                            Some(TailEntry::Parked { cursor, .. }) => {
                                ModifyAction::Revive { cursor: *cursor }
                            }
                            None => ModifyAction::Fresh,
                        }
                    };
                    match action {
                        ModifyAction::Woken => {
                            if let Some(w) = cohort.observe(&session_id, Instant::now()) {
                                record_cohort_wake(&w);
                            }
                        }
                        ModifyAction::Revive { cursor } => {
                            // No `path_looks_like_workflow_session` sniff: the
                            // file's head was judged from offset 0 before this
                            // tail's chain began (by the `Create` / `Fresh`
                            // sniff, startup discovery's `list_sessions`
                            // filter, or step 6 on the chain's offset-0
                            // batch), and a revived tail never re-judges a
                            // mid-file batch (`HeadWorkflowCheck`). One
                            // exception: `schedule_tail`'s moved-path arm, a
                            // parked entry under a DIFFERENT path, opens the
                            // event's path at EOF with no sniff, so that
                            // path's head is judged by no one (plan
                            // `2026-11-24-a-restarted-transcript-tail-tears-down-a-terminal-session-as-a-workflow-session`,
                            // Risks: "One opening is judged by no one, under
                            // A").
                            //
                            // The cursor is carried OUT from under the lock:
                            // if the retention sweep or a `Remove` drops the
                            // parked entry between this decision and
                            // `schedule_tail` re-taking the lock, the `None`
                            // arm still starts at the parked cursor rather
                            // than at EOF, so the append that woke us is not
                            // skipped.
                            if let Some(w) = cohort.observe(&session_id, Instant::now()) {
                                record_cohort_wake(&w);
                            }
                            schedule_tail(
                                &tasks,
                                session_id.clone(),
                                path.clone(),
                                pg.clone(),
                                app_handle.clone(),
                                registrar.clone(),
                                tailer.clone(),
                                TailStart::At(cursor),
                                cfg,
                                revive_tx.clone(),
                            )
                            .await;
                        }
                        ModifyAction::Fresh => {
                            if path_looks_like_workflow_session(path) {
                                continue;
                            }
                            schedule_tail(
                                &tasks,
                                session_id.clone(),
                                path.clone(),
                                pg.clone(),
                                app_handle.clone(),
                                registrar.clone(),
                                tailer.clone(),
                                TailStart::Eof,
                                cfg,
                                revive_tx.clone(),
                            )
                            .await;
                        }
                    }
                }
                EventKind::Remove(_) => {
                    let mut map = tasks.lock().await;
                    match map.remove(&session_id) {
                        Some(TailEntry::Live(h)) => {
                            h.cancel.notify_one();
                            debug!(
                                "transcript_watcher: cancelled tail for removed session {}",
                                session_id
                            );
                        }
                        Some(TailEntry::Parked { .. }) => {
                            debug!(
                                "transcript_watcher: dropped parked tail for removed session {}",
                                session_id
                            );
                        }
                        None => {}
                    }
                }
                _ => {}
            }
        }
    }

    Ok(())
}

/// What the dispatch loop decided under the registry lock for a `Modify`
/// event, acted on after the lock is released.
enum ModifyAction {
    /// A live tail was notified.
    Woken,
    /// A parked entry exists; reschedule from its cursor (carried here so a
    /// sweep racing the reschedule cannot downgrade the start to EOF).
    Revive { cursor: u64 },
    /// No entry; treat as a create.
    Fresh,
}

/// How each `<config>/projects` root is watched. RECURSIVE is load-bearing
/// twice over: a session transcript sits one level below the root
/// (`projects/<cwd>/<sid>.jsonl`), and a subagent sidechain three
/// (`projects/<cwd>/<sid>/subagents/<name>.jsonl`) — the file whose growth is
/// its parent session's liveness while the parent waits on it ([`SidechainTail`]).
const PROJECTS_WATCH_MODE: RecursiveMode = RecursiveMode::Recursive;

/// The dispatcher's decision for one watch-event path: the key its tail runs
/// under, or `None` to ignore the path. Only `*.jsonl` files are attended to,
/// keyed by their file stem — so a top-level transcript is keyed by its
/// session id, and a subagent sidechain `<sid>/subagents/agent-x.jsonl` by
/// `agent-x` (its tail then resolves the parent through [`SidechainTail`]).
fn tail_key_for_event_path(path: &Path) -> Option<String> {
    if path.extension().and_then(|e| e.to_str()) != Some("jsonl") {
        return None;
    }
    path.file_stem()
        .and_then(|s| s.to_str())
        .map(str::to_string)
}

/// What a tail knows, once at tail start, about the file it tails when that
/// file is a subagent SIDECHAIN (`<projects>/<cwd>/<sid>/subagents/<name>.jsonl`).
/// `None` for every other transcript.
#[derive(Debug, Clone, PartialEq, Eq)]
struct SidechainTail {
    /// The parent session: its key and its own transcript path.
    owner: crate::session::transcript_autobind::SidechainOwner,
    /// The parent's first lines carry the workflow marker. The watcher never
    /// tails a workflow transcript into the session tailer, yet such a parent
    /// CAN be bound: the pinned plane keys the registrar by `task_run_id`,
    /// which the runner pins as the CLI session id, so its sidechains would
    /// heartbeat the task-run row. The sidechain lane serves the plane the
    /// parent lane serves, so a workflow parent's sidechain neither heartbeats
    /// nor binds it. Read once per sidechain tail (the marker is the parent's
    /// FIRST record, written long before any subagent starts); an unreadable
    /// parent reads as not-workflow, as the dispatcher reads it.
    owner_is_workflow: bool,
}

impl SidechainTail {
    fn resolve(path: &Path) -> Option<Self> {
        let owner = crate::session::transcript_autobind::sidechain_owner(path)?;
        let owner_is_workflow = path_looks_like_workflow_session(&owner.path);
        Some(Self {
            owner,
            owner_is_workflow,
        })
    }

    /// The parent this sidechain's growth is liveness for, if any.
    fn liveness_owner(&self) -> Option<&crate::session::transcript_autobind::SidechainOwner> {
        (!self.owner_is_workflow).then_some(&self.owner)
    }
}

/// Step 6 of [`tail_session`]: which appended batches the workflow-session
/// re-check judges. Exactly the batches that begin at FILE offset 0 — the
/// file's head — whatever batch of the tail they are and however the tail
/// started: the first batch of a tail from `TailStart::Start`, or from
/// `TailStart::Eof` on an empty file, and the first batch after a truncation,
/// which restarts the cursor at 0. A batch that begins anywhere else is never
/// judged, because a mid-file record says nothing about the file.
///
/// Stateless: an offset-0 batch recurs only after a truncation, because the
/// cursor otherwise only grows and an empty batch is never delivered, so the
/// offset rule needs no judged-once latch and no truncation re-arm. The
/// struct, `judge`'s `&mut self` and its unread `truncated` are a mutation
/// seam (a latch, a re-arm or a start-keyed rule drops in without touching a
/// call site), and carry no state today.
#[derive(Debug, Default)]
struct HeadWorkflowCheck {}

impl HeadWorkflowCheck {
    /// `true` = tear the tail down: `bytes`, one appended batch beginning at
    /// FILE offset `file_start`, is the file's head, and its first five lines
    /// carry the workflow marker ([`is_workflow_session_marker`] reads only
    /// those). `truncated` (the file shrank and the cursor restarted at 0
    /// before this batch) needs no handling of its own: such a batch begins
    /// at offset 0, so it is judged.
    fn judge(&mut self, file_start: u64, bytes: &str, truncated: bool) -> bool {
        if file_start != 0 {
            return false;
        }
        is_workflow_session_marker(bytes)
    }
}

/// Cheap sniff for `is_workflow_session` without re-loading via
/// `list_sessions`. Reads up to the first 5 lines of the file and returns true
/// only when they carry the workflow marker. A file that cannot be opened yet
/// (common immediately after `Create`, before the writer has flushed) reads as
/// NOT a workflow session, and both callers depend on that:
///
/// - the dispatcher then schedules the tail, and the in-task re-check (step 6
///   of [`tail_session`]) tears it down if the marker shows up in the batch
///   that begins at offset 0;
/// - [`SidechainTail::resolve`] reads the PARENT through this function, so an
///   unreadable parent must not read as workflow: if it did, a parent that was
///   briefly unreadable at a sidechain's tail start would stop that sidechain
///   heartbeating it for the whole tail.
fn path_looks_like_workflow_session(path: &Path) -> bool {
    use std::io::{BufRead, BufReader};
    let f = match std::fs::File::open(path) {
        Ok(f) => f,
        // File not yet readable → treat as not-workflow; the in-task re-check
        // tears down if the marker shows up in the batch that begins at
        // offset 0.
        Err(_) => return false,
    };
    let reader = BufReader::new(f);
    let mut buf = String::with_capacity(2048);
    for (i, line) in reader.lines().enumerate() {
        if i >= 5 {
            break;
        }
        if let Ok(l) = line {
            buf.push_str(&l);
            buf.push('\n');
        }
    }
    is_workflow_session_marker(&buf)
}

/// Spawn the per-session tail task. A `Live` entry is left alone (already
/// tailed). A `Parked` entry is replaced by a fresh `Live` one whose tail
/// starts at the parked cursor — `requested` is ignored for it, because the
/// cursor is the only start that neither re-reads nor skips the append that
/// revived the tail.
#[allow(clippy::too_many_arguments)]
async fn schedule_tail(
    tasks: &SharedRegistry,
    session_id: String,
    path: PathBuf,
    pg: Arc<crate::database::pg::PgDb>,
    app_handle: tauri::AppHandle,
    registrar: Option<Arc<AiCoordRegistrar>>,
    tailer: Option<Arc<SessionTranscriptTailer>>,
    requested: TailStart,
    cfg: TailConfig,
    revive_tx: mpsc::Sender<Event>,
) {
    let mut map = tasks.lock().await;
    let start = match map.get(&session_id) {
        Some(TailEntry::Live(_)) => return, // Already tailed.
        Some(TailEntry::Parked {
            cursor,
            path: parked_path,
            ..
        }) => {
            if parked_path != &path {
                // Same session id, different file (a moved transcript): the
                // parked cursor is meaningless for the new path, so start
                // from its end as a never-seen file would. Reached from the
                // dispatcher's `Revive` arm, which runs no head sniff, this
                // path's head is judged by no one (see that arm's comment).
                debug!(
                    "transcript_watcher: parked tail for {} was at {} but the revive names {}; starting at EOF",
                    session_id,
                    parked_path.display(),
                    path.display()
                );
                TailStart::Eof
            } else {
                TailStart::At(*cursor)
            }
        }
        None => requested,
    };
    let wake = Arc::new(Notify::new());
    let cancel = Arc::new(Notify::new());
    let task_id = NEXT_TASK_ID.fetch_add(1, Ordering::Relaxed);
    map.insert_live(
        session_id.clone(),
        TailHandle {
            wake: wake.clone(),
            cancel: cancel.clone(),
            id: task_id,
        },
    );
    drop(map);

    let tasks_for_exit = tasks.clone();
    let path_for_park = path.clone();

    tauri::async_runtime::spawn(async move {
        TAILS_STARTED_SINCE_BOOT.fetch_add(1, Ordering::Relaxed);
        // Armed until the exit below settles the entry: a panic inside
        // `tail_session` unwinds past the settle and would otherwise leave a
        // `Live` handle whose `wake` nobody polls — every later `Modify`
        // notified into the void and the file never tailed again until a
        // `Remove`.
        let mut settle_guard = SettleGuard {
            tasks: tasks_for_exit.clone(),
            session_id: session_id.clone(),
            task_id,
            armed: true,
        };
        let result = tail_session(
            session_id.clone(),
            path,
            pg,
            app_handle,
            registrar,
            tailer,
            wake,
            cancel,
            start,
            cfg,
        )
        .await;
        settle_guard.armed = false;
        // Settle the registry entry THIS task owns. An idle exit parks the
        // cursor in place of the handle so the next `Modify` revives from it;
        // every other exit removes the entry so a reschedule works. Both are
        // gated on the entry still being this task's — a `Remove` that raced
        // the exit already dropped it, and a re-`Create` after that is a
        // newer task's entry.
        let mut map = tasks_for_exit.lock().await;
        match result {
            Ok(TailExit::Idle { cursor, seen_len }) => {
                let parked = map.park_if_current(
                    &session_id,
                    task_id,
                    path_for_park.clone(),
                    cursor,
                    Instant::now(),
                );
                // A `Modify` that landed between the idle check and this
                // park notified a `wake` nobody will poll again. The write
                // always precedes its event, and the dispatcher's
                // `notify_one` runs under this same lock, so a length read
                // HERE sees every append that lost permit stood for. If the
                // file is not exactly at the parked cursor, do not leave it
                // parked: feed a synthetic `Modify` back through the
                // dispatcher, whose `Revive` arm restarts the tail at this
                // cursor. (A recursive `schedule_tail` from inside its own
                // spawned task is an infinitely-sized future; the channel is
                // the seam that already exists.) The comparison is against
                // the length the tail LAST SAW, not the cursor: a file ending
                // in an unterminated fragment parks with its cursor before
                // the fragment on purpose, and comparing to the cursor would
                // revive it once per idle timeout forever.
                if parked {
                    let on_disk = std::fs::metadata(&path_for_park).map(|m| m.len()).ok();
                    if revive_after_park(seen_len, on_disk) {
                        debug!(
                            "transcript_watcher: {} parked at {} having last seen {} bytes but the file is {} bytes — reviving",
                            session_id,
                            cursor,
                            seen_len,
                            on_disk.unwrap_or(0)
                        );
                        let ev = Event::new(EventKind::Modify(notify::event::ModifyKind::Any))
                            .add_path(path_for_park);
                        if revive_tx.try_send(ev).is_err() {
                            warn!(
                                "transcript_watcher: revive of {} was not queued (dispatcher channel full or closed); the next Modify will pick it up from offset {}",
                                session_id, cursor
                            );
                        }
                    }
                }
            }
            Ok(TailExit::Cancelled) | Ok(TailExit::WorkflowTornDown) => {
                map.remove_if_current(&session_id, task_id);
            }
            Err(e) => {
                warn!(
                    "transcript_watcher: tail task for {} exited with error: {}",
                    session_id, e
                );
                map.remove_if_current(&session_id, task_id);
            }
        }
    });
}

/// Whether a tail that just parked must be revived immediately because the
/// file moved between its last observation and the park (a `Modify` whose
/// wake permit nobody will poll again). PURE, so the fragment case is pinned
/// in a test: `on_disk` is compared with the length the tail LAST SAW, never
/// with its cursor, because a file ending in an unterminated line parks with
/// its cursor before the fragment on purpose and must then stay parked.
/// An unreadable length is UNKNOWN and revives nothing — the next real
/// `Modify` (or the metadata-error park on the revived tail) covers it.
/// It is `!=` rather than `>` on purpose: a rewrite while parking (shorter
/// file) must be caught too. A shrink to between the cursor and `seen_len`
/// (a writer rewriting its own partial last line) therefore costs at most ONE
/// revive — the revived reader re-seeds `seen_len` from the on-disk length on
/// its first tick and the next park matches — so this is not a loop.
fn revive_after_park(seen_len: u64, on_disk: Option<u64>) -> bool {
    on_disk.is_some_and(|len| len != seen_len)
}

/// Removes a tail's registry entry if its task unwinds past the normal
/// settle in the exit closure of `schedule_tail`. Disarmed on every non-panic
/// exit; `Drop` cannot await, so it hands the removal to a fresh task.
struct SettleGuard {
    tasks: SharedRegistry,
    session_id: String,
    task_id: u64,
    armed: bool,
}

impl Drop for SettleGuard {
    fn drop(&mut self) {
        // Every task end counts, panic or not, so `tailsStartedSinceBoot -
        // tailsEndedSinceBoot` stays the number of tasks actually alive.
        TAILS_ENDED_SINCE_BOOT.fetch_add(1, Ordering::Relaxed);
        if !self.armed {
            return;
        }
        let tasks = self.tasks.clone();
        let session_id = std::mem::take(&mut self.session_id);
        let task_id = self.task_id;
        if std::thread::panicking() {
            warn!(
                "transcript_watcher: tail task for {} unwound without settling; dropping its registry entry",
                session_id
            );
        } else {
            // The future was dropped, not unwound: runtime shutdown. The
            // spawn below is then dropped by the shutting-down runtime,
            // which is fine — nothing is left to revive.
            debug!(
                "transcript_watcher: tail task for {} dropped before settling (runtime shutdown)",
                session_id
            );
        }
        tauri::async_runtime::spawn(async move {
            tasks.lock().await.remove_if_current(&session_id, task_id);
        });
    }
}

/// The byte-cursor half of a tail: the wake/tick/cancel wait, the metadata
/// poll with its error streak, the truncation reset, the read of appended
/// complete lines, and the idle detection. Factored out of [`tail_session`]
/// so the idle exit and the cursor-preserving revive are pinned on temp
/// files without a `PgDb` or an `AppHandle`; `tail_session` owns everything
/// that consumes the lines.
struct TailReader {
    session_id: String,
    path: PathBuf,
    file: tokio::fs::File,
    cursor: u64,
    wake: Arc<Notify>,
    cancel: Arc<Notify>,
    /// Zero = never park.
    idle_timeout: Duration,
    /// Reset on every wake and on every byte GROWTH — `len` rising past
    /// `last_seen_len`, or complete lines actually consumed. NOT on "bytes past
    /// the cursor": a file whose tail is an unterminated line has bytes past
    /// the cursor on every poll forever, and resetting on that would keep such
    /// a file (a session killed mid-write — exactly the dead file this park
    /// exists for) at the 1 s base tick and never parked.
    last_activity: Instant,
    /// The largest length the last poll saw; growth is measured against it.
    last_seen_len: u64,
    metadata_err_streak: u32,
    /// The file shrank since the last delivered step; carried until the next
    /// `Appended` so the consumer can reset its per-file prefix state.
    truncated_pending: bool,
}

impl TailReader {
    async fn open(
        session_id: String,
        path: PathBuf,
        wake: Arc<Notify>,
        cancel: Arc<Notify>,
        start: TailStart,
        idle_timeout: Duration,
    ) -> Result<Self, TailError> {
        let file = tokio::fs::File::open(&path).await?;
        let cursor = match start {
            TailStart::Start => 0,
            TailStart::Eof => file.metadata().await.map(|m| m.len()).unwrap_or(0),
            // A cursor past the current length (the file was rewritten while
            // parked) is caught by the truncation check on the first step.
            TailStart::At(cursor) => cursor,
        };
        Ok(Self {
            session_id,
            path,
            file,
            last_seen_len: cursor,
            cursor,
            wake,
            cancel,
            idle_timeout,
            last_activity: Instant::now(),
            metadata_err_streak: 0,
            truncated_pending: false,
        })
    }

    fn cursor(&self) -> u64 {
        self.cursor
    }

    /// `Some(Idle)` once `idle_timeout` (non-zero) has elapsed since the last
    /// activity.
    fn idle_exit(&self, now: Instant) -> Option<TailExit> {
        if self.idle_timeout.is_zero() {
            return None;
        }
        if now.saturating_duration_since(self.last_activity) >= self.idle_timeout {
            Some(TailExit::Idle {
                cursor: self.cursor,
                seen_len: self.last_seen_len,
            })
        } else {
            None
        }
    }

    /// How long to sleep before the next fallback poll: the backoff ladder,
    /// capped so the idle timeout is observed on time rather than up to one
    /// slow tick late.
    fn next_sleep(&self, now: Instant) -> Duration {
        let idle_for = now.saturating_duration_since(self.last_activity);
        let tick = next_fallback_tick(idle_for, random_jitter());
        if self.idle_timeout.is_zero() {
            tick
        } else {
            tick.min(self.idle_timeout.saturating_sub(idle_for))
        }
    }

    /// Wait for the next wake / tick / cancel and deliver what it produced.
    /// Loops internally over ticks that find nothing appended.
    async fn next_step(&mut self) -> Result<TailStep, TailError> {
        loop {
            // ── 2. Idle check, then wait for wake or fallback tick or cancel ──
            let now = Instant::now();
            if let Some(exit) = self.idle_exit(now) {
                debug!(
                    "transcript_watcher: tail idle for {}s, parking {} at offset {}",
                    self.idle_timeout.as_secs(),
                    self.session_id,
                    self.cursor
                );
                return Ok(TailStep::Exit(exit));
            }
            let sleep_for = self.next_sleep(now);
            tokio::select! {
                _ = self.cancel.notified() => {
                    debug!("transcript_watcher: tail cancelled for {}", self.session_id);
                    return Ok(TailStep::Exit(TailExit::Cancelled));
                }
                _ = self.wake.notified() => {
                    self.last_activity = Instant::now();
                }
                _ = tokio::time::sleep(sleep_for) => {}
            }

            // ── 3. Detect rotation/truncation ─────────────────────────────
            let len = match tokio::fs::metadata(&self.path).await {
                Ok(m) => {
                    self.metadata_err_streak = 0;
                    m.len()
                }
                Err(e) => {
                    self.metadata_err_streak += 1;
                    if self.metadata_err_streak >= METADATA_ERROR_PARK_STREAK {
                        debug!(
                            "transcript_watcher: metadata for {} failed {} times in a row ({}), parking at offset {}",
                            self.session_id, self.metadata_err_streak, e, self.cursor
                        );
                        return Ok(TailStep::Exit(TailExit::Idle {
                            cursor: self.cursor,
                            seen_len: self.last_seen_len,
                        }));
                    }
                    continue; // Transient — retry on next tick.
                }
            };
            if len < self.cursor {
                debug!(
                    "transcript_watcher: detected truncation for {} (was {} bytes, now {})",
                    self.session_id, self.cursor, len
                );
                self.cursor = 0;
                self.last_seen_len = 0;
                // Re-open to reset any internal seek state.
                self.file = tokio::fs::File::open(&self.path).await?;
                self.truncated_pending = true;
            }
            if len > self.last_seen_len {
                // Real growth. A poll that finds the same unterminated
                // fragment it found last time is NOT activity.
                self.last_activity = Instant::now();
                self.last_seen_len = len;
            }
            if len == self.cursor {
                continue;
            }

            // ── 4. Read appended bytes line-by-line ───────────────────────
            if let Err(e) = self.file.seek(std::io::SeekFrom::Start(self.cursor)).await {
                warn!(
                    "transcript_watcher: seek failed for {}: {}",
                    self.session_id, e
                );
                // Re-open and retry next tick.
                self.file = tokio::fs::File::open(&self.path).await?;
                continue;
            }
            // The batch's FILE offset: where this read starts, after any
            // truncation reset above.
            let file_start = self.cursor;
            let mut reader = BufReader::new(&mut self.file);
            let mut bytes = String::new();
            let mut bytes_read: u64 = 0;
            let mut line = String::new();
            loop {
                line.clear();
                let n = match reader.read_line(&mut line).await {
                    Ok(n) => n,
                    Err(e) => {
                        warn!(
                            "transcript_watcher: read_line failed for {}: {}",
                            self.session_id, e
                        );
                        break;
                    }
                };
                if n == 0 {
                    break; // EOF
                }
                // Only fully-terminated lines count — partial trailing reads
                // are NOT added to `bytes_read`, so we re-read them on the
                // next pass once the writer flushes the trailing newline.
                if !line.ends_with('\n') {
                    break;
                }
                bytes_read += n as u64;
                bytes.push_str(&line);
            }
            self.cursor += bytes_read;
            if bytes_read > 0 {
                self.last_activity = Instant::now();
            }
            if bytes.is_empty() {
                continue; // Only a partial line so far.
            }
            let truncated = std::mem::take(&mut self.truncated_pending);
            return Ok(TailStep::Appended {
                bytes,
                truncated,
                file_start,
            });
        }
    }
}

/// Per-session tail loop. Reads new bytes on each wake, parses lines into
/// `TouchedFile`s, persists via `pg.record_file_touched`, and triggers a
/// debounced commit-state emit on landed rows. Returns how it ended — the
/// caller parks the cursor on [`TailExit::Idle`].
#[allow(clippy::too_many_arguments)]
async fn tail_session(
    session_id: String,
    path: PathBuf,
    pg: Arc<crate::database::pg::PgDb>,
    app_handle: tauri::AppHandle,
    registrar: Option<Arc<AiCoordRegistrar>>,
    tailer: Option<Arc<SessionTranscriptTailer>>,
    wake: Arc<Notify>,
    cancel: Arc<Notify>,
    start: TailStart,
    cfg: TailConfig,
) -> Result<TailExit, TailError> {
    // ── 1. Open file, establish initial cursor ────────────────────────────
    let mut reader = TailReader::open(
        session_id.clone(),
        path.clone(),
        wake,
        cancel,
        start,
        cfg.idle_timeout,
    )
    .await?;

    // Which batches step 6's workflow-session re-check judges.
    let mut head_check = HeadWorkflowCheck::default();

    // ── First slash command (run ledger, plan
    // `2026-10-23-session-duration-by-work-type-and-per-device-session-load`
    // D3) ────────────────────────────────────────────────────────────────────
    //
    // The session's first operator prompt, when it is a `<command-name>/x`
    // block, names its work type (`/vet-imp`, `/implement-phase`, …). Only a
    // tail that reads the file FROM ITS START can know which prompt was first,
    // so a tail opened mid-file (a pre-existing transcript after a runner
    // restart) never decides. Decided once per tail; the store keeps the first
    // value it is given (set-once), so a re-opened tail cannot change it.
    let mut first_command_decided = reader.cursor() != 0;

    // ── Interactive-agent log emitter (Phase 2) ───────────────────────────────
    //
    // Stream this PTY CLI session's assistant text + tool_use activity to
    // coord's `agent_logs` ingest so it appears on `/admin/coord/agents`. The
    // emitter is keyed on the transcript's own session UUID (the `.jsonl`
    // stem); coord's Phase-1a fallback resolves the tenant from the `device_id`
    // the emitter stamps, so there is NO separate `coord.sessions` registration
    // step here. `start()` is a strict no-op (returns `None`, spawns nothing)
    // when the gate `QONTINUI_AGENT_LOGS_FROM_SESSIONS` is set OFF (it defaults
    // ON), the `device_id` is unreadable, or `session_id` isn't a UUID. Held
    // for the tail's lifetime; the handle owns no thread — its lines sit in
    // the shared emitter service's per-agent queue, which is flushed on the
    // next tick and removed once empty, so dropping the handle at function
    // exit leaves nothing behind.
    //
    // We emit NEITHER a `session_started` NOR a `session_closed` milestone here:
    // a single real CLI session produces MANY `tail_session` invocations (file
    // rotation/truncation re-opens the cursor, the discovery loop reschedules a
    // torn-down tail on the next `Modify`, a runner restart re-discovers every
    // live transcript), so neither a tail start nor a tail teardown is a
    // reliable session-lifecycle signal — emitting `started()` per tail floods
    // `coord.agent_logs` with duplicate `session_started` rows (~one per tail
    // re-spawn). The per-line `assistant` / `tool_use` emits below ARE the
    // activity signal, and they are inherently de-duplicated by the byte cursor
    // (only lines past `cursor` emit), so re-invocation never double-counts
    // content. The once-per-session `session_started` milestone belongs to the
    // UI-interactive spawn path (`session.rs`), which fires exactly once per
    // genuine `ClaudeSession::spawn`.
    let agent_log_emitter = uuid::Uuid::parse_str(&session_id)
        .ok()
        .and_then(AgentLogEmitter::start);

    // ── Sensitive-action notifier (plan
    // `2026-09-18-notifications-are-agent-actions-and-alerts-are-agent-work`,
    // Phase 9) ─────────────────────────────────────────────────────────────
    //
    // The pending map that pairs a Bash `tool_use` (force-push, ref delete,
    // release, publish) with its `tool_result`, which lands in a LATER `user`
    // record. Owned by this tail — one per transcript, lock-free, bounded
    // (256 entries, 10-minute expiry) — and dropped with it. The gate is read
    // once per tail rather than per line.
    let notify_actions = registrar.is_some() && super::commit_report::action_notify_enabled();
    let mut action_tracker = super::commit_report::SensitiveActionTracker::new();
    let action_lane = super::commit_report::agent_notification_lane(&session_id);

    // ── Bind this transcript to a coord session (unfinished-resume Phase 1) ──
    //
    // Every transcript the watcher tails is bound by its file-named id, not
    // only the ones the `claude --resume` sniffer happened to see. Done at
    // tail start so an idle, closed session is bound too; throttled and
    // best-effort, it never fails the tail. Retried below when an append finds
    // the session still unbound.
    if let Some(t) = tailer.as_ref() {
        crate::session::transcript_autobind::spawn_ensure_bound(t, &path);
    }
    // A subagent sidechain's parent, resolved once for the tail's lifetime.
    let sidechain = SidechainTail::resolve(&path);

    debug!(
        "transcript_watcher: tail started for {} at offset {} ({})",
        session_id,
        reader.cursor(),
        path.display()
    );

    loop {
        // ── 2–4. Wait, poll, read appended complete lines ─────────────────
        let (bytes, truncated, file_start) = match reader.next_step().await? {
            TailStep::Exit(exit) => return Ok(exit),
            TailStep::Appended {
                bytes,
                truncated,
                file_start,
            } => (bytes, truncated, file_start),
        };
        let mut rows_landed = 0usize;
        // Session-repository Phase 2: the tailer gets the whole batch this
        // wake consumed (`bytes`) — ONE outbox append, one durable offset
        // reservation per wake instead of one per line.
        for line in bytes.split_inclusive('\n') {
            if !first_command_decided {
                match first_command_of_line(line) {
                    FirstCommandObservation::NotAPrompt => {}
                    FirstCommandObservation::NotACommand => first_command_decided = true,
                    FirstCommandObservation::Command(raw) => {
                        first_command_decided = true;
                        use tauri::Manager;
                        if let Some(store) = app_handle.try_state::<
                            Arc<crate::session::session_lifecycle_store::SessionLifecycleStore>,
                        >() {
                            // Validates (`^[a-z0-9:_-]{1,64}$`), drops anything
                            // else, and mirrors a `merge` on a counted run.
                            store.note_first_command(&session_id, &raw);
                        }
                    }
                }
            }

            match parse_line_for_touched_files(&session_id, line) {
                Ok(touched) => {
                    for tf in touched {
                        match pg
                            .record_file_touched(&session_id, &tf.file_path, None)
                            .await
                        {
                            Ok(()) => rows_landed += 1,
                            Err(e) => warn!(
                                "transcript_watcher: record_file_touched({}, {}) failed: {}",
                                session_id, tf.file_path, e
                            ),
                        }
                    }
                }
                Err(e) => {
                    debug!(
                        "transcript_watcher: malformed JSON line in {}: {}",
                        session_id, e
                    );
                }
            }

            // ── Review-note confirmation ───────────────────────────────────
            //
            // An operator prompt carrying a `[review <8-hex>]` marker is the
            // evidence that a review send ARRIVED: its notes move `submitted →
            // confirmed`. Per line, so a tail parked on idle and revived on the
            // next write sees the same lines a continuous one would. A no-op
            // (one substring test) for every line without the marker.
            crate::mcp::session_review::observe_transcript_line(&app_handle, pg.as_ref(), line)
                .await;

            // ── Commit ↔ session lineage push-report (Population path 2) ──
            //
            // Detect `git push` Bash tool_use blocks on this line and, for
            // each, resolve repo/branch/SHAs and enqueue a coord outbox
            // report. Best-effort; skipped entirely when no registrar
            // (outbox) is wired.
            //
            // This used to be one `spawn_blocking` per observation — an
            // UNBOUNDED fan-out onto the shared blocking pool, bounded only
            // by the transcript's line rate. `dispatch_push_observation`
            // replaces it with a bounded queue drained by one private worker
            // thread (see `commit_report`'s "Bounded fan-out" section): the
            // dispatch is non-blocking, the pool is never touched, and a
            // pathological git can cost at most that one thread.
            if let Some(reg) = registrar.as_ref() {
                let pushes = super::commit_report::parse_line_for_pushes(line);
                for obs in pushes {
                    super::commit_report::dispatch_push_observation(obs, reg.clone());
                }

                // Sensitive agent actions (Phase 9): a `tool_use` line parks
                // its classification; the `tool_result` line that proves it
                // succeeded releases it here. The tracker is pure — repo
                // lookup (git) and the outbox write happen on the same
                // bounded worker the push report uses.
                if notify_actions {
                    for detected in action_tracker.observe_line(line, Instant::now()) {
                        // Refusals are WARNed inside, as lost notifications.
                        super::commit_report::dispatch_detected_tool_use(
                            detected,
                            action_lane,
                            reg.clone(),
                        );
                    }
                }
            }

            // ── Interactive-agent log emit (Phase 2) ──────────────────────
            //
            // Stream assistant text + tool_use observations from this
            // transcript line to coord. Pushing is a non-blocking channel
            // send (safe from async); the gate/device-id check already
            // happened in `start()`, so this is a strict no-op when off.
            if let Some(em) = agent_log_emitter.as_ref() {
                for obs in parse_line_for_agent_log(line) {
                    match obs {
                        AgentLogObs::Assistant { text } => {
                            em.emit("info", "assistant", Some(json!({ "text": text })));
                        }
                        AgentLogObs::ToolUse { tool, input } => {
                            let mut payload = json!({ "tool": tool });
                            if let Some(input) = input {
                                payload["input"] = json!(input);
                            }
                            em.emit("info", "tool_use", Some(payload));
                        }
                    }
                }
            }
        }

        // ── 5. Trigger commit-state emit if rows landed ───────────────────
        if rows_landed > 0 {
            crate::mcp::ai_session::emit_commit_state_for_session(
                app_handle.clone(),
                session_id.clone(),
            );
        }

        // ── 6–7. Workflow re-check, then the session-repository tail ──────
        if let Some(exit) = settle_batch(
            &mut head_check,
            tailer.as_ref(),
            &session_id,
            &path,
            sidechain.as_ref(),
            file_start,
            &bytes,
            truncated,
        )
        .await
        {
            return Ok(exit);
        }
    }
}

/// Steps 6 and 7 of [`tail_session`] for one appended batch of `path` (keyed
/// `session_id`, starting at FILE offset `file_start`): the workflow-session
/// re-check, then the hand-off to the session tailer. `Some(exit)` = the tail
/// returns it. ONE function because the ORDER is the contract — a batch the
/// re-check tears down never reaches the tailer, and a batch it keeps always
/// does — so a test drives both steps together, on a batch a real
/// [`TailReader`] read, without the `AppHandle` / `PgDb` the rest of the loop
/// needs.
#[allow(clippy::too_many_arguments)]
async fn settle_batch(
    check: &mut HeadWorkflowCheck,
    tailer: Option<&Arc<SessionTranscriptTailer>>,
    session_id: &str,
    path: &Path,
    sidechain: Option<&SidechainTail>,
    file_start: u64,
    bytes: &str,
    truncated: bool,
) -> Option<TailExit> {
    // ── 6. Workflow-session re-check of the file's head ───────────────────
    //
    // Creation-time discovery may race the writer: the file existed at
    // `Create` but the `queue-operation` marker hadn't landed yet, and the
    // tail started at offset 0. So a batch that begins at FILE offset 0 — the
    // file's head — is judged here: if its first lines carry the marker, this
    // is a workflow session; log and tear down. A batch that begins anywhere
    // else is never judged. A mid-file record says nothing about the file: an
    // interactive transcript appends `queue-operation` records mid-file (an
    // `enqueue`, later a `remove` or `dequeue`) for queued prompts and task
    // notifications. And a tail that opens mid-file (revived at its parked
    // cursor, or started at EOF) had the head judged from offset 0 by
    // whatever scheduled it — except `schedule_tail`'s moved-path arm, a
    // revive onto a different path for the same session id, which opens at
    // EOF with no sniff, so that path's head is judged by no one (the plan's
    // Risks; see the dispatcher's `Revive` arm).
    if check.judge(file_start, bytes, truncated) {
        info!(
            "transcript_watcher: tearing down tail for workflow session {} (detected post-creation)",
            session_id
        );
        return Some(TailExit::WorkflowTornDown);
    }

    // ── 7. Session-repository transcript tail (Phase 2) ───────────────────
    //
    // Deliberately AFTER the workflow re-check above: a workflow session
    // discovered post-creation returns without ever handing bytes to the
    // tailer, so the runner's own workflow transcripts keep exactly one
    // emitter (the executor's `emit_block` call sites) rather
    // than gaining a second, differently-chunked one here.
    //
    // The session id is the JSONL stem — the pane's
    // `claude_code_session_id`, which is exactly the key the registrar's
    // R4 index resolves for the `terminal_claude` plane. Best-effort and
    // synchronous: the tailer's whole write path is a bounded local append
    // that swallows its own errors, so it cannot fail or stall this loop.
    //
    // The batch's FILE offset rides along, so the tailer can place it against
    // the session's file mark and never re-emit bytes a
    // `POST /sessions/transcript-bind` replay already carried.
    //
    // This async loop never blocks on the tailer's locks and never waits for
    // another session's write: `SessionTranscriptTailer::hand_batch` writes
    // inline in the common case (nothing in the way, batch at the mark) and
    // otherwise lets the batch wait for one of the runner's few transcript
    // writers, in file order.
    if let Some(t) = tailer {
        hand_batch_to_tailer(t, session_id, path, sidechain, file_start, bytes, truncated).await;
    }
    None
}

/// Step 7 of [`tail_session`], run by [`settle_batch`]: hand one appended
/// batch of `path` (keyed `session_id`, starting at FILE offset `file_start`)
/// to the session tailer, then the emit / withhold two-step. For a session transcript that is the
/// bind retry and `admit` (liveness heartbeat + Gate 1 + coverage). For a
/// subagent `sidechain` it is the PARENT's bind retry and liveness note, then
/// `admit_sidechain` under the sidechain's own key. Its own function so the
/// per-batch handoff `tail_session` performs can be driven by a test without
/// the `AppHandle` / `PgDb` the rest of the loop needs.
///
/// The batch's token usage is counted at the very end, and a read it needs is not
/// waited for ([`count_usage`]): neither this batch's heartbeat and emit nor those
/// of the next ones may wait for a long read.
async fn hand_batch_to_tailer(
    t: &Arc<SessionTranscriptTailer>,
    session_id: &str,
    path: &Path,
    sidechain: Option<&SidechainTail>,
    file_start: u64,
    bytes: &str,
    truncated: bool,
) {
    hand_batch_reading_through(
        &HISTORY_READS,
        t,
        session_id,
        path,
        sidechain,
        file_start,
        bytes,
        truncated,
    )
    .await;
}

/// [`hand_batch_to_tailer`] with the [`HistoryReads`] given, so a test can hold
/// the permits without holding up every other test of the process.
#[allow(clippy::too_many_arguments)]
async fn hand_batch_reading_through(
    history: &'static HistoryReads,
    t: &Arc<SessionTranscriptTailer>,
    session_id: &str,
    path: &Path,
    sidechain: Option<&SidechainTail>,
    file_start: u64,
    bytes: &str,
    truncated: bool,
) {
    use crate::session::session_transcript_tailer::{Admit, WatcherBatch};
    if crate::window_thread::fault("p5-03") {
        count_usage(t, history, session_id, path, file_start, bytes).await;
    }
    let verdict = match sidechain {
        None => {
            // An append found the session unbound (coord was unreachable at
            // tail start, or the throttle window had not elapsed): retry the
            // bind, which is a cheap no-op inside its throttle window.
            if !t.is_bound(session_id) {
                crate::session::transcript_autobind::spawn_ensure_bound(t, path);
            }
            t.admit(session_id, bytes.len(), t.transcript_sync_open(session_id))
        }
        Some(sc) => {
            // A subagent sidechain (`<sid>/subagents/<name>.jsonl`) is keyed
            // by `<name>`, which nothing binds: its growth is liveness for the
            // PARENT session, heartbeated under the parent's key and throttle
            // slot, with no bytes emitted there (plan
            // `2026-11-23-coord-closes-a-session-parked-on-background-subagents-and-the-heartbeat-d2-veto-fires-its-net`
            // Phase 2). A parent whose own `.jsonl` is quiet gets no bind
            // retry of its own, so an unbound parent's bind is retried here —
            // for the PARENT's path, under the same per-session attempt
            // throttle. A workflow parent gets neither ([`SidechainTail`]).
            if let Some(owner) = sc.liveness_owner() {
                if !bytes.is_empty() {
                    if !t.is_bound(&owner.key) {
                        crate::session::transcript_autobind::spawn_ensure_bound(t, &owner.path);
                    }
                    t.note_sidechain_activity(&owner.key, bytes.len());
                }
            }
            t.admit_sidechain(session_id, bytes.len(), t.transcript_sync_open(session_id))
        }
    };
    // Neither is waited for. A batch whose consent was withheld (Gate 1 off) is
    // handed over too: a tracked session's mark moves past it, so no later gap
    // fill sends bytes written while sync was off.
    match verdict {
        Admit::Emit => t.hand_batch(
            session_id,
            WatcherBatch::emit(path, file_start, bytes, truncated),
        ),
        Admit::Withheld => t.hand_batch(
            session_id,
            WatcherBatch::withhold(session_id, path, file_start, bytes.len()),
        ),
        Admit::Drop => {}
    }
    // Last: nothing above may wait for it.
    if !crate::window_thread::fault("p5-03") {
        count_usage(t, history, session_id, path, file_start, bytes).await;
    }
}

/// How many usage-history reads run at once in the whole runner. After a
/// restart the first write of every session asks for one. Not 1: a session with
/// a long history would hold up the totals of all others.
const HISTORY_READERS: usize = 4;

/// The batches whose usage cannot be counted without reading history.
struct HistoryReads {
    permits: Semaphore,
    /// Per session with such a batch: the batches that wait. An entry means one
    /// [`read_history`] task runs for it, and that task removes it. A session's
    /// main transcript and its subagents' are separate tails, and the first batch
    /// of any of them reads the history of ALL: two tasks would read it side by
    /// side.
    sessions: std::sync::Mutex<BTreeMap<String, Vec<UncountedBatch>>>,
}

struct UncountedBatch {
    session_id: String,
    path: PathBuf,
    file_start: u64,
    bytes: String,
}

static HISTORY_READS: HistoryReads = HistoryReads::new();

impl HistoryReads {
    const fn new() -> Self {
        Self {
            permits: Semaphore::const_new(HISTORY_READERS),
            sessions: std::sync::Mutex::new(BTreeMap::new()),
        }
    }

    fn sessions(&self) -> std::sync::MutexGuard<'_, BTreeMap<String, Vec<UncountedBatch>>> {
        self.sessions
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Let `batch` wait; `true` when the caller has to start the session's
    /// [`read_history`].
    ///
    /// A batch that follows one of its file that still waits takes its place: the
    /// read covers everything between the usage cursor and the batch, and the
    /// older bytes are in the file. So a session keeps one batch per file in
    /// memory however long it waits. A batch that starts BEFORE the waiting one
    /// (the file was rewritten) replaces nothing.
    ///
    /// One exception is accepted: a file that was rewritten AND grew past the
    /// waiting batch before the read. The new batch starts higher, so it takes the
    /// place of a batch of the old content. That batch's usage is then not
    /// counted: its bytes are in no file any more, and the read finds the new ones.
    fn park(&self, owner: &str, batch: UncountedBatch) -> bool {
        let mut sessions = self.sessions();
        let Some(waiting) = sessions.get_mut(owner) else {
            sessions.insert(owner.to_string(), vec![batch]);
            return true;
        };
        Self::line_up(waiting, batch);
        false
    }

    fn line_up(waiting: &mut Vec<UncountedBatch>, batch: UncountedBatch) {
        let follows = |older: &UncountedBatch| {
            older.path == batch.path && older.file_start <= batch.file_start
        };
        match waiting.iter().rposition(follows) {
            Some(at) if crate::window_thread::fault("p5-08") => waiting.insert(at + 1, batch),
            Some(at) => waiting[at] = batch,
            None => waiting.push(batch),
        }
    }

    /// Count what needs no read any more: what `count` answers `true` for.
    /// `true`: a batch is left. `false`: the session's entry is gone, in the same
    /// step, so no later batch is missed.
    ///
    /// `count` parses, so it runs without the lock that every session shares. A
    /// batch it panics on is given up, not the session: the usage cursor is
    /// unchanged, and the next batch reads what is missing.
    fn count_what_needs_no_read(
        &self,
        owner: &str,
        count: impl Fn(&UncountedBatch) -> bool,
    ) -> bool {
        loop {
            // The entry stays, so a batch that comes meanwhile starts no second task.
            let mut held = crate::window_thread::fault("p5-27").then(|| self.sessions());
            let entry = match held.as_mut() {
                Some(sessions) => sessions.get_mut(owner).map(std::mem::take),
                None => self.sessions().get_mut(owner).map(std::mem::take),
            };
            let Some(mut left) = entry else {
                return false;
            };
            left.retain(|b| {
                let counted = if crate::window_thread::fault("p5-28") {
                    Ok(count(b))
                } else {
                    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| count(b)))
                };
                if counted.is_err() {
                    warn!(
                        "transcript_watcher: usage count for {} panicked on a batch (the usage \
                         cursor is unchanged; the next batch retries)",
                        owner
                    );
                }
                matches!(counted, Ok(false))
            });
            let mut sessions = held.take().unwrap_or_else(|| self.sessions());
            let waiting = sessions.entry(owner.to_string()).or_default();
            let came = std::mem::replace(waiting, left);
            if came.is_empty() {
                let left = !waiting.is_empty();
                if !left {
                    sessions.remove(owner);
                }
                return left;
            }
            for batch in came {
                Self::line_up(waiting, batch);
            }
        }
    }

    /// The oldest waiting batch. The entry stays: its task still runs.
    fn take(&self, owner: &str) -> Option<UncountedBatch> {
        let mut sessions = self.sessions();
        let waiting = sessions.get_mut(owner)?;
        (!waiting.is_empty()).then(|| waiting.remove(0))
    }
}

/// Count one batch's token usage (plan `2026-10-09-kpi-telemetry-and-dashboards`
/// Phase 1) — for every tailed session, bound or not: binding and consent
/// decide what is SHIPPED, at flush time, not what is counted.
///
/// The steady state applies inline. A first sighting or a gap needs the file's
/// history: that batch is handed to the session's [`read_history`] and NOT
/// awaited. With many sessions waiting for the few permits, a tail that waited
/// for its own read would send its next heartbeat several reads late. Sidechains
/// too: `usage_totals::transcript_owner` maps a `<sid>/subagents/agent-*.jsonl`
/// key back to its parent session, so a subagent's usage lands in the parent's
/// totals and never under its stem.
///
/// What a session that closes meanwhile loses is what it lost when the tail
/// waited: the close never waited for the tail, so the totals it ships are those
/// counted by then.
async fn count_usage(
    t: &Arc<SessionTranscriptTailer>,
    history: &'static HistoryReads,
    session_id: &str,
    path: &Path,
    file_start: u64,
    bytes: &str,
) {
    if t.try_observe_usage(session_id, path, file_start, bytes) {
        return;
    }
    let (mut owner, _) = crate::session::usage_totals::transcript_owner(session_id, path);
    if crate::window_thread::fault("p5-01") {
        owner = session_id.to_string();
    }
    let batch = UncountedBatch {
        session_id: session_id.to_string(),
        path: path.to_path_buf(),
        file_start,
        bytes: bytes.to_string(),
    };
    if history.park(&owner, batch) {
        let reading = read_history(t.clone(), history, owner);
        if crate::window_thread::fault("p5-03") || crate::window_thread::fault("p5-04") {
            reading.await;
        } else {
            tokio::spawn(reading);
        }
    }
}

/// Count the waiting batches of one session until none is left, each read of its
/// history under one of the [`HISTORY_READERS`] permits.
async fn read_history(
    t: Arc<SessionTranscriptTailer>,
    history: &'static HistoryReads,
    owner: String,
) {
    // Asked before each permit: one read covers the history of every file of the
    // session, and a batch with nothing left to read waits for nobody.
    let left = || {
        history.count_what_needs_no_read(&owner, |b| {
            t.try_observe_usage(&b.session_id, &b.path, b.file_start, &b.bytes)
        })
    };
    while crate::window_thread::fault("p5-02") || left() {
        // The semaphore is never closed, so this is always a permit.
        let permit = history.permits.acquire().await;
        if crate::window_thread::fault("p5-02") && !left() {
            return;
        }
        // Only now: the newest batch may have arrived during the wait.
        let Some(b) = history.take(&owner) else {
            continue;
        };
        let t = t.clone();
        let read = spawn_blocking_tracked(move || {
            let _held = permit;
            t.observe_usage(&b.session_id, &b.path, b.file_start, &b.bytes);
        });
        if let Err(e) = read.await {
            warn!(
                "transcript_watcher: usage read for {} failed to run: {} (the usage \
                 cursor is unchanged; the next batch retries)",
                owner, e
            );
        }
    }
}

/// The transcript file startup discovery tails for a session `list_sessions`
/// returned. Goes through the ONE encoder/resolver in
/// [`crate::terminal::transcript`] — a hand-copied encoder here once drifted
/// from it and lost every dotted cwd.
fn startup_transcript_path(config_dir: &Path, project: &str, session_id: &str) -> PathBuf {
    crate::terminal::transcript::session_transcript_path(config_dir, project, session_id)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Startup discovery must reach the SAME file `list_sessions` enumerated,
    /// including for a dotted cwd (`~/.qontinui/…`) — the case the old
    /// hand-copied encoder lost.
    #[test]
    fn startup_lookup_resolves_the_listed_dir_for_a_dotted_cwd() {
        let temp = tempfile::tempdir().unwrap();
        let config_dir = temp.path().join(".claude-erik");
        let project = "/home/u/.qontinui/scratch/.claude-erik/x_y";
        let on_disk = config_dir
            .join("projects")
            .join("-home-u--qontinui-scratch--claude-erik-x-y");
        std::fs::create_dir_all(&on_disk).unwrap();
        std::fs::write(
            on_disk.join("s1.jsonl"),
            r#"{"type":"user","uuid":"u1","timestamp":"2026-01-01T00:00:00Z","message":{"role":"user","content":"hello"}}"#,
        )
        .unwrap();

        let sessions = list_sessions(&config_dir, project).unwrap();
        assert_eq!(
            sessions.len(),
            1,
            "list_sessions must find the dotted-cwd dir"
        );
        let path = startup_transcript_path(&config_dir, project, &sessions[0].session_id);
        assert_eq!(path, on_disk.join("s1.jsonl"));
        assert!(path.exists());
    }

    #[test]
    fn test_path_looks_like_workflow_session_missing_file() {
        // Missing files must not blow up; treat as not-workflow and let the
        // in-task re-check decide later.
        let nope = std::path::Path::new("C:/this/path/does/not/exist.jsonl");
        assert!(!path_looks_like_workflow_session(nope));
    }

    #[test]
    fn test_path_looks_like_workflow_session_detects_marker() {
        let tmp =
            std::env::temp_dir().join(format!("qontinui-tw-test-{}.jsonl", std::process::id()));
        std::fs::write(
            &tmp,
            r#"{"type":"system","subtype":"queue-operation","timestamp":"2026-05-09T00:00:00Z"}
{"type":"user","uuid":"u1","timestamp":"2026-05-09T00:00:01Z","message":{"role":"user","content":"hi"}}
"#,
        )
        .unwrap();
        assert!(path_looks_like_workflow_session(&tmp));
        let _ = std::fs::remove_file(&tmp);
    }

    #[test]
    fn test_path_looks_like_workflow_session_interactive_passes() {
        let tmp = std::env::temp_dir().join(format!(
            "qontinui-tw-test-interactive-{}.jsonl",
            std::process::id()
        ));
        std::fs::write(
            &tmp,
            r#"{"type":"user","uuid":"u1","timestamp":"2026-05-09T00:00:01Z","message":{"role":"user","content":"hi"}}
"#,
        )
        .unwrap();
        assert!(!path_looks_like_workflow_session(&tmp));
        let _ = std::fs::remove_file(&tmp);
    }

    // ── Phase 2: the fallback-tick ladder (pure) ──────────────────────────

    #[test]
    fn next_fallback_tick_is_monotone_across_the_bands() {
        let fresh = next_fallback_tick(Duration::ZERO, 0.0);
        let mid = next_fallback_tick(Duration::from_secs(60), 0.0);
        let slow = next_fallback_tick(Duration::from_secs(3600), 0.0);
        assert_eq!(fresh, Duration::from_secs(1));
        assert_eq!(mid, Duration::from_secs(5));
        assert_eq!(slow, Duration::from_secs(30));
        assert!(fresh < mid && mid < slow);
    }

    #[test]
    fn next_fallback_tick_band_edges() {
        // Just under 30 s idle is still the 1 s base; exactly 30 s steps up.
        assert_eq!(
            next_fallback_tick(Duration::from_secs(30) - Duration::from_millis(1), 0.0),
            Duration::from_secs(1)
        );
        assert_eq!(
            next_fallback_tick(Duration::from_secs(30), 0.0),
            Duration::from_secs(5)
        );
        // Just under 5 min is still 5 s; exactly 5 min steps up.
        assert_eq!(
            next_fallback_tick(Duration::from_secs(300) - Duration::from_millis(1), 0.0),
            Duration::from_secs(5)
        );
        assert_eq!(
            next_fallback_tick(Duration::from_secs(300), 0.0),
            Duration::from_secs(30)
        );
    }

    #[test]
    fn next_fallback_tick_is_bounded_to_the_jitter_band() {
        for (idle_for, base) in [
            (Duration::ZERO, 1.0),
            (Duration::from_secs(60), 5.0),
            (Duration::from_secs(3600), 30.0),
        ] {
            let lo = next_fallback_tick(idle_for, -1.0).as_secs_f64();
            let hi = next_fallback_tick(idle_for, 1.0).as_secs_f64();
            assert!((lo - 0.8 * base).abs() < 1e-9, "lo={lo} base={base}");
            assert!((hi - 1.2 * base).abs() < 1e-9, "hi={hi} base={base}");
            // Every jitter in [-1, 1] lands inside [0.8, 1.2] × base.
            for step in 0..=20 {
                let j = -1.0 + 0.1 * step as f64;
                let t = next_fallback_tick(idle_for, j).as_secs_f64();
                assert!(
                    t >= 0.8 * base - 1e-9 && t <= 1.2 * base + 1e-9,
                    "j={j} t={t}"
                );
            }
        }
    }

    #[test]
    fn next_fallback_tick_clamps_out_of_range_and_non_finite_jitter() {
        let base = Duration::from_secs(1);
        assert_eq!(next_fallback_tick(Duration::ZERO, 7.0), base.mul_f64(1.2));
        assert_eq!(next_fallback_tick(Duration::ZERO, -7.0), base.mul_f64(0.8));
        assert_eq!(next_fallback_tick(Duration::ZERO, f64::NAN), base);
        assert_eq!(next_fallback_tick(Duration::ZERO, f64::INFINITY), base);
    }

    #[test]
    fn random_jitter_is_within_the_unit_band() {
        for _ in 0..1000 {
            let j = random_jitter();
            assert!((-1.0..1.0).contains(&j), "j={j}");
        }
    }

    // ── The cohort-wake detector (pure over an injected clock) ────────────

    #[test]
    fn cohort_detector_reports_once_per_window_with_first_three_ids() {
        let t0 = Instant::now();
        let mut d = CohortWakeDetector::new(3, t0);
        assert_eq!(d.observe("a", t0), None);
        assert_eq!(d.observe("b", t0), None);
        assert_eq!(d.observe("c", t0), None);
        let crossed = d
            .observe("d", t0)
            .expect("fourth wake crosses a threshold of 3");
        assert_eq!(crossed.count, 4);
        assert!(crossed.newly_crossed);
        assert_eq!(crossed.first_ids, vec!["a", "b", "c"]);
        let grown = d.observe("e", t0 + Duration::from_millis(100)).unwrap();
        assert_eq!(grown.count, 5);
        assert!(
            !grown.newly_crossed,
            "the crossing is reported exactly once per window"
        );
        assert_eq!(grown.first_ids, vec!["a", "b", "c"]);
    }

    #[test]
    fn cohort_detector_resets_after_the_window_elapses() {
        let t0 = Instant::now();
        let mut d = CohortWakeDetector::new(2, t0);
        d.observe("a", t0);
        d.observe("b", t0);
        assert!(d.observe("c", t0 + Duration::from_millis(200)).is_some());
        // Past the 250 ms window: a fresh count, no report.
        let later = t0 + Duration::from_millis(600);
        assert_eq!(d.observe("z", later), None);
        assert_eq!(d.observe("y", later), None);
        let again = d.observe("x", later).unwrap();
        assert!(again.newly_crossed);
        assert_eq!(again.first_ids, vec!["z", "y", "x"]);
    }

    #[test]
    fn cohort_detector_never_fires_below_the_shipped_threshold() {
        let t0 = Instant::now();
        let mut d = CohortWakeDetector::new(COHORT_WAKE_THRESHOLD, t0);
        for i in 0..COHORT_WAKE_THRESHOLD {
            assert_eq!(d.observe(&format!("s{i}"), t0), None);
        }
        assert!(d.observe("one-more", t0).unwrap().newly_crossed);
    }

    // ── The registry: Live ↔ Parked transitions, gated on the task id ─────

    fn handle(id: u64) -> TailHandle {
        TailHandle {
            wake: Arc::new(Notify::new()),
            cancel: Arc::new(Notify::new()),
            id,
        }
    }

    fn is_parked_at(entry: Option<&TailEntry>, want: u64) -> bool {
        matches!(entry, Some(TailEntry::Parked { cursor, .. }) if *cursor == want)
    }

    #[test]
    fn registry_parks_only_the_current_task_and_removes_only_the_current_task() {
        let now = Instant::now();
        let mut r = TailRegistry::default();
        r.insert_live("s".into(), handle(1));
        assert!(matches!(r.get("s"), Some(TailEntry::Live(h)) if h.id == 1));

        // A stale task (id 0) cannot park over the live entry.
        assert!(!r.park_if_current("s", 0, PathBuf::from("x"), 10, now));
        assert!(matches!(r.get("s"), Some(TailEntry::Live(_))));

        // The current task parks its cursor in place.
        assert!(r.park_if_current("s", 1, PathBuf::from("x"), 42, now));
        assert!(is_parked_at(r.get("s"), 42));

        // Once parked, neither park nor remove by task id touches it — only
        // `remove` (the `Remove` arm) or the sweep do.
        assert!(!r.park_if_current("s", 1, PathBuf::from("x"), 99, now));
        assert!(!r.remove_if_current("s", 1));
        assert!(is_parked_at(r.get("s"), 42));

        // A revive replaces Parked with a new Live; the old task's exit is
        // now a no-op against the new entry.
        r.insert_live("s".into(), handle(2));
        assert!(!r.remove_if_current("s", 1));
        assert!(matches!(r.get("s"), Some(TailEntry::Live(h)) if h.id == 2));
        assert!(r.remove_if_current("s", 2));
        assert_eq!(r.len(), 0);
    }

    #[test]
    fn registry_remove_drops_parked_and_returns_live_for_cancel() {
        let now = Instant::now();
        let mut r = TailRegistry::default();
        r.insert_live("live".into(), handle(1));
        r.insert_live("parked".into(), handle(2));
        assert!(r.park_if_current("parked", 2, PathBuf::from("p"), 7, now));
        assert!(matches!(
            r.remove("parked"),
            Some(TailEntry::Parked { cursor: 7, .. })
        ));
        assert!(matches!(r.remove("live"), Some(TailEntry::Live(h)) if h.id == 1));
        assert!(r.remove("gone").is_none());
        assert_eq!(r.len(), 0);
    }

    #[test]
    fn registry_sweep_drops_only_parked_entries_past_retention() {
        let t0 = Instant::now();
        let retention = Duration::from_secs(100);
        let mut r = TailRegistry::default();
        r.insert_live("live".into(), handle(1));
        r.insert_live("old".into(), handle(2));
        r.insert_live("fresh".into(), handle(3));
        assert!(r.park_if_current("old", 2, PathBuf::from("o"), 1, t0));
        assert!(r.park_if_current(
            "fresh",
            3,
            PathBuf::from("f"),
            2,
            t0 + Duration::from_secs(50)
        ));

        let dropped = r.sweep_parked(retention, t0 + Duration::from_secs(120));
        assert_eq!(dropped, 1, "only the entry parked ≥ retention ago goes");
        assert!(r.get("old").is_none());
        assert!(is_parked_at(r.get("fresh"), 2));
        assert!(matches!(r.get("live"), Some(TailEntry::Live(_))));

        // A zero-length retention is not a special case: it drops every
        // parked entry on the next sweep.
        assert_eq!(
            r.sweep_parked(Duration::ZERO, t0 + Duration::from_secs(121)),
            1
        );
        assert_eq!(r.len(), 1);
    }

    #[test]
    fn health_snapshot_serves_every_gauge_key() {
        let v = health_snapshot();
        for key in [
            "tailsLive",
            "tailsParked",
            "tailsStartedSinceBoot",
            "tailsEndedSinceBoot",
        ] {
            assert!(v[key].is_u64(), "{key} must be a counter, got {}", v[key]);
        }
        // Either no cohort wake yet (null) or a well-formed record — never an
        // empty object, never absent.
        let lcw = &v["lastCohortWake"];
        assert!(
            lcw.is_null() || (lcw["at"].is_string() && lcw["count"].is_u64()),
            "lastCohortWake = {lcw}"
        );
    }

    // ── Phase 1 regression: idle exit + cursor-preserving revive ──────────
    //
    // The plan's acceptance test, pinned on the `TailReader` seam (the
    // wait/poll/read/idle half of `tail_session`, which is everything that
    // touches the cursor — `tail_session` only consumes the lines it yields).
    // BOTH halves in one test on purpose: an idle exit that lost the cursor
    // and a revive that re-read from 0 are each the 2026-09-04 shape, a fix
    // that closes one door and opens another.

    const USER_LINE: &str = r#"{"type":"user","uuid":"u1","timestamp":"2026-09-21T00:00:00Z","message":{"role":"user","content":"hi"}}
"#;
    const ASSISTANT_LINE: &str = r#"{"type":"assistant","uuid":"a1","timestamp":"2026-09-21T00:00:01Z","message":{"role":"assistant","content":[{"type":"text","text":"hello"}]}}
"#;

    async fn open_reader(path: &Path, start: TailStart, idle_timeout: Duration) -> TailReader {
        TailReader::open(
            path.file_stem().unwrap().to_string_lossy().to_string(),
            path.to_path_buf(),
            Arc::new(Notify::new()),
            Arc::new(Notify::new()),
            start,
            idle_timeout,
        )
        .await
        .expect("open")
    }

    #[tokio::test]
    async fn idle_tails_park_with_their_cursor_and_a_revive_reads_exactly_the_append() {
        let dir = tempfile::tempdir().unwrap();
        let idle_timeout = Duration::from_secs(1);

        // N = 5 tails on files that already hold one line, started at EOF —
        // the shape of startup discovery.
        let mut paths = Vec::new();
        for i in 0..5 {
            let p = dir.path().join(format!("session-{i}.jsonl"));
            std::fs::write(&p, USER_LINE).unwrap();
            paths.push(p);
        }
        let initial_len = USER_LINE.len() as u64;

        let mut joins = Vec::new();
        for p in &paths {
            let mut reader = open_reader(p, TailStart::Eof, idle_timeout).await;
            joins.push(tokio::spawn(async move { reader.next_step().await }));
        }
        let all = tokio::time::timeout(Duration::from_secs(3), async {
            let mut out = Vec::new();
            for j in joins {
                out.push(j.await.unwrap().unwrap());
            }
            out
        })
        .await
        .expect("every tail must park within 3 s of a 1 s idle timeout");
        assert_eq!(all.len(), 5);
        for step in &all {
            assert_eq!(
                *step,
                TailStep::Exit(TailExit::Idle {
                    cursor: initial_len,
                    seen_len: initial_len,
                }),
                "an idle exit carries the cursor at EOF of the initial content"
            );
        }

        // Append ONE well-formed line to one file, then revive from the
        // parked cursor.
        let target = &paths[2];
        {
            use std::io::Write;
            let mut f = std::fs::OpenOptions::new()
                .append(true)
                .open(target)
                .unwrap();
            f.write_all(ASSISTANT_LINE.as_bytes()).unwrap();
            f.flush().unwrap();
        }
        let mut revived = open_reader(target, TailStart::At(initial_len), Duration::ZERO).await;
        let step = tokio::time::timeout(Duration::from_secs(3), revived.next_step())
            .await
            .expect("the revived tail must deliver within 3 s")
            .unwrap();
        assert_eq!(
            step,
            TailStep::Appended {
                bytes: ASSISTANT_LINE.to_string(),
                truncated: false,
                file_start: initial_len,
            },
            "exactly the appended line: not re-read from 0, not skipped past"
        );
        assert_eq!(
            revived.cursor(),
            initial_len + ASSISTANT_LINE.len() as u64,
            "the cursor advanced by exactly the append"
        );
    }

    // ── Subagent sidechains (plan
    // `2026-11-23-coord-closes-a-session-parked-on-background-subagents-and-the-heartbeat-d2-veto-fires-its-net`
    // Phase 2) ───────────────────────────────────────────────────────────────

    /// A session transcript and one subagent sidechain of it under
    /// `<tmp>/.claude/projects/<cwd>/`, plus a session tailer whose heartbeat
    /// sink (the outbox) is observable.
    struct SidechainFixture {
        _dir: tempfile::TempDir,
        parent: String,
        /// The parent session's own transcript, `<cwd>/<parent>.jsonl`.
        parent_path: PathBuf,
        sidechain: PathBuf,
        tailer: Arc<SessionTranscriptTailer>,
        registrar: Arc<AiCoordRegistrar>,
        outbox: Arc<crate::session::local_store::OutboxWriter>,
    }

    /// `parent_first_line` is the parent transcript's first record — the
    /// workflow marker, or an ordinary user line.
    fn sidechain_fixture(parent_first_line: &str) -> SidechainFixture {
        use crate::session::local_store::OutboxWriter;
        use crate::session::transcript_emitter::TranscriptEmitter;
        let dir = tempfile::tempdir().unwrap();
        let parent = uuid::Uuid::new_v4().to_string();
        let cwd = dir.path().join(".claude/projects/-home-u-proj");
        std::fs::create_dir_all(cwd.join(&parent).join("subagents")).unwrap();
        let parent_path = cwd.join(format!("{parent}.jsonl"));
        std::fs::write(&parent_path, format!("{parent_first_line}{USER_LINE}")).unwrap();
        let sidechain = cwd.join(&parent).join("subagents/agent-x.jsonl");
        std::fs::write(&sidechain, USER_LINE).unwrap();
        let outbox = Arc::new(OutboxWriter::open(dir.path().join("outbox.jsonl")).unwrap());
        let machine_id = uuid::Uuid::new_v4();
        let registrar = Arc::new(AiCoordRegistrar::with_tenant_resolver(
            outbox.clone(),
            machine_id,
            || None,
        ));
        let emitter = Arc::new(TranscriptEmitter::new(
            outbox.clone(),
            machine_id,
            registrar.clone(),
        ));
        let tailer = Arc::new(SessionTranscriptTailer::new(emitter, registrar.clone()));
        SidechainFixture {
            _dir: dir,
            parent,
            parent_path,
            sidechain,
            tailer,
            registrar,
            outbox,
        }
    }

    /// Retry a registration briefly: it is gated on a process-global env var
    /// another suite toggles under its own lock.
    fn registered(mut register: impl FnMut() -> Option<uuid::Uuid>) -> uuid::Uuid {
        (0..100)
            .find_map(|_| {
                register().or_else(|| {
                    std::thread::sleep(Duration::from_millis(10));
                    None
                })
            })
            .expect("registration")
    }

    fn rows_for(
        outbox: &crate::session::local_store::OutboxWriter,
        coord: uuid::Uuid,
        kind: crate::session::SessionEventKind,
    ) -> usize {
        outbox
            .pending()
            .unwrap()
            .into_iter()
            .filter(|r| r.event_kind == kind.as_str() && r.session_id == coord)
            .count()
    }

    /// Append `text` to `path` in one write.
    fn append(path: &Path, text: &str) {
        use std::io::Write;
        let mut f = std::fs::OpenOptions::new().append(true).open(path).unwrap();
        f.write_all(text.as_bytes()).unwrap();
        f.flush().unwrap();
    }

    /// The reader's next batch, exactly as `tail_session` takes it from the
    /// step: `(bytes, truncated, file_start)`.
    async fn next_batch(reader: &mut TailReader) -> (String, bool, u64) {
        let step = tokio::time::timeout(Duration::from_secs(3), reader.next_step())
            .await
            .expect("the tail must deliver within 3 s")
            .unwrap();
        let TailStep::Appended {
            bytes,
            truncated,
            file_start,
        } = step
        else {
            panic!("expected an append, got {step:?}");
        };
        (bytes, truncated, file_start)
    }

    /// Open a `TailReader` on `path` at `start` the way `schedule_tail` would,
    /// append `line`, and read it back: `(bytes, truncated, file_start)`.
    async fn tailed_append(path: &Path, start: TailStart, line: &str) -> (String, bool, u64) {
        let mut reader = open_reader(path, start, Duration::ZERO).await;
        append(path, line);
        next_batch(&mut reader).await
    }

    /// The dispatcher delivers a subagent sidechain to a tail keyed by its
    /// stem: the projects root is watched RECURSIVELY (a sidechain sits three
    /// levels below it), `*.jsonl` passes the filter, and the key is the stem.
    /// This pins the path from the watch event to `tail_session`, whose tail
    /// then resolves the parent through `SidechainTail`.
    #[test]
    fn the_dispatcher_delivers_a_subagent_sidechain_under_its_stem_key() {
        assert_eq!(PROJECTS_WATCH_MODE, RecursiveMode::Recursive);
        let parent = "7e0b5d6a-9b8e-4f2c-a3d1-c1d9f0e7a2b4";
        let projects = Path::new("/home/u/.claude/projects/-home-u-proj");
        let sidechain = projects.join(parent).join("subagents/agent-x.jsonl");
        assert_eq!(
            tail_key_for_event_path(&sidechain).as_deref(),
            Some("agent-x")
        );
        assert_eq!(
            tail_key_for_event_path(&projects.join(format!("{parent}.jsonl"))).as_deref(),
            Some(parent)
        );
        assert_eq!(
            tail_key_for_event_path(&projects.join(parent).join("subagents/notes.txt")),
            None
        );
        assert_eq!(tail_key_for_event_path(projects), None);
        // The key the tail runs under is NOT the parent: the parent is
        // resolved separately, once per tail.
        let tail = SidechainTail::resolve(&sidechain).expect("a sidechain tail");
        assert_eq!(tail.owner.key, parent);
        assert_eq!(tail.owner.path, projects.join(format!("{parent}.jsonl")));
    }

    /// A sidechain batch, read by a real `TailReader` and handed through
    /// `hand_batch_to_tailer` (the per-batch handoff `tail_session` calls —
    /// `tail_session` itself needs an `AppHandle` no unit test can build), under
    /// the key the dispatcher gives it, heartbeats the BOUND parent exactly
    /// once per window, sends no transcript chunk under the parent's coord
    /// session, and leaves the sidechain key unbound.
    #[tokio::test]
    async fn a_sidechain_batch_through_hand_batch_to_tailer_heartbeats_its_bound_parent() {
        use crate::egress::test_support::pin;
        use crate::egress::{Flow, Level};
        use crate::session::SessionEventKind;
        // Gate 1 ON, so "no chunk under the parent" is not an artefact of a
        // closed gate; the gate's settings read lands in this test's ambient.
        let _ambient = crate::test_env::isolated_ambient();
        let _sync_on = pin(Flow::TranscriptSync, Level::On);
        let fx = sidechain_fixture("");
        let coord = registered(|| {
            fx.registrar
                .register_sniffed_session(&fx.parent, "Terminal 1", None)
        });
        let before = rows_for(&fx.outbox, coord, SessionEventKind::Heartbeat);

        let key = tail_key_for_event_path(&fx.sidechain).expect("dispatcher key");
        let sidechain = SidechainTail::resolve(&fx.sidechain);
        assert!(sidechain.is_some(), "the tail recognises its sidechain");
        let (bytes, truncated, file_start) =
            tailed_append(&fx.sidechain, TailStart::Eof, ASSISTANT_LINE).await;
        for _ in 0..2 {
            // Two batches inside one window: one heartbeat.
            hand_batch_to_tailer(
                &fx.tailer,
                &key,
                &fx.sidechain,
                sidechain.as_ref(),
                file_start,
                &bytes,
                truncated,
            )
            .await;
        }

        assert_eq!(
            rows_for(&fx.outbox, coord, SessionEventKind::Heartbeat) - before,
            1,
            "a tailed sidechain append heartbeats its bound parent exactly once per window"
        );
        assert_eq!(
            fx.tailer.coverage().sidechain_heartbeats,
            1,
            "the served coverage report counts that heartbeat as sidechain-sourced"
        );
        // A write that had to wait would show only now.
        assert!(eventually(|| fx.tailer.nothing_waits()).await);
        assert_eq!(
            rows_for(&fx.outbox, coord, SessionEventKind::OutputChunk),
            0,
            "no sidechain byte reached the parent's transcript lane"
        );
        assert!(
            !fx.tailer.is_bound(&key),
            "the sidechain key itself stays unbound — the heartbeat went to the parent"
        );
    }

    /// Review fix (runner review r1, finding 1): a parent whose own `.jsonl`
    /// is quiet gets no bind attempt of its own after tail start, so a
    /// sidechain append of an UNBOUND parent attempts the PARENT's bind, for
    /// the parent's path. Observed at `spawn_ensure_bound`'s first step,
    /// which records the parent's id as seen-unbound; Gate 1 is pinned off so
    /// the attempt stops there instead of asking coord.
    #[tokio::test]
    async fn a_sidechain_append_attempts_the_bind_of_its_unbound_parent() {
        use crate::egress::test_support::pin;
        use crate::egress::{Flow, Level};
        let _ambient = crate::test_env::isolated_ambient();
        let _sync_off = pin(Flow::TranscriptSync, Level::Off);
        let fx = sidechain_fixture("");
        let key = "agent-x"; // the dispatcher's key: see the dispatcher test
        let sidechain = SidechainTail::resolve(&fx.sidechain);
        let (bytes, truncated, file_start) =
            tailed_append(&fx.sidechain, TailStart::Eof, ASSISTANT_LINE).await;
        hand_batch_to_tailer(
            &fx.tailer,
            key,
            &fx.sidechain,
            sidechain.as_ref(),
            file_start,
            &bytes,
            truncated,
        )
        .await;

        let unbound = fx.tailer.coverage().unbound_session_ids;
        assert!(
            unbound.contains(&fx.parent),
            "the unbound parent's bind was attempted from its sidechain: {unbound:?}"
        );
        assert!(
            !unbound.iter().any(|k| k == "agent-x"),
            "the sidechain stem is not a coverage hole: {unbound:?}"
        );
        assert_eq!(
            fx.tailer.coverage().sidechain_heartbeats,
            0,
            "an unbound parent's sidechain sends, and counts, no heartbeat"
        );
    }

    /// Review fix (runner review r1, finding 4): a WORKFLOW parent can be
    /// bound — the pinned plane registers under the `task_run_id`, which is
    /// the CLI session id and so the transcript stem — but the watcher never
    /// serves its transcript, so its sidechains must not heartbeat it either.
    #[tokio::test]
    async fn a_workflow_parents_sidechain_heartbeats_nothing() {
        use crate::egress::test_support::pin;
        use crate::egress::{Flow, Level};
        use crate::session::SessionEventKind;
        let _ambient = crate::test_env::isolated_ambient();
        let _sync_off = pin(Flow::TranscriptSync, Level::Off);
        let fx = sidechain_fixture(
            "{\"type\":\"system\",\"subtype\":\"queue-operation\",\"timestamp\":\"2026-11-23T00:00:00Z\"}\n",
        );
        // Registered as the pinned plane registers a task run.
        let coord = registered(|| fx.registrar.register_session(&fx.parent, "workflow", None));
        assert!(
            fx.tailer.is_bound(&fx.parent),
            "a workflow parent CAN be bound"
        );
        let before = rows_for(&fx.outbox, coord, SessionEventKind::Heartbeat);

        let key = "agent-x"; // the dispatcher's key: see the dispatcher test
        let sidechain = SidechainTail::resolve(&fx.sidechain);
        let (bytes, truncated, file_start) =
            tailed_append(&fx.sidechain, TailStart::Eof, ASSISTANT_LINE).await;
        hand_batch_to_tailer(
            &fx.tailer,
            key,
            &fx.sidechain,
            sidechain.as_ref(),
            file_start,
            &bytes,
            truncated,
        )
        .await;

        assert_eq!(
            rows_for(&fx.outbox, coord, SessionEventKind::Heartbeat) - before,
            0,
            "a workflow parent's sidechain heartbeats nothing"
        );
        assert_eq!(fx.tailer.coverage().sidechain_heartbeats, 0);
        assert!(sidechain.is_some_and(|sc| sc.owner_is_workflow));
    }

    // ── Usage history is read once, last, and a few sessions at a time (plan
    // `2027-01-02-the-runner-keeps-its-window-and-its-clean-up-on-a-busy-machine`
    // Phase 5). One test thread each: the ambient and egress pins are per thread,
    // and a spawned batch must see them.

    /// A turn that spent tokens, as one transcript line. `id` keeps turns apart.
    fn usage_line(id: &str) -> String {
        format!(
            r#"{{"type":"assistant","uuid":"{id}","timestamp":"2027-01-02T00:00:00Z","requestId":"r-{id}","message":{{"id":"m-{id}","role":"assistant","model":"claude-x","content":[{{"type":"text","text":"t"}}],"usage":{{"input_tokens":10,"output_tokens":5}}}}}}"#
        ) + "\n"
    }

    fn history() -> &'static HistoryReads {
        Box::leak(Box::new(HistoryReads::new()))
    }

    /// One batch as a tail hands it over: `line` was appended to `path` after
    /// its first `start` bytes.
    struct Batch {
        tailer: Arc<SessionTranscriptTailer>,
        path: PathBuf,
        start: u64,
        line: String,
    }

    impl Batch {
        fn append(fx: &SidechainFixture, path: &Path, line: String) -> Self {
            let start = std::fs::metadata(path).unwrap().len();
            append(path, &line);
            Batch {
                tailer: fx.tailer.clone(),
                path: path.to_path_buf(),
                start,
                line,
            }
        }

        async fn hand(self, history: &'static HistoryReads) {
            let key = tail_key_for_event_path(&self.path).expect("dispatcher key");
            let sidechain = SidechainTail::resolve(&self.path);
            hand_batch_reading_through(
                history,
                &self.tailer,
                &key,
                &self.path,
                sidechain.as_ref(),
                self.start,
                &self.line,
                false,
            )
            .await;
        }
    }

    /// Every batch handed over so far is counted.
    async fn all_counted(history: &HistoryReads) {
        assert!(
            eventually(|| history.sessions().is_empty()).await,
            "a batch still waits to be counted"
        );
    }

    /// Wait until `done` holds; `false` after 30 s.
    async fn eventually(mut done: impl FnMut() -> bool) -> bool {
        for _ in 0..3000 {
            if done() {
                return true;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        false
    }

    const SOON: Duration = Duration::from_secs(30);

    /// A parent with one turn in its own history and one in its subagent's.
    fn fixture_with_history() -> SidechainFixture {
        let fx = sidechain_fixture("");
        append(&fx.parent_path, &usage_line("old-main"));
        append(&fx.sidechain, &usage_line("old-sub"));
        fx
    }

    /// After a restart a session's main transcript and its subagent's write at
    /// the same moment, and each first batch needs the history of both files.
    /// Each byte is read once. Fault: one reader per tail instead of per session,
    /// which lets both read at once (reads in the fixture's directory are slowed,
    /// so they overlap).
    #[tokio::test]
    async fn two_first_batches_of_one_session_read_its_history_once() {
        let _ambient = crate::test_env::isolated_ambient();
        let fx = fixture_with_history();
        let dir = fx.parent_path.parent().unwrap().to_path_buf();
        let reads =
            crate::session::usage_totals::test_reads::slow_down(&dir, Duration::from_millis(300));
        let main = Batch::append(&fx, &fx.parent_path, usage_line("new-main"));
        let sub = Batch::append(&fx, &fx.sidechain, usage_line("new-sub"));
        let history = history();
        main.hand(history).await;
        sub.hand(history).await;
        all_counted(history).await;

        for path in [&fx.parent_path, &fx.sidechain] {
            let len = std::fs::metadata(path).unwrap().len();
            let read = reads.bytes_of(path);
            assert!(
                (1..=len).contains(&read),
                "{} has {len} bytes, {read} were read",
                path.display()
            );
        }
        assert_eq!(fx.tailer.usage_turns(&fx.parent), 4, "every turn, once");
    }

    /// A batch that arrives during its session's read has nothing left to read
    /// afterwards, and waits for no permit. Fault: that not asked before the
    /// permit, which queues it behind the reads of other sessions.
    #[tokio::test]
    async fn a_batch_whose_session_was_read_meanwhile_needs_no_permit() {
        let _ambient = crate::test_env::isolated_ambient();
        let fx = fixture_with_history();
        let dir = fx.parent_path.parent().unwrap().to_path_buf();
        let _slow =
            crate::session::usage_totals::test_reads::slow_down(&dir, Duration::from_millis(300));
        let history = history();
        let _others = history
            .permits
            .acquire_many(HISTORY_READERS as u32 - 1)
            .await
            .unwrap();
        let first = Batch::append(&fx, &fx.parent_path, usage_line("new-main"));
        first.hand(history).await;
        assert!(
            eventually(|| history.permits.available_permits() == 0).await,
            "the first batch's read took the last permit"
        );
        let second = Batch::append(&fx, &fx.parent_path, usage_line("newer-main"));
        second.hand(history).await;
        // Queued before the session asks for anything more, and then kept.
        let _last = history.permits.acquire().await.unwrap();
        all_counted(history).await;
        assert_eq!(fx.tailer.usage_turns(&fx.parent), 4);
    }

    fn uncounted(path: &str) -> UncountedBatch {
        UncountedBatch {
            session_id: "s".to_string(),
            path: PathBuf::from(path),
            file_start: 0,
            bytes: String::new(),
        }
    }

    /// Counting a batch parses it, and the other sessions' tails must not wait for
    /// that. Fault: the parse under the lock that all sessions share.
    #[test]
    fn a_batch_is_counted_without_the_lock_all_sessions_share() {
        let history = history();
        assert!(history.park("s", uncounted("a")));
        let first = std::cell::Cell::new(true);
        let left = history.count_what_needs_no_read("s", |_| {
            assert!(history.sessions.try_lock().is_ok(), "the lock is held");
            // Comes meanwhile; the running task has to see it.
            if first.take() {
                assert!(history.park("another", uncounted("b")));
                assert!(!history.park("s", uncounted("c")));
            }
            true
        });
        assert!(!left);
        let waiting: Vec<_> = history.sessions().keys().cloned().collect();
        assert_eq!(waiting, ["another"]);
    }

    /// A panic in one batch's count ends neither the session's counting nor its
    /// other batches. Fault: a panic that ends the task and leaves the entry, so
    /// that no later batch starts another.
    #[test]
    fn a_batch_that_panics_does_not_end_its_sessions_count() {
        let history = history();
        history.park("s", uncounted("bad"));
        history.park("s", uncounted("good"));
        let counted = std::cell::RefCell::new(Vec::new());
        let left = history.count_what_needs_no_read("s", |b| {
            assert!(b.path != Path::new("bad"), "a batch that panics (test)");
            counted.borrow_mut().push(b.path.clone());
            true
        });
        assert!(!left);
        assert_eq!(*counted.borrow(), [PathBuf::from("good")]);
        assert!(history.park("s", uncounted("next")), "a new task starts");
    }

    /// The first heartbeat after a restart does not wait for the history.
    /// Fault: the usage block ahead of the bind and the heartbeat, and awaited,
    /// as before.
    #[tokio::test]
    async fn the_first_heartbeat_is_sent_before_the_history_is_read() {
        use crate::egress::test_support::pin;
        use crate::egress::{Flow, Level};
        let _ambient = crate::test_env::isolated_ambient();
        let _sync_on = pin(Flow::TranscriptSync, Level::On);
        let fx = fixture_with_history();
        let coord = registered(|| {
            fx.registrar
                .register_sniffed_session(&fx.parent, "Terminal 1", None)
        });
        let before = heartbeats(&fx, coord);
        let history = history();
        let held = history
            .permits
            .acquire_many(HISTORY_READERS as u32)
            .await
            .unwrap();
        let batch = Batch::append(&fx, &fx.parent_path, usage_line("new-main")).hand(history);
        assert!(
            tokio::time::timeout(SOON, batch).await.is_ok(),
            "the tail waits for the history read"
        );
        assert_eq!(heartbeats(&fx, coord), before + 1);
        assert_eq!(sent(&fx).await, 1, "the bytes went out");
        assert_eq!(fx.tailer.usage_turns(&fx.parent), 0, "nothing is read yet");
        drop(held);
        all_counted(history).await;
        assert_eq!(fx.tailer.usage_turns(&fx.parent), 3);
    }

    /// After a restart more sessions write than there are permits, and no read
    /// ends. Every session's later batches still go out (their heartbeat in
    /// production; here the un-throttled count of sent batches), and once the reads
    /// run each turn is counted, those of the batches that never got a read of
    /// their own included. Fault: a tail that waits for its session's read.
    #[tokio::test]
    async fn later_batches_go_out_while_more_sessions_wait_than_there_are_permits() {
        use crate::egress::test_support::pin;
        use crate::egress::{Flow, Level};
        let _ambient = crate::test_env::isolated_ambient();
        let _sync_on = pin(Flow::TranscriptSync, Level::On);
        let history = history();
        let held = history
            .permits
            .acquire_many(HISTORY_READERS as u32)
            .await
            .unwrap();
        let sessions: Vec<_> = (0..2 * HISTORY_READERS + 1)
            .map(|_| fixture_with_history())
            .collect();
        for fx in &sessions {
            registered(|| {
                fx.registrar
                    .register_sniffed_session(&fx.parent, "Terminal 1", None)
            });
            for id in ["new", "newer", "newest"] {
                let batch = Batch::append(fx, &fx.parent_path, usage_line(id)).hand(history);
                assert!(
                    tokio::time::timeout(SOON, batch).await.is_ok(),
                    "the session's tail waits for a read"
                );
            }
            assert_eq!(sent(fx).await, 3);
            assert_eq!(fx.tailer.usage_turns(&fx.parent), 0, "nothing is read yet");
            let waiting = history.sessions()[&fx.parent].len();
            assert_eq!(waiting, 1, "only the newest batch is kept in memory");
        }
        drop(held);
        all_counted(history).await;
        for fx in &sessions {
            // The two old turns, and the three new ones.
            assert_eq!(fx.tailer.usage_turns(&fx.parent), 5);
        }
    }

    /// A runner that starts late ends at the totals of one that read from the
    /// start, whichever file it saw first. Fault: applying the batch without
    /// its history when a read would have to wait.
    #[tokio::test]
    async fn a_restarted_runner_reaches_the_totals_of_one_that_read_all_along() {
        let _ambient = crate::test_env::isolated_ambient();
        for sub_first in [false, true] {
            let all_along = sidechain_fixture("");
            let late = sidechain_fixture("");
            let history = history();
            // Both see the same turns; `late` starts to tail after the old ones.
            for id in ["a", "b", "c"] {
                for (path, file) in [
                    (&all_along.parent_path, "main"),
                    (&all_along.sidechain, "sub"),
                ] {
                    let line = usage_line(&format!("{file}-{id}"));
                    Batch::append(&all_along, path, line).hand(history).await;
                    all_counted(history).await;
                }
                append(&late.parent_path, &usage_line(&format!("main-{id}")));
                append(&late.sidechain, &usage_line(&format!("sub-{id}")));
            }
            let mut paths = [(&late.parent_path, "main"), (&late.sidechain, "sub")];
            if sub_first {
                paths.reverse();
            }
            for (path, file) in paths {
                let line = usage_line(&format!("{file}-d"));
                Batch::append(&late, path, line).hand(history).await;
                all_counted(history).await;
            }
            for (path, file) in [
                (&all_along.parent_path, "main"),
                (&all_along.sidechain, "sub"),
            ] {
                let line = usage_line(&format!("{file}-d"));
                Batch::append(&all_along, path, line).hand(history).await;
                all_counted(history).await;
            }
            assert_eq!(all_along.tailer.usage_turns(&all_along.parent), 8);
            assert_eq!(
                late.tailer.usage_models(&late.parent),
                all_along.tailer.usage_models(&all_along.parent),
                "sub_first={sub_first}"
            );
        }
    }

    // ── Step 6 judges the file's head, not a restarted tail's first batch
    // (plan `2026-11-24-a-restarted-transcript-tail-tears-down-a-terminal-session-as-a-workflow-session`)

    /// A task-notification `queue-operation` record of session `sid`, as
    /// Claude Code appends one MID-FILE to an interactive transcript while the
    /// session waits on a background task (an `enqueue`, later a `remove` or
    /// `dequeue`).
    fn queue_operation(sid: &str, operation: &str, timestamp: &str) -> String {
        let mut line = format!(
            r#"{{"type":"queue-operation","operation":"{operation}","timestamp":"{timestamp}","sessionId":"{sid}","content":"<task-notification>\n<task-id>b0</task-id>\n</task-notification>"}}"#
        );
        line.push('\n');
        line
    }

    /// Settle one batch of the fixture's PARENT transcript as `tail_session`
    /// does: `settle_batch` under the dispatcher's key for the path, with the
    /// sidechain resolution the tail makes (none, for a session transcript).
    async fn settle_parent(
        fx: &SidechainFixture,
        check: &mut HeadWorkflowCheck,
        batch: &(String, bool, u64),
    ) -> Option<TailExit> {
        let (bytes, truncated, file_start) = batch;
        let key = tail_key_for_event_path(&fx.parent_path).expect("dispatcher key");
        let sidechain = SidechainTail::resolve(&fx.parent_path);
        settle_batch(
            check,
            Some(&fx.tailer),
            &key,
            &fx.parent_path,
            sidechain.as_ref(),
            *file_start,
            bytes,
            *truncated,
        )
        .await
    }

    /// The parent's Heartbeat rows for its bound coord id.
    fn heartbeats(fx: &SidechainFixture, coord: uuid::Uuid) -> usize {
        rows_for(
            &fx.outbox,
            coord,
            crate::session::SessionEventKind::Heartbeat,
        )
    }

    /// Batches the session tailer sent (a bound key, Gate 1 open), counted per
    /// batch with no throttle — unlike the heartbeat, which a key sends at most
    /// once per 60 s. Once the writes that wait are done.
    async fn sent(fx: &SidechainFixture) -> u64 {
        assert!(eventually(|| fx.tailer.nothing_waits()).await);
        fx.tailer.coverage().appends_emitted
    }

    /// A tail revived from its parked cursor (`TailStart::At`, the start
    /// `schedule_tail` gives a `Revive`) whose first batch is a task
    /// notification's `enqueue` record. The file's head is interactive, so
    /// the batch is kept and its append heartbeats the bound session.
    #[tokio::test]
    async fn a_revived_tail_whose_first_line_is_a_queue_operation_enqueue_is_not_torn_down_and_heartbeats(
    ) {
        use crate::egress::test_support::pin;
        use crate::egress::{Flow, Level};
        let _ambient = crate::test_env::isolated_ambient();
        let _sync_on = pin(Flow::TranscriptSync, Level::On);
        let fx = sidechain_fixture(""); // the head is `USER_LINE`: interactive
        let coord = registered(|| {
            fx.registrar
                .register_sniffed_session(&fx.parent, "Terminal 1", None)
        });
        let before = heartbeats(&fx, coord);

        let parked = std::fs::metadata(&fx.parent_path).unwrap().len();
        let enqueue = queue_operation(&fx.parent, "enqueue", "2026-11-23T11:12:11.848Z");
        let batch = tailed_append(&fx.parent_path, TailStart::At(parked), &enqueue).await;
        assert_eq!(
            batch,
            (enqueue.clone(), false, parked),
            "the revived tail's first batch is the append alone, mid-file"
        );

        let mut check = HeadWorkflowCheck::default();
        assert_eq!(
            settle_parent(&fx, &mut check, &batch).await,
            None,
            "a mid-file queue-operation says nothing about the file's head"
        );
        assert_eq!(
            heartbeats(&fx, coord) - before,
            1,
            "the kept append heartbeats the bound session"
        );
    }

    /// The same for a tail started at EOF (startup discovery and the
    /// dispatcher's `Fresh` arm), whose first batch is a `remove` record.
    #[tokio::test]
    async fn an_eof_started_tail_whose_first_line_is_a_queue_operation_remove_is_not_torn_down_and_heartbeats(
    ) {
        use crate::egress::test_support::pin;
        use crate::egress::{Flow, Level};
        let _ambient = crate::test_env::isolated_ambient();
        let _sync_on = pin(Flow::TranscriptSync, Level::On);
        let fx = sidechain_fixture(""); // the head is `USER_LINE`: interactive
        let coord = registered(|| {
            fx.registrar
                .register_sniffed_session(&fx.parent, "Terminal 1", None)
        });
        let before = heartbeats(&fx, coord);

        let eof = std::fs::metadata(&fx.parent_path).unwrap().len();
        let remove = queue_operation(&fx.parent, "remove", "2026-11-23T11:13:43.497Z");
        let batch = tailed_append(&fx.parent_path, TailStart::Eof, &remove).await;
        assert_eq!(
            batch,
            (remove.clone(), false, eof),
            "the EOF-started tail's first batch is the append alone, mid-file"
        );

        let mut check = HeadWorkflowCheck::default();
        assert_eq!(
            settle_parent(&fx, &mut check, &batch).await,
            None,
            "a mid-file queue-operation says nothing about the file's head"
        );
        assert_eq!(
            heartbeats(&fx, coord) - before,
            1,
            "the kept append heartbeats the bound session"
        );
    }

    /// The creation race step 6 exists for: the `Create` sniff found the file
    /// empty, the tail started at offset 0, and the writer then flushed a
    /// workflow head. That batch is torn down before it reaches the tailer,
    /// so even a bound key gets no heartbeat from it.
    #[tokio::test]
    async fn a_tail_from_offset_zero_whose_head_carries_the_marker_is_still_torn_down() {
        use crate::egress::test_support::pin;
        use crate::egress::{Flow, Level};
        let _ambient = crate::test_env::isolated_ambient();
        let _sync_on = pin(Flow::TranscriptSync, Level::On);
        let fx = sidechain_fixture("");
        std::fs::write(&fx.parent_path, "").unwrap(); // the file as `Create` saw it
        let coord = registered(|| {
            fx.registrar
                .register_sniffed_session(&fx.parent, "Terminal 1", None)
        });
        let before = heartbeats(&fx, coord);

        let head = format!(
            "{}{USER_LINE}",
            queue_operation(&fx.parent, "enqueue", "2026-11-23T11:00:00.000Z")
        );
        let batch = tailed_append(&fx.parent_path, TailStart::Start, &head).await;
        assert_eq!(batch, (head.clone(), false, 0), "the head, at offset 0");

        let mut check = HeadWorkflowCheck::default();
        assert_eq!(
            settle_parent(&fx, &mut check, &batch).await,
            Some(TailExit::WorkflowTornDown),
            "a workflow head read from offset 0 is torn down"
        );
        assert_eq!(
            heartbeats(&fx, coord) - before,
            0,
            "a torn-down batch never reaches the tailer, though the key is bound"
        );
    }

    /// A tail that judged an interactive head from offset 0, whose file is
    /// then rewritten (shorter) to a workflow head: the truncation restarts
    /// the cursor at 0, and that batch is judged and torn down.
    #[tokio::test]
    async fn a_tail_whose_file_is_rewritten_to_a_workflow_head_is_torn_down() {
        use crate::egress::test_support::pin;
        use crate::egress::{Flow, Level};
        let _ambient = crate::test_env::isolated_ambient();
        let _sync_on = pin(Flow::TranscriptSync, Level::On);
        let fx = sidechain_fixture("");
        std::fs::write(&fx.parent_path, "").unwrap();
        let _coord = registered(|| {
            fx.registrar
                .register_sniffed_session(&fx.parent, "Terminal 1", None)
        });

        let mut reader = open_reader(&fx.parent_path, TailStart::Start, Duration::ZERO).await;
        let head = format!("{USER_LINE}{ASSISTANT_LINE}");
        append(&fx.parent_path, &head);
        let first = next_batch(&mut reader).await;
        assert_eq!(first, (head.clone(), false, 0), "the interactive head");
        let mut check = HeadWorkflowCheck::default();
        assert_eq!(
            settle_parent(&fx, &mut check, &first).await,
            None,
            "an interactive head read from offset 0 is judged and kept"
        );

        let rewritten = queue_operation(&fx.parent, "enqueue", "2026-11-23T11:12:11.848Z");
        assert!(
            (rewritten.len() as u64) < reader.cursor(),
            "precondition: the rewrite ({} bytes) is shorter than what was read ({}), so the reader sees a truncation",
            rewritten.len(),
            reader.cursor()
        );
        std::fs::write(&fx.parent_path, &rewritten).unwrap();
        let second = next_batch(&mut reader).await;
        assert_eq!(
            second,
            (rewritten.clone(), true, 0),
            "the next step reports a truncation, at offset 0"
        );
        assert_eq!(
            settle_parent(&fx, &mut check, &second).await,
            Some(TailExit::WorkflowTornDown),
            "the rewritten file's head carries the marker"
        );
    }

    /// `HeadWorkflowCheck` on its own: only a batch that begins at FILE
    /// offset 0 is the file's head, whatever batch of the tail it is.
    #[test]
    fn head_workflow_check_judges_only_an_offset_zero_batch() {
        let sid = "7e0b5d6a-9b8e-4f2c-a3d1-c1d9f0e7a2b4";
        let interactive = format!("{USER_LINE}{ASSISTANT_LINE}");
        let enqueue = queue_operation(sid, "enqueue", "2026-11-23T11:12:11.848Z");
        let workflow_head = format!("{enqueue}{USER_LINE}");

        let mut check = HeadWorkflowCheck::default();
        assert!(
            !check.judge(0, &interactive, false),
            "an interactive head at offset 0"
        );
        assert!(
            !check.judge(900, &enqueue, false),
            "a later enqueue at offset 900"
        );

        let mut fresh = HeadWorkflowCheck::default();
        assert!(
            !fresh.judge(900, &enqueue, false),
            "a fresh check's first batch, an enqueue at offset 900"
        );
        assert!(
            fresh.judge(0, &workflow_head, true),
            "a truncation's offset-0 batch carrying the marker"
        );
    }

    /// A tail revived from its parked cursor whose file is then rewritten
    /// (shorter) to a workflow head: its first batch was mid-file, and the
    /// truncation's batch begins at offset 0, so it is judged and torn down.
    /// A rule keyed on `TailStart::Start` would never judge this tail.
    #[tokio::test]
    async fn a_revived_tail_whose_file_is_rewritten_to_a_workflow_head_is_torn_down() {
        use crate::egress::test_support::pin;
        use crate::egress::{Flow, Level};
        let _ambient = crate::test_env::isolated_ambient();
        let _sync_on = pin(Flow::TranscriptSync, Level::On);
        let fx = sidechain_fixture(""); // the head is `USER_LINE`: interactive
        let _coord = registered(|| {
            fx.registrar
                .register_sniffed_session(&fx.parent, "Terminal 1", None)
        });

        let parked = std::fs::metadata(&fx.parent_path).unwrap().len();
        let mut reader = open_reader(&fx.parent_path, TailStart::At(parked), Duration::ZERO).await;
        append(&fx.parent_path, ASSISTANT_LINE);
        let first = next_batch(&mut reader).await;
        assert_eq!(
            first,
            (ASSISTANT_LINE.to_string(), false, parked),
            "an interactive append, mid-file"
        );
        let mut check = HeadWorkflowCheck::default();
        let before = sent(&fx).await;
        assert_eq!(
            settle_parent(&fx, &mut check, &first).await,
            None,
            "an interactive append is kept"
        );
        assert_eq!(
            sent(&fx).await - before,
            1,
            "a kept batch is sent by the tailer, so the count read below moves for a batch that reaches it"
        );

        let rewritten = queue_operation(&fx.parent, "enqueue", "2026-11-23T11:12:11.848Z");
        assert!(
            (rewritten.len() as u64) < reader.cursor(),
            "precondition: the rewrite ({} bytes) is shorter than what was read ({}), so the reader sees a truncation",
            rewritten.len(),
            reader.cursor()
        );
        std::fs::write(&fx.parent_path, &rewritten).unwrap();
        let second = next_batch(&mut reader).await;
        assert_eq!(
            second,
            (rewritten.clone(), true, 0),
            "the next step reports a truncation, at offset 0"
        );
        // Not the heartbeat: the kept first batch already took the parent's
        // 60 s heartbeat slot, so a batch wrongly handed to the tailer would
        // record none either. The sent-batch count is not throttled.
        let before = sent(&fx).await;
        assert_eq!(
            settle_parent(&fx, &mut check, &second).await,
            Some(TailExit::WorkflowTornDown),
            "the rewritten file's head carries the marker"
        );
        assert_eq!(
            sent(&fx).await - before,
            0,
            "a torn-down batch never reaches the tailer"
        );
    }

    #[tokio::test]
    async fn zero_idle_timeout_never_parks() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("never.jsonl");
        std::fs::write(&p, USER_LINE).unwrap();
        let mut reader = open_reader(&p, TailStart::Eof, Duration::ZERO).await;
        // Two full base ticks (+ jitter) with nothing appended: still waiting.
        let r = tokio::time::timeout(Duration::from_millis(2500), reader.next_step()).await;
        assert!(
            r.is_err(),
            "with idle_timeout = 0 the reader must still be waiting"
        );
    }

    #[tokio::test]
    async fn a_wake_delivers_the_append_before_the_fallback_tick_and_resets_idle() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("woken.jsonl");
        std::fs::write(&p, USER_LINE).unwrap();
        let wake = Arc::new(Notify::new());
        let mut reader = TailReader::open(
            "woken".into(),
            p.clone(),
            wake.clone(),
            Arc::new(Notify::new()),
            TailStart::Eof,
            Duration::from_secs(10),
        )
        .await
        .unwrap();
        {
            use std::io::Write;
            let mut f = std::fs::OpenOptions::new().append(true).open(&p).unwrap();
            f.write_all(ASSISTANT_LINE.as_bytes()).unwrap();
        }
        wake.notify_one();
        let started = Instant::now();
        let step = reader.next_step().await.unwrap();
        assert!(
            started.elapsed() < Duration::from_millis(700),
            "a wake must not wait for the 0.8–1.2 s fallback tick (took {:?})",
            started.elapsed()
        );
        assert_eq!(
            step,
            TailStep::Appended {
                bytes: ASSISTANT_LINE.to_string(),
                truncated: false,
                file_start: USER_LINE.len() as u64,
            }
        );
        assert!(
            reader.idle_exit(Instant::now()).is_none(),
            "growth resets the idle clock"
        );
    }

    #[tokio::test]
    async fn cancel_exits_immediately_with_cancelled() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("cancelled.jsonl");
        std::fs::write(&p, USER_LINE).unwrap();
        let cancel = Arc::new(Notify::new());
        let mut reader = TailReader::open(
            "cancelled".into(),
            p,
            Arc::new(Notify::new()),
            cancel.clone(),
            TailStart::Eof,
            Duration::from_secs(10),
        )
        .await
        .unwrap();
        cancel.notify_one();
        let step = tokio::time::timeout(Duration::from_millis(500), reader.next_step())
            .await
            .expect("cancel is immediate")
            .unwrap();
        assert_eq!(step, TailStep::Exit(TailExit::Cancelled));
    }

    #[tokio::test]
    async fn start_reads_existing_content_and_a_partial_line_is_held_back() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("start.jsonl");
        let partial = r#"{"type":"assistant","uuid":"a2""#;
        std::fs::write(&p, format!("{USER_LINE}{partial}")).unwrap();
        let mut reader = open_reader(&p, TailStart::Start, Duration::ZERO).await;
        let step = tokio::time::timeout(Duration::from_secs(3), reader.next_step())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            step,
            TailStep::Appended {
                bytes: USER_LINE.to_string(),
                truncated: false,
                file_start: 0,
            },
            "only the fully-terminated line is delivered"
        );
        assert_eq!(
            reader.cursor(),
            USER_LINE.len() as u64,
            "the cursor stops before the partial line so it is re-read once terminated"
        );
    }

    /// A transcript whose last line is unterminated — a session killed
    /// mid-write, exactly the dead file the park exists for — has bytes past
    /// the cursor on EVERY poll. Growth is measured against the last length
    /// seen, not against the cursor, so that file still idles and parks with
    /// its cursor before the fragment. (Finding 2 of the 2026-09-21 review:
    /// the first cut reset the idle clock on `len != cursor`, and such a file
    /// polled at the base tick forever.)
    #[tokio::test]
    async fn a_file_ending_in_a_partial_line_still_idles_and_parks_before_the_fragment() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("partial-tail.jsonl");
        let partial = r#"{"type":"assistant","uuid":"a3""#;
        std::fs::write(&p, format!("{USER_LINE}{partial}")).unwrap();
        let mut reader = open_reader(&p, TailStart::Start, Duration::from_secs(1)).await;
        // The complete line is delivered once...
        let step = tokio::time::timeout(Duration::from_secs(3), reader.next_step())
            .await
            .unwrap()
            .unwrap();
        assert!(matches!(step, TailStep::Appended { .. }));
        // ...and then, with only the fragment left, the reader parks within
        // the idle budget instead of re-reading the fragment every tick.
        let step = tokio::time::timeout(Duration::from_secs(3), reader.next_step())
            .await
            .expect("the reader must idle out, not poll the fragment forever")
            .unwrap();
        assert_eq!(
            step,
            TailStep::Exit(TailExit::Idle {
                cursor: USER_LINE.len() as u64,
                seen_len: (USER_LINE.len() + partial.len()) as u64,
            }),
            "parked at the cursor BEFORE the unterminated fragment, having seen the whole file"
        );
    }

    /// The exit closure's revive decision, on the fragment case (round-2
    /// finding 1): a file whose tail is an unterminated line parks with
    /// `cursor` before the fragment and `seen_len` at the fragment's end; the
    /// on-disk length equals `seen_len`, so NO synthetic revive — otherwise
    /// the file would park and revive once per idle timeout forever. A real
    /// append after the idle check (length past `seen_len`) DOES revive, a
    /// rewrite while parking (length below it) does too, and an unreadable
    /// length is UNKNOWN and revives nothing.
    #[test]
    fn a_fragment_tailed_file_stays_parked_and_only_real_movement_revives() {
        let cursor = USER_LINE.len() as u64;
        let seen_len = cursor + 27; // the unterminated fragment the tail saw
        assert!(
            !revive_after_park(seen_len, Some(seen_len)),
            "fragment: stays parked"
        );
        assert!(
            !revive_after_park(cursor, Some(cursor)),
            "clean EOF: stays parked"
        );
        assert!(
            revive_after_park(seen_len, Some(seen_len + 40)),
            "append after the idle check"
        );
        assert!(
            revive_after_park(seen_len, Some(3)),
            "rewritten shorter while parking"
        );
        assert!(
            !revive_after_park(seen_len, None),
            "unreadable length is UNKNOWN"
        );
    }

    /// And the reader side of the same contract: the fragment file's Idle
    /// exit reports `seen_len` == the on-disk length, which is what makes the
    /// closure above leave it parked.
    #[tokio::test]
    async fn a_fragment_tailed_idle_exit_reports_the_on_disk_length_as_seen() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("fragment-seen.jsonl");
        let partial = r#"{"type":"assistant","uuid":"a4""#;
        std::fs::write(&p, format!("{USER_LINE}{partial}")).unwrap();
        let mut reader = open_reader(&p, TailStart::Start, Duration::from_secs(1)).await;
        let _ = tokio::time::timeout(Duration::from_secs(3), reader.next_step())
            .await
            .unwrap()
            .unwrap();
        let step = tokio::time::timeout(Duration::from_secs(3), reader.next_step())
            .await
            .unwrap()
            .unwrap();
        let on_disk = std::fs::metadata(&p).unwrap().len();
        match step {
            TailStep::Exit(TailExit::Idle { cursor, seen_len }) => {
                assert_eq!(cursor, USER_LINE.len() as u64);
                assert_eq!(seen_len, on_disk);
                assert!(!revive_after_park(seen_len, Some(on_disk)));
            }
            other => panic!("expected an idle exit, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn a_parked_cursor_past_a_rewritten_file_resets_to_zero_and_flags_truncation() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("rewritten.jsonl");
        std::fs::write(&p, USER_LINE).unwrap();
        // Parked at 500 (a longer earlier life), file since rewritten shorter.
        let mut reader = open_reader(&p, TailStart::At(500), Duration::ZERO).await;
        let step = tokio::time::timeout(Duration::from_secs(3), reader.next_step())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            step,
            TailStep::Appended {
                bytes: USER_LINE.to_string(),
                truncated: true,
                file_start: 0,
            }
        );
        assert_eq!(reader.cursor(), USER_LINE.len() as u64);
    }

    #[tokio::test]
    async fn three_consecutive_metadata_failures_park_instead_of_polling_forever() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("deleted.jsonl");
        std::fs::write(&p, USER_LINE).unwrap();
        // idle_timeout = 0 so the ONLY way out is the metadata streak.
        let mut reader = open_reader(&p, TailStart::Eof, Duration::ZERO).await;
        std::fs::remove_file(&p).unwrap();
        // Three ticks at ≤ 1.2 s each.
        let step = tokio::time::timeout(Duration::from_secs(5), reader.next_step())
            .await
            .expect("three failed polls must park the tail within 5 s")
            .unwrap();
        assert_eq!(
            step,
            TailStep::Exit(TailExit::Idle {
                cursor: USER_LINE.len() as u64,
                seen_len: USER_LINE.len() as u64,
            })
        );
    }

    #[test]
    fn tail_config_from_settings_maps_seconds_and_keeps_zero() {
        let cfg = TailConfig::from(&TranscriptWatcherSettings {
            tail_idle_timeout_secs: 0,
            tail_parked_retention_secs: 30,
        });
        assert_eq!(cfg.idle_timeout, Duration::ZERO);
        assert_eq!(cfg.parked_retention, Duration::from_secs(30));
        let default = TailConfig::from(&TranscriptWatcherSettings::default());
        assert_eq!(default.idle_timeout, Duration::from_secs(600));
        assert_eq!(default.parked_retention, Duration::from_secs(86_400));
    }
}
