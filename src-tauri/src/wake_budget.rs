//! The device's one budget for turns the PRODUCT starts: at most `k` in any
//! [`WINDOW`], across every lane that types into a session by itself (plan
//! `2026-12-25-per-session-overlord-exemption-and-device-wake-budget`, D6).
//!
//! `k` is the lifecycle kernel's ([`WakeBudget`]): 4, lowered to the machine's
//! launch headroom, never below 1. An unknown headroom lowers nothing.
//!
//! The lanes: the session-message poller's two arms, the looping-agent nudge,
//! `prompt_when_idle` and auto-response. An operator's typing, a caller of the
//! submit route, a bare `Esc` and the Stop hook's block start no turn of the
//! product's own and draw nothing. The budget is per runner process.

use std::collections::VecDeque;
use std::sync::Mutex;
use std::time::Duration;

use session_lifecycle::model::WakeBudget;
use tokio::time::Instant;

/// The architecture's census tick. Counted over the LAST minute rather than in
/// fixed minutes, so two bursts cannot meet at a boundary.
const WINDOW: Duration = Duration::from_secs(60);

/// Past this a headroom read is given up as unknown.
const HEADROOM_READ_TIMEOUT: Duration = Duration::from_secs(5);

static DEVICE: DeviceBudget = DeviceBudget::new();

/// One turn's place in the budget. Dropped without [`Draw::started_a_turn`] it
/// is given back, so a write that failed costs nothing.
#[must_use = "a draw that is dropped is given back"]
#[derive(Debug)]
pub(crate) struct Draw {
    budget: &'static DeviceBudget,
    at: Instant,
}

impl Draw {
    pub(crate) fn started_a_turn(self) {
        std::mem::forget(self);
    }
}

impl Drop for Draw {
    fn drop(&mut self) {
        let mut state = self.budget.state();
        if let Some(i) = state.drawn.iter().position(|at| *at == self.at) {
            state.drawn.remove(i);
        }
    }
}

/// A place for one product turn, taken directly before the write that starts
/// it. `None`: the budget is spent, and the lane tries again later.
pub(crate) async fn draw() -> Option<Draw> {
    DEVICE.draw(live_headroom).await
}

#[derive(Debug)]
struct DeviceBudget {
    state: Mutex<State>,
    /// Held across a headroom read, so one window reads it once.
    reading: tokio::sync::Mutex<()>,
}

#[derive(Debug)]
struct State {
    /// When each turn of the last window was drawn, oldest first.
    drawn: VecDeque<Instant>,
    headroom: Option<u32>,
    headroom_read_at: Option<Instant>,
}

impl DeviceBudget {
    const fn new() -> Self {
        Self {
            state: Mutex::new(State {
                drawn: VecDeque::new(),
                headroom: None,
                headroom_read_at: None,
            }),
            reading: tokio::sync::Mutex::const_new(()),
        }
    }

    fn state(&self) -> std::sync::MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// `read_headroom` is a synchronous OS read, so it runs on the blocking pool.
    async fn draw<R>(&'static self, read_headroom: R) -> Option<Draw>
    where
        R: FnOnce() -> Option<u32> + Send + 'static,
    {
        {
            let _one_reader = self.reading.lock().await;
            let stale = self
                .state()
                .headroom_read_at
                .is_none_or(|at| at.elapsed() >= WINDOW);
            if stale {
                let read = tokio::time::timeout(
                    HEADROOM_READ_TIMEOUT,
                    tokio::task::spawn_blocking(read_headroom),
                )
                .await;
                let mut state = self.state();
                state.headroom = read.ok().and_then(Result::ok).flatten();
                state.headroom_read_at = Some(Instant::now());
            }
        }
        let at = Instant::now();
        let mut state = self.state();
        while state.drawn.front().is_some_and(|d| at - *d >= WINDOW) {
            state.drawn.pop_front();
        }
        let budget = WakeBudget {
            headroom: state.headroom,
            used_this_tick: u32::try_from(state.drawn.len()).unwrap_or(u32::MAX),
        };
        if !budget.available() {
            return None;
        }
        state.drawn.push_back(at);
        drop(state);
        Some(Draw { budget: self, at })
    }
}

/// How many more sessions this machine would admit now: the number `/health`
/// `spawnAdmission` publishes. `None` when the guard enforces nothing.
fn live_headroom() -> Option<u32> {
    let capacity = crate::launch_capacity::from_reading(
        &crate::resource_guard::AdmissionReading::live(),
        crate::agent_runtime::reserved_spawns_now(),
    );
    capacity
        .headroom
        .map(|h| u32::try_from(h).unwrap_or(u32::MAX))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn budget() -> &'static DeviceBudget {
        Box::leak(Box::new(DeviceBudget::new()))
    }

    /// `tries` turns started one after another; how many got a place.
    async fn turns(b: &'static DeviceBudget, headroom: Option<u32>, tries: usize) -> usize {
        let mut got = 0;
        for _ in 0..tries {
            if let Some(d) = b.draw(move || headroom).await {
                d.started_a_turn();
                got += 1;
            }
        }
        got
    }

    /// Mutation: a 10 s window lets the last two go at 59 s.
    #[tokio::test(start_paused = true)]
    async fn six_turns_are_four_now_and_two_a_minute_later() {
        let b = budget();
        assert_eq!(turns(b, None, 6).await, 4);
        tokio::time::advance(Duration::from_secs(59)).await;
        assert_eq!(turns(b, None, 2).await, 0);
        tokio::time::advance(Duration::from_secs(1)).await;
        assert_eq!(turns(b, None, 2).await, 2);
    }

    /// No minute holds more than `k`, wherever it starts. Mutation: a window
    /// that empties at fixed minutes admits 4 more at 61 s.
    #[tokio::test(start_paused = true)]
    async fn two_bursts_cannot_meet_at_a_boundary() {
        let b = budget();
        assert_eq!(turns(b, None, 1).await, 1);
        tokio::time::advance(Duration::from_secs(55)).await;
        assert_eq!(turns(b, None, 4).await, 3);
        tokio::time::advance(Duration::from_secs(6)).await;
        assert_eq!(turns(b, None, 4).await, 1);
    }

    #[tokio::test(start_paused = true)]
    async fn headroom_lowers_the_budget_but_never_to_nothing() {
        assert_eq!(turns(budget(), Some(2), 6).await, 2);
        assert_eq!(turns(budget(), Some(0), 6).await, 1);
        assert_eq!(turns(budget(), Some(64), 6).await, 4);
        assert_eq!(turns(budget(), None, 6).await, 4);
    }

    #[tokio::test(start_paused = true)]
    async fn headroom_is_read_once_a_window() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        static READS: AtomicUsize = AtomicUsize::new(0);
        let read = || {
            READS.fetch_add(1, Ordering::SeqCst);
            None
        };
        let b = budget();
        for _ in 0..6 {
            drop(b.draw(read).await);
        }
        assert_eq!(READS.load(Ordering::SeqCst), 1);
        tokio::time::advance(WINDOW).await;
        drop(b.draw(read).await);
        assert_eq!(READS.load(Ordering::SeqCst), 2);
    }

    #[tokio::test(start_paused = true)]
    async fn a_write_that_failed_costs_nothing() {
        let b = budget();
        assert_eq!(turns(b, None, 3).await, 3);
        let failed = b.draw(|| None).await.expect("the fourth place");
        assert!(b.draw(|| None).await.is_none());
        drop(failed);
        assert_eq!(turns(b, None, 2).await, 1);
    }

    /// Every lane draws from [`DEVICE`], directly before its write. Mutation: a
    /// lane with a budget of its own, or none.
    #[test]
    fn every_lane_draws_before_it_writes() {
        for (lane, src, from, write) in [
            (
                "poller",
                include_str!("mcp/session_message_poller.rs"),
                "async fn deliver_once(",
                "send_message_to_worker_via_handle(",
            ),
            (
                "looping agent",
                include_str!("looping_agent_supervisor.rs"),
                "Action::Nudge => {",
                "submit_prompt(",
            ),
            (
                "prompt when idle",
                include_str!("terminal/account_migration.rs"),
                "pub(crate) async fn prompt_when_idle(",
                "submit_prompt(",
            ),
            (
                "auto-response",
                include_str!("terminal/auto_response.rs"),
                "async fn submit_to_session(",
                "submit_prompt(",
            ),
        ] {
            let (_, body) = src.split_once(from).expect(lane);
            let (before, _) = body.split_once(write).expect(lane);
            assert!(before.contains("wake_budget::draw"), "{lane}");
        }
        // The poller's draw can take seconds, so the pane is looked at again.
        let (_, poller) = include_str!("mcp/session_message_poller.rs")
            .split_once("async fn deliver_once(")
            .expect("poller");
        let (_, drawn) = poller.split_once("wake_budget::draw()").expect("draw");
        let (between, _) = drawn.split_once(".submit_prompt(").expect("paste");
        assert!(between.contains("if !still_ready(term, shell)"));
    }
}
