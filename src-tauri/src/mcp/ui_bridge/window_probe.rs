//! Bounded access to Tauri window geometry getters.
//!
//! # Why this module exists
//!
//! `WebviewWindow::scale_factor()` / `inner_position()` / `inner_size()` /
//! `title()` look like cheap field reads. They are not. Each one posts a
//! message to the **tao event loop** and then blocks the calling thread on
//! `std::sync::mpsc::Receiver::recv()` **with no timeout**
//! (`tauri-runtime-wry` `window_getter!` → `getter!`). `send_user_message`
//! only short-circuits when it is already on the main thread; from any other
//! thread it posts and waits.
//!
//! So when the event loop stops pumping — which is exactly the dead- or
//! hung-webview condition the runner is trying to *diagnose* at that moment —
//! every one of these getters blocks forever.
//!
//! # Why that was categorically worse than an unbounded `spawn_blocking`
//!
//! These were being called directly from `async fn`s served on Tauri's shared
//! multi-threaded runtime (`tauri::async_runtime`, which hosts the whole MCP
//! HTTP API). A *synchronous* block inside an async task **consumes a tokio
//! worker thread**, and that pool is `num_cpus` — not the 512-thread blocking
//! pool. After `num_cpus` concurrent captures against a wedged event loop the
//! runtime has no workers left, and every route, every background task, and
//! the coord-mcp proxy served on this process go silent together.
//!
//! An `.await`ed `spawn_blocking` handle, by contrast, **yields** its worker.
//! That is the same argument the PG pool comment makes about `pool.get()`:
//! parking on a semaphore is fine, blocking a worker is not.
//!
//! # What this module does about it
//!
//! [`geometry`] and [`inner_size`] move the getters onto the blocking pool and
//! wrap them in a timeout. Two things follow, and the second is a real
//! limitation worth stating plainly:
//!
//! 1. The **caller's** worker is never blocked — it awaits a `JoinHandle` and
//!    yields. The runtime keeps serving. This is the property that matters.
//! 2. The blocking-pool thread doing the getter **is still stuck** until the
//!    event loop recovers; the timeout frees the caller, not the thread.
//!    There is no cancellation-safe Tauri getter to call instead, so this is
//!    the best available bound. It trades a `num_cpus`-sized pool for a
//!    512-sized one and converts an unbounded hang into a typed error — it
//!    does not make the underlying getter interruptible.
//!
//! Callers degrade on [`WindowProbeError`] exactly as they already degraded on
//! the `Result`/`Option` these getters return, so a wedged event loop now
//! produces a fast, logged, partial answer instead of a parked worker.

use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use qontinui_runner_lib::wedge_diagnostics::spawn_blocking_tracked;
use tauri::WebviewWindow;
use tokio::sync::watch;
use tracing::warn;

/// How long to wait for the event loop to answer a geometry getter.
///
/// Deliberately shorter than the 5 s `CapturePreview` bound in
/// [`super::screenshots`]: this is a handful of round-trips to a *healthy*
/// event loop (microseconds), so 3 s is already ~6 orders of magnitude of
/// headroom. The only case that reaches the timeout is a genuinely stuck loop,
/// and there the whole point is to give up quickly.
pub const WINDOW_GETTER_TIMEOUT: Duration = Duration::from_secs(3);

/// Why a bounded window getter did not produce a value.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WindowProbeError {
    /// The event loop did not answer within [`WINDOW_GETTER_TIMEOUT`].
    ///
    /// This is the diagnostic signal: it means the tao event loop is not
    /// pumping, which is itself strong evidence about *why* the caller was
    /// asked for a diagnostic capture in the first place.
    EventLoopUnresponsive,
    /// The blocking task was cancelled or panicked.
    TaskFailed(String),
}

impl std::fmt::Display for WindowProbeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::EventLoopUnresponsive => write!(
                f,
                "window event loop did not respond within {:?} — the UI thread is wedged",
                WINDOW_GETTER_TIMEOUT
            ),
            Self::TaskFailed(e) => write!(f, "window geometry probe task failed: {e}"),
        }
    }
}

/// Everything the capture paths need from a window, fetched in one bounded
/// hop.
///
/// Batched deliberately: each field is a separate event-loop round-trip, so
/// fetching them together behind ONE timeout means a wedged loop costs one
/// wait instead of four sequential ones.
#[derive(Debug, Clone, PartialEq)]
pub struct WindowGeometry {
    pub scale: f64,
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
    pub title: String,
}

/// Fetch the full geometry set under a single [`WINDOW_GETTER_TIMEOUT`].
///
/// Per-field fallbacks (`unwrap_or`) are preserved from the original call
/// sites — an individual getter returning `Err` is a different, benign
/// condition from the event loop being wedged, and only the latter produces
/// [`WindowProbeError`].
pub async fn geometry(window: &WebviewWindow) -> Result<WindowGeometry, WindowProbeError> {
    let window = window.clone();
    let handle = spawn_blocking_tracked(move || {
        let scale = window.scale_factor().unwrap_or(1.0);
        let pos = window.inner_position().unwrap_or_default();
        let size = window.inner_size().unwrap_or_default();
        let title = window
            .title()
            .unwrap_or_else(|_| "Qontinui Runner".to_string());
        WindowGeometry {
            scale,
            x: pos.x,
            y: pos.y,
            width: size.width,
            height: size.height,
            title,
        }
    });

    match tokio::time::timeout(WINDOW_GETTER_TIMEOUT, handle).await {
        Ok(Ok(geometry)) => Ok(geometry),
        Ok(Err(join_err)) => Err(WindowProbeError::TaskFailed(join_err.to_string())),
        Err(_elapsed) => Err(WindowProbeError::EventLoopUnresponsive),
    }
}

/// Bounded `inner_size()` for callers that need only the physical size.
///
/// Returns `Ok(None)` when the getter itself failed but the event loop DID
/// answer — the same "no size available, carry on" signal the bare
/// `.ok()` produced before, kept distinct from a wedged loop.
pub async fn inner_size(
    window: &WebviewWindow,
) -> Result<Option<tauri::PhysicalSize<u32>>, WindowProbeError> {
    let window = window.clone();
    let handle = spawn_blocking_tracked(move || window.inner_size().ok());

    match tokio::time::timeout(WINDOW_GETTER_TIMEOUT, handle).await {
        Ok(Ok(size)) => Ok(size),
        Ok(Err(join_err)) => Err(WindowProbeError::TaskFailed(join_err.to_string())),
        Err(_elapsed) => Err(WindowProbeError::EventLoopUnresponsive),
    }
}

/// Bounded `scale_factor()`, for callers that need only the scale.
pub async fn scale_factor(window: &WebviewWindow) -> Result<f64, WindowProbeError> {
    let window = window.clone();
    let handle = spawn_blocking_tracked(move || window.scale_factor().unwrap_or(1.0));

    match tokio::time::timeout(WINDOW_GETTER_TIMEOUT, handle).await {
        Ok(Ok(scale)) => Ok(scale),
        Ok(Err(join_err)) => Err(WindowProbeError::TaskFailed(join_err.to_string())),
        Err(_elapsed) => Err(WindowProbeError::EventLoopUnresponsive),
    }
}

/// A getter that runs at most once at a time. Whoever asks while it runs waits
/// for the same answer.
///
/// A timeout frees the caller, not the thread: that one stays parked in the
/// getter until the event loop answers. With a getter per request, a hanging
/// window would cost one thread per poll of `/health`. Shared, it costs one in
/// all, and everybody is told the same thing at the same moment.
pub struct SharedProbe<T: 'static>(Mutex<Option<Flight<T>>>);

/// A getter that is running.
struct Flight<T> {
    /// Monotonic: a changed system clock must not make a probe look old.
    since: Instant,
    answer: watch::Receiver<Option<T>>,
}

/// The running getter's own side of its [`Flight`]. It frees the place when it is
/// dropped, so also when the getter panics or the runtime drops the task before
/// it ran. The sender is a field, and fields are dropped after `drop` has run:
/// whoever learns that there is no answer finds the place free.
struct Landing<T: 'static> {
    probe: &'static SharedProbe<T>,
    answer: watch::Sender<Option<T>>,
}

impl<T> Drop for Landing<T> {
    fn drop(&mut self) {
        *self.probe.flight() = None;
    }
}

impl<T: Clone + Send + Sync + 'static> SharedProbe<T> {
    /// The answer of the running getter, or of `getter` when none is running.
    ///
    /// `bound` counts from the start of the getter that answers, so a request
    /// that joins late waits for the rest only, and one that finds a getter
    /// parked past the bound is answered at once.
    pub async fn ask(
        &'static self,
        bound: Duration,
        getter: impl FnOnce() -> T + Send + 'static,
    ) -> Result<T, WindowProbeError> {
        let (since, mut answer, landing) = self.join_or_start();
        if let Some(landing) = landing {
            // Outside the lock: a runtime that is shutting down drops the task
            // here, and the landing then takes that lock.
            spawn_blocking_tracked(move || {
                let value = getter();
                // The place first: who asks after this answer gets a new one.
                let answer = landing.answer.clone();
                drop(landing);
                answer.send_replace(Some(value));
            });
        }
        let rest = bound.saturating_sub(since.elapsed());
        let answered = tokio::time::timeout(rest, answer.wait_for(Option::is_some)).await;
        match answered {
            Ok(Ok(value)) => value
                .clone()
                .ok_or_else(|| WindowProbeError::TaskFailed("no answer".to_string())),
            Ok(Err(_closed)) => Err(WindowProbeError::TaskFailed(
                "the getter ended without an answer".to_string(),
            )),
            Err(_elapsed) => Err(WindowProbeError::EventLoopUnresponsive),
        }
    }

    /// The running getter, or a new place with the landing of the getter that
    /// the caller has to start.
    fn join_or_start(&'static self) -> (Instant, watch::Receiver<Option<T>>, Option<Landing<T>>) {
        let mut flight = self.flight();
        if let Some(running) = flight.as_ref() {
            return (running.since, running.answer.clone(), None);
        }
        let (sender, answer) = watch::channel(None);
        let since = Instant::now();
        *flight = Some(Flight {
            since,
            answer: answer.clone(),
        });
        let landing = Landing {
            probe: self,
            answer: sender,
        };
        (since, answer, Some(landing))
    }
}

impl<T> SharedProbe<T> {
    pub const fn new() -> Self {
        Self(Mutex::new(None))
    }

    fn flight(&self) -> MutexGuard<'_, Option<Flight<T>>> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// Ask the window through `probe`, for at most [`WINDOW_GETTER_TIMEOUT`].
///
/// While the health monitor already knows that the window thread hangs, no
/// getter is started at all.
pub async fn ask_window<T: Clone + Send + Sync + 'static>(
    probe: &'static SharedProbe<T>,
    getter: impl FnOnce() -> T + Send + 'static,
) -> Result<T, WindowProbeError> {
    if crate::ui_error::native_ui_probe_verdict() == Some(true) {
        return Err(WindowProbeError::EventLoopUnresponsive);
    }
    probe.ask(WINDOW_GETTER_TIMEOUT, getter).await
}

/// Bounded `is_visible()` of the MAIN window; the probe is shared, so another
/// window needs its own.
///
/// `Ok(None)` = the loop answered, but the getter itself failed.
pub async fn is_visible(window: &WebviewWindow) -> Result<Option<bool>, WindowProbeError> {
    static VISIBLE: SharedProbe<Option<bool>> = SharedProbe::new();
    let window = window.clone();
    ask_window(&VISIBLE, move || window.is_visible().ok()).await
}

/// Bounded `url()` of the MAIN window, with the meaning of [`is_visible`].
pub async fn url(window: &WebviewWindow) -> Result<Option<String>, WindowProbeError> {
    static URL: SharedProbe<Option<String>> = SharedProbe::new();
    let window = window.clone();
    ask_window(&URL, move || window.url().ok().map(|u| u.to_string())).await
}

/// Whether the main window is visible, and its address, as the diagnostics
/// routes show them: `false` and `"unknown"` when there is no answer.
pub async fn visible_and_url(window: Option<&WebviewWindow>) -> (bool, String) {
    let Some(window) = window else {
        return (false, "unknown".to_string());
    };
    let (visible, url) = tokio::join!(is_visible(window), url(window));
    if let Some(error) = visible.as_ref().err().or(url.as_ref().err()) {
        warn!("UI Bridge diagnostics: {error}");
    }
    (
        visible.ok().flatten().unwrap_or(false),
        url.ok().flatten().unwrap_or_else(|| "unknown".to_string()),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{mpsc, Arc};

    /// A probe of the test's own; the real ones live as long as the process.
    fn probe<T>() -> &'static SharedProbe<T> {
        Box::leak(Box::new(SharedProbe::new()))
    }

    const LONG: Duration = Duration::from_secs(30);

    #[tokio::test]
    async fn overlapping_requests_to_a_healthy_window_share_one_answer() {
        let probe = probe();
        let getters = Arc::new(AtomicUsize::new(0));
        let asked = Instant::now();
        let asks = (0..10).map(|_| {
            let getters = Arc::clone(&getters);
            probe.ask(LONG, move || {
                getters.fetch_add(1, Ordering::SeqCst);
                std::thread::sleep(Duration::from_millis(50));
                Some(true)
            })
        });
        let answers = futures::future::join_all(asks).await;
        assert_eq!(answers, vec![Ok(Some(true)); 10]);
        assert_eq!(getters.load(Ordering::SeqCst), 1);
        assert!(asked.elapsed() < LONG / 2, "nobody waits out the bound");
    }

    #[tokio::test]
    async fn a_window_that_does_not_answer_is_reported_by_all_who_ask() {
        let probe = probe();
        let getters = Arc::new(AtomicUsize::new(0));
        let (release, released) = mpsc::channel::<()>();
        let bound = Duration::from_millis(200);
        let parked = Arc::clone(&getters);
        let first = probe.ask(bound, move || {
            parked.fetch_add(1, Ordering::SeqCst);
            let _ = released.recv();
            1
        });
        let other = || {
            let getters = Arc::clone(&getters);
            move || getters.fetch_add(1, Ordering::SeqCst)
        };
        let answers = tokio::join!(first, probe.ask(bound, other()), probe.ask(bound, other()));
        let unresponsive = Err(WindowProbeError::EventLoopUnresponsive);
        assert_eq!(answers.0, unresponsive);
        assert_eq!(answers.1, unresponsive);
        assert_eq!(answers.2, unresponsive);

        // Past the bound nobody waits again, however long the own bound is.
        let asked = Instant::now();
        assert_eq!(probe.ask(bound, other()).await, unresponsive);
        assert!(asked.elapsed() < bound);
        assert_eq!(
            getters.load(Ordering::SeqCst),
            1,
            "one parked thread in all"
        );

        // The window answers again, so the next one asks it anew.
        let joined = tokio::spawn(probe.ask(LONG, || 2));
        tokio::task::yield_now().await;
        drop(release);
        assert!(matches!(joined.await, Ok(Ok(1 | 2))));
        assert_eq!(probe.ask(LONG, || 3).await, Ok(3));
    }

    #[tokio::test]
    async fn a_panic_in_the_getter_does_not_end_later_probes() {
        let probe = probe::<u32>();
        for _ in 0..2 {
            let answer = probe.ask(LONG, || panic!("on purpose")).await;
            assert!(matches!(answer, Err(WindowProbeError::TaskFailed(_))));
        }
        // Also when the one who asked has gone before it panicked.
        let (release, released) = mpsc::channel::<()>();
        let gave_up = probe
            .ask(Duration::from_millis(20), move || {
                let _ = released.recv();
                panic!("on purpose")
            })
            .await;
        assert_eq!(gave_up, Err(WindowProbeError::EventLoopUnresponsive));
        drop(release);
        let waited = Instant::now();
        while probe.flight().is_some() && waited.elapsed() < LONG {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        assert_eq!(probe.ask(LONG, || 7).await, Ok(7));
    }

    /// The clock of the system can jump, so it must not take part: neither here
    /// nor in the handler that used to keep the age of the getter.
    #[test]
    fn the_age_of_a_probe_does_not_come_from_the_system_clock() {
        let source = include_str!("window_probe.rs");
        let (code, _tests) = source.split_once("#[cfg(test)]").expect("the tests");
        assert!(code.contains("since: Instant"));
        assert!(!code.contains("SystemTime"));
        let handlers = include_str!("../../mcp_api.rs");
        assert!(!handlers.contains("fn window_getter_"));
    }

    /// An untimed getter in an `async fn` holds a worker for as long as the
    /// window hangs, and with enough requests the whole HTTP API.
    #[test]
    fn the_diagnostics_ask_the_window_through_the_probe_only() {
        for (file, source) in [
            ("request.rs", include_str!("request.rs")),
            ("errors.rs", include_str!("errors.rs")),
            ("mcp_api.rs", include_str!("../../mcp_api.rs")),
        ] {
            assert!(!source.contains(".is_visible()"), "{file}");
            assert!(!source.contains("w.url()"), "{file}");
        }
    }

    /// "Nobody looked" is no answer: `/health` would have to render it as fine.
    #[test]
    fn every_probe_error_is_an_answer() {
        fn is_a_real_answer(e: &WindowProbeError) -> bool {
            match e {
                WindowProbeError::EventLoopUnresponsive => true,
                WindowProbeError::TaskFailed(_) => true,
            }
        }
        assert!(is_a_real_answer(&WindowProbeError::EventLoopUnresponsive));
        assert!(is_a_real_answer(&WindowProbeError::TaskFailed("x".into())));
    }

    /// The timeout must stay well under the caller-visible budgets that wrap
    /// it — the 5 s `CapturePreview` bound and the supervisor's health probe.
    /// If someone raises this to "be safe", the bound stops bounding.
    #[test]
    fn getter_timeout_is_shorter_than_the_capture_preview_bound() {
        assert!(
            WINDOW_GETTER_TIMEOUT < Duration::from_secs(5),
            "WINDOW_GETTER_TIMEOUT must stay below the 5s CapturePreview bound, \
             or a wedged event loop outlives the capture timeout that exists to \
             contain it"
        );
    }

    #[test]
    fn unresponsive_error_names_the_wedge_not_a_generic_timeout() {
        // The message is load-bearing: it is what tells an operator reading
        // the log that the UI thread is the problem, rather than the capture.
        let msg = WindowProbeError::EventLoopUnresponsive.to_string();
        assert!(msg.contains("wedged"), "unexpected message: {msg}");
        assert!(msg.contains("event loop"), "unexpected message: {msg}");
    }

    #[test]
    fn task_failure_is_distinct_from_an_unresponsive_loop() {
        // Callers branch on this: a join failure is a bug in us, an
        // unresponsive loop is a diagnosis of the webview.
        assert_ne!(
            WindowProbeError::TaskFailed("boom".into()),
            WindowProbeError::EventLoopUnresponsive
        );
    }
}
