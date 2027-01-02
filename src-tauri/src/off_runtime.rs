//! Timeouts that do not depend on the runtime they are protecting.
//!
//! ## Why this module exists
//!
//! Iteration 14 bounded the transcript scan's waits with
//! [`tokio::time::timeout`] and shipped it as the fix for a three-stage wedge.
//! Iteration 15 then reproduced the same wedge 3/3 on that build: the fix was
//! **inert**.
//!
//! The reason is structural, not a coding slip. `tokio::time::timeout` is
//! driven by the runtime's *time driver*, and the time driver only advances
//! when a worker thread runs the scheduler loop. When every worker is blocked
//! **inside synchronous code** — a `std::sync::Mutex`, an inline filesystem
//! walk, a blocking channel — no worker ever reaches the scheduler, the timer
//! wheel never turns, and the timeout never fires. It is disabled by exactly
//! the condition it exists to guard.
//!
//! Observed on 2026-08-23/24: three reproductions, every HTTP route hanging,
//! and **neither** the 20s leader give-up WARN nor the follower give-up WARN
//! in any of the three logs. A bound that never fires is not a bound.
//!
//! ## The pattern
//!
//! Measure the deadline on a **dedicated OS thread**, using
//! [`std::sync::mpsc::Receiver::recv_timeout`] — the OS scheduler runs that
//! thread whether or not tokio is healthy. When the deadline expires, the
//! thread fires a [`tokio::sync::oneshot`], which *wakes* the waiting task.
//! Waking needs no time driver: it hands the task straight to the scheduler.
//!
//! The module's own test at
//! [`transcript`](crate::commands::transcript) already used this shape (a std
//! channel measured from outside the runtime) to prove the runtime was alive;
//! iteration 14 simply never moved the production path onto it.
//!
//! ## Reading a fired deadline
//!
//! If the runtime is *so* far gone that even the wakeup cannot be serviced,
//! the caller stays parked — but it stays parked having already been told, and
//! nothing else in the process is holding a lock on its behalf. That is the
//! most a bound can promise from inside a dying process; the point is that the
//! promise no longer depends on the sick subsystem.

use std::sync::mpsc::{channel, RecvTimeoutError, Sender};
use std::time::Duration;
use tokio::sync::oneshot;

/// A deadline that fires from outside the tokio runtime.
///
/// Await it in a [`tokio::select!`] alongside the work you are bounding. It
/// resolves when `after` has elapsed, regardless of whether the runtime's time
/// driver is still turning.
///
/// Dropping the returned future cancels the deadline thread promptly (the
/// keep-alive `Sender` is dropped, so the thread's `recv_timeout` returns
/// `Disconnected` immediately rather than sleeping out the full duration).
pub struct OffRuntimeDeadline {
    rx: oneshot::Receiver<()>,
    /// Held only to keep the deadline thread's channel connected. Dropping
    /// `self` drops this, which wakes the thread out of `recv_timeout` at once.
    _cancel: Sender<()>,
}

impl std::future::Future for OffRuntimeDeadline {
    type Output = ();

    fn poll(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Self::Output> {
        // A dropped sender (thread failed to spawn) resolves immediately — a
        // deadline we cannot measure must fail CLOSED, i.e. give up, never
        // wait forever.
        match std::pin::Pin::new(&mut self.rx).poll(cx) {
            std::task::Poll::Ready(_) => std::task::Poll::Ready(()),
            std::task::Poll::Pending => std::task::Poll::Pending,
        }
    }
}

/// Start a deadline measured on its own OS thread.
///
/// **This is the whole point of the module**: `recv_timeout` is serviced by the
/// OS scheduler, so the bound fires even when every tokio worker is parked in
/// synchronous code and the time driver has stopped.
pub fn deadline(after: Duration) -> OffRuntimeDeadline {
    let (fire_tx, fire_rx) = oneshot::channel::<()>();
    // `cancel_tx` lives in the returned struct; the thread blocks on the
    // matching receiver, so the deadline is (a) `after`, or (b) "the waiter
    // went away", whichever comes first.
    let (cancel_tx, cancel_rx) = channel::<()>();

    let spawned = std::thread::Builder::new()
        .name("off-runtime-deadline".to_string())
        .spawn(move || {
            // The bound. Measured by the OS, not by tokio.
            match cancel_rx.recv_timeout(after) {
                Err(RecvTimeoutError::Timeout) => {
                    // Deadline reached — wake the waiter.
                    let _ = fire_tx.send(());
                }
                // Waiter dropped (or sent): nothing to report.
                Ok(()) | Err(RecvTimeoutError::Disconnected) => {}
            }
        });

    if let Err(e) = &spawned {
        // Cannot measure the deadline. This fails CLOSED for free: a failed
        // `Builder::spawn` drops the closure, which drops `fire_tx`, so the
        // receiver resolves immediately and the caller degrades now rather
        // than waiting on a bound nobody is holding.
        tracing::warn!(
            error = %e,
            "off_runtime: could not start a deadline thread — the bounded wait will give up \
             immediately rather than run unbounded"
        );
    }

    OffRuntimeDeadline {
        rx: fire_rx,
        _cancel: cancel_tx,
    }
}

/// Run blocking `work` on an OS thread of its own and await the result.
///
/// For the steps that bring a sick runner back. `spawn_blocking` keeps them off
/// the async workers, but it queues them behind everything else in the blocking
/// pool, and a runner that needs recovering is often one whose pool is full: on
/// 2027-01-02, 508 transcript writers waiting for one lock held all 512 threads,
/// and a UI recovery stayed queued for over five minutes with no window.
///
/// Only for rare, single-flight work. Nothing bounds the number of threads.
/// `what` names the work in the error: the thread could not start, or `work`
/// panicked.
pub async fn on_own_thread<R: Send + 'static>(
    what: &str,
    work: impl FnOnce() -> R + Send + 'static,
) -> Result<R, String> {
    if crate::window_thread::fault("rec-e") {
        return qontinui_runner_lib::wedge_diagnostics::spawn_blocking_tracked(work)
            .await
            .map_err(|_| format!("{what} panicked"));
    }
    let (done_tx, done_rx) = oneshot::channel::<R>();
    std::thread::Builder::new()
        .name("off-runtime-job".to_string())
        .spawn(move || {
            // The waiter may be gone; the work is done either way.
            let _ = done_tx.send(work());
        })
        .map_err(|e| format!("{what}: no thread could be started: {e}"))?;
    done_rx.await.map_err(|_| format!("{what} panicked"))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// With every blocking thread of the runtime taken, `spawn_blocking` cannot
    /// run, and this must. The pool job is checked first, so a pool that was not
    /// really full cannot pass the test.
    #[test]
    fn work_on_its_own_thread_runs_while_the_blocking_pool_is_full() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .max_blocking_threads(1)
            .build()
            .expect("runtime");
        rt.block_on(async {
            let (free_tx, free_rx) = channel::<()>();
            let (taken_tx, taken_rx) = oneshot::channel::<()>();
            let holder = tokio::task::spawn_blocking(move || {
                let _ = taken_tx.send(());
                let _ = free_rx.recv();
            });
            taken_rx.await.expect("the pool's only thread is taken");
            let queued = tokio::task::spawn_blocking(|| ());

            let got = tokio::time::timeout(Duration::from_secs(30), on_own_thread("probe", || 7))
                .await
                .expect("it waited for the full pool");
            assert_eq!(got, Ok(7));
            assert!(!queued.is_finished(), "the pool was not full");

            drop(free_tx);
            holder.await.expect("holder");
            queued.await.expect("queued");
        });
    }

    #[test]
    fn a_panic_on_its_own_thread_is_an_error_that_names_the_work() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .build()
            .expect("runtime");
        let got: Result<(), String> = rt.block_on(on_own_thread("the probe", || {
            panic!("expected by this test")
        }));
        assert_eq!(got, Err("the probe panicked".to_string()));
    }
    use std::future::Future;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, Condvar, Mutex as StdMutex};
    use std::task::{Context, Poll, Wake, Waker};

    /// A three-line executor with NO tokio runtime behind it.
    ///
    /// This is what makes the first test honest. Driving the deadline on a
    /// tokio runtime would prove nothing — a healthy runtime turns the timer
    /// wheel, so `tokio::time::timeout` would pass too. Here there is no
    /// runtime in the process at all: anything that needs the tokio timer
    /// cannot resolve, and a bound that *does* resolve has proved it is
    /// measured somewhere else.
    struct BlockWaker {
        woken: StdMutex<bool>,
        cv: Condvar,
    }

    impl Wake for BlockWaker {
        fn wake(self: Arc<Self>) {
            self.wake_by_ref();
        }
        fn wake_by_ref(self: &Arc<Self>) {
            *self.woken.lock().unwrap_or_else(|e| e.into_inner()) = true;
            self.cv.notify_all();
        }
    }

    /// Drive `fut` to completion outside any async runtime, giving up after
    /// `cap`. Returns whether the future completed.
    fn drive_without_runtime<F: Future>(fut: F, cap: Duration) -> bool {
        let mut fut = Box::pin(fut);
        let w = Arc::new(BlockWaker {
            woken: StdMutex::new(false),
            cv: Condvar::new(),
        });
        let waker: Waker = w.clone().into();
        let mut cx = Context::from_waker(&waker);
        let start = std::time::Instant::now();
        loop {
            if fut.as_mut().poll(&mut cx).is_ready() {
                return true;
            }
            let remaining = match cap.checked_sub(start.elapsed()) {
                Some(r) if !r.is_zero() => r,
                _ => return false,
            };
            let mut woken = w.woken.lock().unwrap_or_else(|e| e.into_inner());
            if !*woken {
                let (g, _) =
                    w.cv.wait_timeout(woken, remaining)
                        .unwrap_or_else(|e| e.into_inner());
                woken = g;
            }
            *woken = false;
        }
    }

    /// **The property the whole module exists for.** The bound fires with no
    /// tokio runtime anywhere in the process — therefore it cannot be
    /// depending on the runtime it is meant to protect.
    ///
    /// Neuter check: reimplement `deadline` as `tokio::time::sleep(after)` and
    /// this test fails (the sleep panics or never resolves without a reactor).
    /// Measured entirely on the test thread with a std `Condvar`, never with
    /// `tokio::time::timeout` — a tokio-measured assertion would HANG rather
    /// than fail on the regressed shape.
    #[test]
    fn the_deadline_fires_with_no_tokio_runtime_at_all() {
        let started = std::time::Instant::now();
        let fired =
            drive_without_runtime(deadline(Duration::from_millis(250)), Duration::from_secs(5));
        assert!(
            fired,
            "the off-runtime deadline never fired without a runtime — the bound is back on the \
             tokio timer, which is exactly the inert shape iteration 15 reproduced 3/3"
        );
        assert!(
            started.elapsed() >= Duration::from_millis(200),
            "the deadline fired early — it is not measuring the interval it was given"
        );
    }

    /// The bound must survive a runtime whose every worker is stuck in
    /// SYNCHRONOUS code, which is the condition that stops the time driver.
    ///
    /// The deadline is driven off-runtime (std `Condvar`, test thread) while
    /// the runtime is held down, so the assertion reports instead of hanging.
    #[test]
    fn the_deadline_fires_while_every_worker_is_blocked_in_sync_code() {
        // One worker, not two: with two, tokio may strand the second blocker in
        // a queue with no worker woken to run it, leaving one worker free.
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .enable_all()
            .build()
            .expect("runtime");
        let park = Arc::new(AtomicBool::new(true));
        let (blocked_tx, blocked_rx) = channel::<()>();
        let task_park = park.clone();
        // NOT `.await` — a synchronous block, which is what kills the timer
        // wheel.
        rt.spawn(async move {
            let _ = blocked_tx.send(());
            while task_park.load(Ordering::SeqCst) {
                std::thread::sleep(Duration::from_millis(5));
            }
        });
        blocked_rx
            .recv_timeout(Duration::from_secs(10))
            .expect("the only worker must pick up the blocking task");

        let fired =
            drive_without_runtime(deadline(Duration::from_millis(250)), Duration::from_secs(5));
        park.store(false, Ordering::SeqCst);
        assert!(
            fired,
            "the deadline did not fire while the runtime's workers were blocked in sync code"
        );
    }

    /// The deadline must resolve inside a normal `select!` and release a wait
    /// that would otherwise hang forever — the production shape.
    #[test]
    fn select_with_the_deadline_releases_a_never_resolving_wait() {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .expect("runtime");

        let (done_tx, done_rx) = channel::<&'static str>();
        rt.spawn(async move {
            // A oneshot whose sender is held forever: never resolves.
            let (_hold, never) = oneshot::channel::<()>();
            let arm = deadline(Duration::from_millis(200));
            let which = tokio::select! {
                _ = never => "work",
                _ = arm => "deadline",
            };
            let _ = done_tx.send(which);
        });

        // Measured from the test thread, outside the runtime.
        assert_eq!(
            done_rx.recv_timeout(Duration::from_secs(5)).ok(),
            Some("deadline"),
            "select! did not take the deadline arm"
        );
    }

    /// Dropping the deadline must release its thread promptly, or a 20s bound
    /// on a 30s-poll surface leaks a thread per served request.
    #[test]
    fn dropping_the_deadline_releases_its_thread_promptly() {
        let d = deadline(Duration::from_secs(30));
        let before = std::time::Instant::now();
        drop(d);
        assert!(
            before.elapsed() < Duration::from_secs(1),
            "dropping a deadline blocked the caller for the full duration"
        );
        // And a fresh deadline still fires — the dropped one wedged nothing.
        assert!(
            drive_without_runtime(deadline(Duration::from_millis(100)), Duration::from_secs(3)),
            "a deadline created after a dropped one did not fire"
        );
    }
}
