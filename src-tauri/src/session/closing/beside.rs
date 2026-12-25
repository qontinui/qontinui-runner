//! Slow readings that run beside the pass.
//!
//! Coord and git can take many seconds to answer. The pass never waits for
//! them: it takes the latest answer that is recent enough, and has the next one
//! fetched in the meantime, one at a time for each session.

use std::collections::HashMap;
use std::future::Future;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use session_lifecycle::closing::Ms;

struct Slot<T> {
    latest: Option<Latest<T>>,
    running: bool,
    /// How many readings have begun.
    begun: u64,
}

struct Latest<T> {
    /// When its reading began, and which one it was. The clock may be set back,
    /// so the time alone does not say which answer is the newer one.
    at: Ms,
    turn: u64,
    answer: T,
}

impl<T> Default for Slot<T> {
    fn default() -> Self {
        Slot {
            latest: None,
            running: false,
            begun: 0,
        }
    }
}

impl<T> Slot<T> {
    fn begin(&mut self) -> u64 {
        self.begun += 1;
        self.begun
    }
}

pub(super) struct Beside<T>(Arc<Mutex<HashMap<String, Slot<T>>>>);

impl<T> Default for Beside<T> {
    fn default() -> Self {
        Beside(Arc::default())
    }
}

impl<T: Clone + Send + 'static> Beside<T> {
    /// The latest answer for `key` whose reading began at `valid_from` or later.
    /// The next reading starts when there is none, or when it is older than
    /// `again`. One from the future was made before the clock was set back, and
    /// counts as none. Call it on the async runtime.
    pub fn answer<F>(
        &self,
        key: &str,
        valid_from: Ms,
        again: Ms,
        now: Ms,
        ask: impl FnOnce() -> F,
    ) -> Option<T>
    where
        F: Future<Output = T> + Send + 'static,
    {
        let dated = self.dated_answer(key, valid_from, again, now, ask);
        dated.map(|(_, answer)| answer)
    }

    /// As [`Self::answer`], with the time at which the reading began.
    pub fn dated_answer<F>(
        &self,
        key: &str,
        valid_from: Ms,
        again: Ms,
        now: Ms,
        ask: impl FnOnce() -> F,
    ) -> Option<(Ms, T)>
    where
        F: Future<Output = T> + Send + 'static,
    {
        let mut slots = slots(&self.0);
        let slot = slots.entry(key.to_string()).or_default();
        let latest = slot.latest.as_ref();
        let valid = latest.filter(|latest| (valid_from..=now).contains(&latest.at));
        let due = valid.is_none_or(|latest| now - latest.at >= again);
        let answer = valid.map(|latest| (latest.at, latest.answer.clone()));
        if due && !slot.running {
            slot.running = true;
            let turn = slot.begin();
            let running = Running(self.0.clone(), key.to_string());
            let reading = ask();
            tokio::spawn(async move {
                let answer = reading.await;
                running.answered(now, turn, answer);
            });
        }
        answer
    }

    /// Ask now and wait for the answer, but not longer than `limit`.
    pub async fn ask_now(
        &self,
        key: &str,
        now: Ms,
        limit: Duration,
        reading: impl Future<Output = T>,
    ) -> Option<T> {
        let turn = slots(&self.0).entry(key.to_string()).or_default().begin();
        let answer = tokio::time::timeout(limit, reading).await.ok()?;
        keep(&self.0, key, now, turn, answer.clone());
        Some(answer)
    }

    /// Drop what belongs to sessions nobody asks about any more.
    pub fn retain(&self, wanted: impl Fn(&str) -> bool) {
        slots(&self.0).retain(|key, slot| slot.running || wanted(key));
    }
}

/// One reading. Dropped without an answer, also by a panic in it, the next one
/// may start.
struct Running<T>(Arc<Mutex<HashMap<String, Slot<T>>>>, String);

impl<T> Running<T> {
    fn answered(self, began: Ms, turn: u64, answer: T) {
        keep(&self.0, &self.1, began, turn, answer);
    }
}

impl<T> Drop for Running<T> {
    fn drop(&mut self) {
        if let Some(slot) = slots(&self.0).get_mut(&self.1) {
            slot.running = false;
        }
    }
}

fn keep<T>(all: &Mutex<HashMap<String, Slot<T>>>, key: &str, at: Ms, turn: u64, answer: T) {
    let mut slots = slots(all);
    let slot = slots.entry(key.to_string()).or_default();
    if slot.latest.as_ref().is_none_or(|kept| turn >= kept.turn) {
        slot.latest = Some(Latest { at, turn, answer });
    }
}

fn slots<T>(all: &Mutex<HashMap<String, Slot<T>>>) -> MutexGuard<'_, HashMap<String, Slot<T>>> {
    all.lock().unwrap_or_else(PoisonError::into_inner)
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn settle() {
        for _ in 0..8 {
            tokio::task::yield_now().await;
        }
    }

    #[tokio::test]
    async fn the_pass_gets_the_latest_answer_and_never_waits() {
        let read = Beside::default();
        assert_eq!(read.answer("s", 100, 90, 100, || async { 1 }), None);
        settle().await;
        // Recent enough: no new reading.
        assert_eq!(read.answer("s", 100, 90, 189, || async { 2 }), Some(1));
        settle().await;
        // Old: still the answer, and the next reading starts.
        assert_eq!(read.answer("s", 100, 90, 190, || async { 3 }), Some(1));
        settle().await;
        assert_eq!(read.answer("s", 100, 90, 191, || async { 4 }), Some(3));
        // From before what it is asked about: no answer.
        assert_eq!(read.answer("s", 195, 90, 195, || async { 5 }), None);
    }

    #[tokio::test]
    async fn after_the_clock_went_back_nothing_from_before_is_used() {
        let read = Beside::default();
        read.answer("s", 0, 90, 5_000, || async { "saved" });
        settle().await;
        assert_eq!(
            read.answer("s", 0, 90, 5_001, || async { "?" }),
            Some("saved")
        );
        // An hour back, so to say: that answer is from the future.
        assert_eq!(
            read.answer("s", 0, 90, 1_000, || async { "only here" }),
            None
        );
        settle().await;
        assert_eq!(
            read.answer("s", 0, 90, 1_001, || async { "?" }),
            Some("only here")
        );
        // The older reading comes back last, and does not replace the newer one.
        let limit = Duration::from_secs(1);
        let slow = async {
            assert_eq!(
                read.ask_now("s", 1_003, limit, async { "new" }).await,
                Some("new")
            );
            "old"
        };
        assert_eq!(read.ask_now("s", 9_000, limit, slow).await, Some("old"));
        assert_eq!(
            read.answer("s", 0, 90, 1_004, || async { "?" }),
            Some("new")
        );
    }

    #[tokio::test]
    async fn one_reading_at_a_time() {
        let read: Beside<u8> = Beside::default();
        read.answer("s", 0, 1, 0, std::future::pending);
        assert_eq!(read.answer("s", 0, 1, 50, || async { 9 }), None);
        settle().await;
        assert_eq!(read.answer("s", 0, 1, 60, || async { 9 }), None);
        // Another session is not held up by it.
        read.answer("t", 0, 1, 0, || async { 7 });
        settle().await;
        assert_eq!(read.answer("t", 0, 100, 1, || async { 8 }), Some(7));
    }

    #[tokio::test]
    async fn a_reading_that_dies_does_not_block_the_next() {
        let read: Beside<u8> = Beside::default();
        read.answer("s", 0, 1, 0, || async { panic!("on purpose") });
        settle().await;
        read.answer("s", 0, 1, 1, || async { 2 });
        settle().await;
        assert_eq!(read.answer("s", 0, 100, 2, || async { 3 }), Some(2));
    }

    #[tokio::test(start_paused = true)]
    async fn asking_now_waits_only_so_long() {
        let read = Beside::default();
        let limit = Duration::from_secs(10);
        assert_eq!(read.ask_now("s", 5, limit, async { 1 }).await, Some(1));
        assert_eq!(read.answer("s", 5, 100, 6, || async { 2 }), Some(1));
        let slow = std::future::pending();
        assert_eq!(read.ask_now("s", 7, limit, slow).await, None);
        read.retain(|key| key != "s");
        assert_eq!(read.answer("s", 0, 100, 8, || async { 2 }), None);
    }
}
