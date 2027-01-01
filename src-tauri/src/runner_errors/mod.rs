//! The runner's list of its own errors: one entry per different error, however
//! often it is logged.
//!
//! - [`kind`]: which error is this one? Pure.
//! - [`capture`]: from an `error!` call to the list's file.
//! - [`window`]: an error of the runner's own window.
//! - [`crash`]: what an earlier process ended in.
//! - [`ledger`]: what is remembered about each, and the limits. Pure but for
//!   reading and writing its file.
//! - [`fixes`]: which errors this build contains a fix for.
//! - [`standing`]: is an error to be reported now? Pure.
//! - [`report`]: what a report says.
//! - [`sender`]: who may send, what coord knows, and the sending.
//! - [`words`]: an error in plain words.
//! - [`routes`]: the list over HTTP.
//!
//! Plan `2026-12-30-runner-errors-start-their-own-investigation`.

pub mod capture;
pub mod crash;
pub mod fixes;
pub mod kind;
pub mod ledger;
pub mod report;
pub mod routes;
pub mod sender;
pub mod standing;
pub mod window;
pub mod words;

use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};
use std::time::Duration;

use chrono::{DateTime, Utc};
use qontinui_runner_lib::wedge_diagnostics::spawn_blocking_tracked;
use qontinui_runner_lib::worker_supervisor;

use capture::{CaptureLayer, Inbox, Recorder};
use crash::Ended;
use ledger::Build;

const TICK: Duration = Duration::from_secs(1);
/// A process that ends does not wait longer than this for its last errors.
const FLUSH_WITHIN: Duration = Duration::from_secs(2);

static INBOX: OnceLock<Arc<Inbox>> = OnceLock::new();
static RECORDER: Mutex<Option<Recorder>> = Mutex::new(None);
/// Unix milliseconds; 0: not yet.
static LAST_RAN_AT: AtomicI64 = AtomicI64::new(0);

/// When this process began to record.
static STARTED: OnceLock<DateTime<Utc>> = OnceLock::new();

fn started_at() -> Option<DateTime<Utc>> {
    STARTED.get().copied()
}

/// A panic while it was held must not end the recording.
fn recorder() -> MutexGuard<'static, Option<Recorder>> {
    RECORDER
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// The layer that hears every `error!`. Nothing is written before
/// [`spawn_recorder`] or [`flush_blocking`].
pub fn capture_layer() -> CaptureLayer {
    let inbox = INBOX.get_or_init(|| {
        STARTED.get_or_init(Utc::now);
        let (inbox, receive) = Inbox::new();
        let dir = crate::instance::scope_path(&qontinui_runner_lib::ambient::runner_dir_or_cwd());
        *recorder() = Some(Recorder::new(
            inbox.clone(),
            receive,
            Build::running(),
            &dir,
            crate::logging::get_crash_dump_dir(),
        ));
        inbox
    });
    CaptureLayer::new(inbox.clone())
}

fn tick(write_now: bool) {
    let now = Utc::now();
    if let Some(recorder) = recorder().as_mut() {
        recorder.tick(now, write_now);
        LAST_RAN_AT.store(now.timestamp_millis(), Ordering::Relaxed);
        routes::publish(recorder, now);
    }
}

fn last_ran_at() -> Option<DateTime<Utc>> {
    let at = LAST_RAN_AT.load(Ordering::Relaxed);
    DateTime::from_timestamp_millis(at).filter(|_| at != 0)
}

/// Empty the queue every second, on the runtime this is called on.
pub fn spawn_recorder() {
    worker_supervisor::spawn_supervised("runner_errors.recorder", || async {
        let mut clock = tokio::time::interval(TICK);
        clock.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            clock.tick().await;
            // A panic goes to the supervisor, which starts this again.
            if let Err(e) = spawn_blocking_tracked(|| tick(false)).await {
                if let Ok(panic) = e.try_into_panic() {
                    std::panic::resume_unwind(panic);
                }
            }
        }
    });
}

/// Write what was logged, before the process ends. Works without
/// [`spawn_recorder`], and waits two seconds at most.
pub fn flush_blocking() {
    flush_after(|_| {});
}

/// The same when a panic, which is logged already, ends the process.
pub fn died_of_panic() {
    flush_after(|recorder| {
        recorder.list.died_of_panic = Some(Utc::now());
        recorder.changed = true;
    });
}

fn flush_after(last: fn(&mut Recorder)) {
    let (done, wait) = std::sync::mpsc::channel();
    let flush = move || {
        if let Some(recorder) = recorder().as_mut() {
            last(recorder);
        }
        tick(true);
        let _ = done.send(());
    };
    let flushing = std::thread::Builder::new()
        .name("runner-errors".into())
        .spawn(flush);
    if flushing.is_ok() {
        let _ = wait.recv_timeout(FLUSH_WITHIN);
    }
}

/// How the run before this one ended, when it did not stop cleanly.
pub fn ended(end: Ended) {
    if let Some(recorder) = recorder().as_mut() {
        recorder.ended = Some(end);
    }
}

/// Read the list, away from the async threads: the recorder holds it while it
/// writes the file.
async fn with_recorder<T: Send + 'static>(
    read: impl FnOnce(Option<&Recorder>) -> T + Send + 'static,
) -> Option<T> {
    let work = move || read(recorder().as_ref());
    spawn_blocking_tracked(work).await.ok()
}
