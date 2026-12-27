//! Taking turns with a DLL that may be called by one thread at a time, and
//! whose calls can wait for another application.
//!
//! [`run_alone`] is for short work: it has the DLL to itself throughout.
//! [`run_walk`] is for reading a whole tree: it takes a turn per call, so that
//! others get theirs meanwhile, and ends early when nobody waits for it or the
//! application no longer answers.
//!
//! No Windows types here, so this is tested on every platform.

use std::cell::Cell;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::Context;
use qontinui_runner_lib::wedge_diagnostics::spawn_blocking_tracked;

/// Held by whoever calls the DLL. Waiters get it in the order they came.
pub(super) type DllLock = tokio::sync::Mutex<()>;

/// When a walk gives up.
#[derive(Clone, Copy)]
pub(super) struct WalkLimits {
    /// Time spent in its own calls, not waiting for a turn.
    pub(super) total: Duration,
    /// A failed call that took this long waited for the application in vain.
    /// Quick failures are normal: some elements list children they do not have.
    pub(super) slow: Duration,
    /// How many slow failures without a success in between.
    pub(super) slow_failures: u32,
}

/// Why a walk ended early.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub(super) enum Stopped {
    #[error("the request was given up")]
    Abandoned,
    #[error("the application does not answer")]
    NotAnswering,
    #[error("reading the application took too long")]
    TooLong,
}

/// Run `work` on a blocking thread with the DLL to itself. A caller that goes
/// away while waiting for its turn leaves nothing behind that runs later.
pub(super) async fn run_alone<T: Send + 'static>(
    lock: &'static DllLock,
    work: impl FnOnce() -> T + Send + 'static,
) -> anyhow::Result<T> {
    let turn = lock.lock().await;
    spawn_blocking_tracked(move || {
        let _turn = turn;
        work()
    })
    .await
    .context("spawn_blocking panicked")
}

/// Run `work` on a blocking thread. It must make its DLL calls through the
/// [`Walk`], which refuses them once the caller has gone away.
pub(super) async fn run_walk<T: Send + 'static>(
    lock: &'static DllLock,
    limits: WalkLimits,
    work: impl FnOnce(&Walk) -> T + Send + 'static,
) -> anyhow::Result<T> {
    struct AbandonOnDrop(Arc<AtomicBool>);
    impl Drop for AbandonOnDrop {
        fn drop(&mut self) {
            self.0.store(true, Ordering::Release);
        }
    }

    let abandoned = Arc::new(AtomicBool::new(false));
    let _caller = AbandonOnDrop(abandoned.clone());
    spawn_blocking_tracked(move || work(&Walk::new(lock, limits, abandoned)))
        .await
        .context("spawn_blocking panicked")
}

pub(super) struct Walk {
    lock: &'static DllLock,
    limits: WalkLimits,
    abandoned: Arc<AtomicBool>,
    /// Time spent in calls so far.
    spent: Cell<Duration>,
    slow_failures: Cell<u32>,
}

impl Walk {
    fn new(lock: &'static DllLock, limits: WalkLimits, abandoned: Arc<AtomicBool>) -> Self {
        Self {
            lock,
            limits,
            abandoned,
            spent: Cell::new(Duration::ZERO),
            slow_failures: Cell::new(0),
        }
    }

    /// A walk no caller waits for. For blocking threads only.
    pub(super) fn unattended(lock: &'static DllLock, limits: WalkLimits) -> Self {
        Self::new(lock, limits, Arc::default())
    }

    /// Wait for a turn and make one call. `None` is a call that failed.
    pub(super) fn call<R>(
        &self,
        dll_call: impl FnOnce() -> Option<R>,
    ) -> Result<Option<R>, Stopped> {
        let _turn = self.lock.blocking_lock();
        // Checked during the turn: what a later caller releases in a turn of
        // its own is then never used by a walk that was given up before.
        if self.abandoned.load(Ordering::Acquire) {
            return Err(Stopped::Abandoned);
        }
        if self.slow_failures.get() >= self.limits.slow_failures {
            return Err(Stopped::NotAnswering);
        }
        if self.spent.get() >= self.limits.total {
            return Err(Stopped::TooLong);
        }

        let called = Instant::now();
        let result = dll_call();
        let took = called.elapsed();
        self.spent.set(self.spent.get() + took);
        if result.is_some() {
            self.slow_failures.set(0);
        } else if took >= self.limits.slow {
            self.slow_failures.set(self.slow_failures.get() + 1);
        }
        Ok(result)
    }

    /// Like [`Self::call`], for a call that does not say whether it worked. A
    /// slow one counts as failed.
    pub(super) fn call_unanswered(&self, dll_call: impl FnOnce()) -> Result<(), Stopped> {
        let slow = self.limits.slow;
        self.call(|| {
            let called = Instant::now();
            dll_call();
            (called.elapsed() < slow).then_some(())
        })
        .map(|_| ())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicU32;

    const LIMITS: WalkLimits = WalkLimits {
        total: Duration::from_secs(10),
        slow: Duration::from_millis(20),
        slow_failures: 3,
    };
    const MOMENT: Duration = Duration::from_millis(50);

    #[tokio::test]
    async fn an_action_given_up_while_waiting_never_runs() {
        static LOCK: DllLock = DllLock::const_new(());
        let runs = Arc::new(AtomicU32::new(0));
        let action = || {
            let runs = runs.clone();
            run_alone(&LOCK, move || runs.fetch_add(1, Ordering::SeqCst))
        };

        let busy = LOCK.lock().await;
        let given_up = tokio::time::timeout(MOMENT, action()).await;
        assert!(given_up.is_err());
        drop(busy);

        tokio::time::sleep(MOMENT).await;
        assert_eq!(runs.load(Ordering::SeqCst), 0);
        action().await.unwrap();
        assert_eq!(runs.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn an_action_has_the_dll_to_itself() {
        static LOCK: DllLock = DllLock::const_new(());
        let taken = run_alone(&LOCK, || LOCK.try_lock().is_err()).await;
        assert!(taken.unwrap());
        assert!(LOCK.try_lock().is_ok());
    }

    #[tokio::test]
    async fn a_walk_given_up_stops_and_lets_others_in_meanwhile() {
        static LOCK: DllLock = DllLock::const_new(());
        let (ended, end) = tokio::sync::oneshot::channel();
        let mut walk = Box::pin(run_walk(&LOCK, LIMITS, move |walk| loop {
            let step = walk.call(|| {
                std::thread::sleep(Duration::from_millis(1));
                Some(())
            });
            if let Err(stopped) = step {
                let _ = ended.send(stopped);
                return;
            }
        }));
        assert!(tokio::time::timeout(MOMENT, &mut walk).await.is_err());

        // The walk goes on, and yet another caller gets a turn.
        let action = run_alone(&LOCK, || ());
        let turn = tokio::time::timeout(Duration::from_secs(5), action).await;
        turn.expect("no turn during the walk").unwrap();
        assert!(tokio::time::timeout(MOMENT, &mut walk).await.is_err());

        drop(walk);
        let end = tokio::time::timeout(Duration::from_secs(5), end).await;
        assert_eq!(end.expect("the walk went on"), Ok(Stopped::Abandoned));
    }

    #[test]
    fn a_walk_stops_when_the_application_does_not_answer() {
        static LOCK: DllLock = DllLock::const_new(());
        let walk = Walk::unattended(&LOCK, LIMITS);
        let hung = || -> Option<()> {
            std::thread::sleep(LIMITS.slow);
            None
        };

        // Quick failures do not count, and an answer starts the count anew.
        for _ in 0..10 {
            assert_eq!(walk.call(|| None::<()>), Ok(None));
        }
        for _ in 0..2 {
            assert_eq!(walk.call(hung), Ok(None));
        }
        assert_eq!(walk.call(|| Some(1)), Ok(Some(1)));

        for _ in 0..LIMITS.slow_failures {
            assert_eq!(walk.call(hung), Ok(None));
        }
        assert_eq!(walk.call(|| Some(1)), Err(Stopped::NotAnswering));
    }

    #[test]
    fn slow_calls_without_an_answer_stop_a_walk() {
        static LOCK: DllLock = DllLock::const_new(());
        let walk = Walk::unattended(&LOCK, LIMITS);
        for _ in 0..10 {
            assert_eq!(walk.call_unanswered(|| ()), Ok(()));
        }
        for _ in 0..LIMITS.slow_failures {
            let slow = walk.call_unanswered(|| std::thread::sleep(LIMITS.slow));
            assert_eq!(slow, Ok(()));
        }
        assert_eq!(walk.call_unanswered(|| ()), Err(Stopped::NotAnswering));
    }

    #[test]
    fn a_walk_stops_when_its_own_calls_took_too_long() {
        static LOCK: DllLock = DllLock::const_new(());
        let limits = WalkLimits {
            total: MOMENT,
            ..LIMITS
        };
        let walk = Walk::unattended(&LOCK, limits);

        // Waiting for the turn of another does not count.
        let busy = LOCK.blocking_lock();
        let other = std::thread::spawn(move || {
            std::thread::sleep(MOMENT * 2);
            drop(busy);
        });
        assert_eq!(walk.call(|| Some(1)), Ok(Some(1)));
        other.join().unwrap();
        assert_eq!(walk.call(|| Some(1)), Ok(Some(1)));

        let long = || {
            std::thread::sleep(MOMENT);
            Some(1)
        };
        assert_eq!(walk.call(long), Ok(Some(1)));
        assert_eq!(walk.call(|| Some(1)), Err(Stopped::TooLong));
    }
}
