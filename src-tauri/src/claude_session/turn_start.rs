//! The one place a stream-json session starts a turn.
//!
//! Three doors send the CLI a user message: the first prompt, an operator's
//! message to an idle session, and the message queued behind the turn that just
//! ended. All of them go through [`TurnStarter`], for two reasons:
//!
//! - an interrupt must never hit the turn AFTER the one it was meant for, so no
//!   turn starts while an interrupt is being written
//!   ([`TurnStarter::hold_for_interrupt`]);
//! - the doors run on different threads, and "is the session idle?" followed by
//!   a send must be one step, or two of them start a turn at once, or a message
//!   is queued just after the last look at the queue and stays there.
//!
//! Plan `2026-12-26-structured-crash-resume-and-interrupt-race`, Design
//! decision 3.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};

use tracing::{info, warn};

use super::state::{SessionState, SessionStateTracker};

/// Maximum number of user messages waiting for the running turn to end.
const MAX_PENDING_MESSAGES: usize = 10;

pub struct TurnStarter {
    state: SessionStateTracker,
    /// Messages waiting for the running turn to end, oldest first.
    queue: Arc<Mutex<VecDeque<String>>>,
    user_has_interacted: Arc<AtomicBool>,
    /// Writes one user message to the CLI.
    send: Box<dyn Fn(&str) -> Result<(), String> + Send + Sync>,
    /// Tells the frontend that a queued message started a turn. Never called
    /// with a lock held: a listener may call back into the session.
    announce_processing: Box<dyn Fn() + Send + Sync>,
    /// Whether an interrupt is being written. Locked from the look at the state
    /// until the turn has started, which is what makes that one step. Taken
    /// before the queue, state and stdin locks, and never while one is held.
    interrupt_in_flight: Mutex<bool>,
}

impl TurnStarter {
    pub fn new(
        state: SessionStateTracker,
        queue: Arc<Mutex<VecDeque<String>>>,
        user_has_interacted: Arc<AtomicBool>,
        send: impl Fn(&str) -> Result<(), String> + Send + Sync + 'static,
        announce_processing: impl Fn() + Send + Sync + 'static,
    ) -> Self {
        Self {
            state,
            queue,
            user_has_interacted,
            send: Box::new(send),
            announce_processing: Box::new(announce_processing),
            interrupt_in_flight: Mutex::new(false),
        }
    }

    fn lock(&self) -> MutexGuard<'_, bool> {
        self.interrupt_in_flight
            .lock()
            .unwrap_or_else(|e| e.into_inner())
    }

    fn queue(&self) -> MutexGuard<'_, VecDeque<String>> {
        self.queue.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Start the first turn. Refused, not queued, while an interrupt is being
    /// written: a prompt the runner wrote must not follow the operator's stop.
    pub fn start_first(&self, prompt: &str) -> Result<(), String> {
        let interrupting = self.lock();
        let state = self.state.get();
        if state != SessionState::Ready {
            return Err(format!("Cannot send initial prompt in state: {}", state));
        }
        if *interrupting {
            return Err("Cannot send initial prompt while an interrupt is being sent".to_string());
        }
        (self.send)(prompt)?;
        self.mark_processing()
    }

    /// Send an operator's message now if the session is idle, else queue it
    /// behind the running turn. Returns true if sent, false if queued.
    pub fn send_or_queue(&self, message: &str) -> Result<bool, String> {
        let interrupting = self.lock();
        let state = self.state.get();
        if !state.can_send_message() {
            return Err(format!("Cannot send message in state: {}", state));
        }
        if state == SessionState::Ready && !*interrupting {
            (self.send)(message)?;
            self.user_has_interacted.store(true, Ordering::Relaxed);
            self.mark_processing()?;
            return Ok(true);
        }

        let mut queue = self.queue();
        if queue.len() >= MAX_PENDING_MESSAGES {
            return Err(format!(
                "Message queue full ({} messages). Wait for the current turn to complete.",
                MAX_PENDING_MESSAGES
            ));
        }
        queue.push_back(message.to_string());
        info!(
            "Queued user message ({} chars, {} in queue)",
            message.len(),
            queue.len()
        );
        Ok(false)
    }

    /// A turn ended: start the next queued message's turn, if there is one.
    /// While an interrupt is being written this does nothing, and the end of
    /// that write does it instead.
    pub fn send_next(&self) {
        let interrupting = self.lock();
        if !*interrupting {
            self.start_next_queued();
        }
        // Another thread may have started the next turn before the caller
        // announced the end of the last one. Saying `Processing` again leaves
        // the frontend with the state the session is in.
        let processing = self.state.get() == SessionState::Processing;
        drop(interrupting);
        if processing {
            (self.announce_processing)();
        }
    }

    /// Let no turn start until the returned hold is dropped, which then starts
    /// the next queued message's turn if the session is idle. `None` when
    /// another interrupt is being written.
    #[must_use]
    pub fn hold_for_interrupt(&self) -> Option<InterruptHold<'_>> {
        let mut interrupting = self.lock();
        if *interrupting {
            return None;
        }
        *interrupting = true;
        Some(InterruptHold(self))
    }

    /// Call with `interrupt_in_flight` locked. Returns whether a turn started.
    fn start_next_queued(&self) -> bool {
        if self.state.get() != SessionState::Ready {
            return false;
        }
        let Some(message) = self.queue().front().cloned() else {
            return false;
        };
        info!("Sending queued user message ({} chars)", message.len());
        if let Err(e) = (self.send)(&message) {
            // Still queued, so a restart of the session can deliver it.
            warn!("Failed to send queued user message: {}", e);
            return false;
        }
        // Dequeued last: `wait_for_completion` ends the CLI once it finds the
        // session idle, the queue empty and no operator message sent.
        self.user_has_interacted.store(true, Ordering::Relaxed);
        let started = self.mark_processing();
        self.queue().pop_front();
        if let Err(e) = &started {
            warn!("A queued message was sent, but {}", e);
        }
        started.is_ok()
    }

    fn mark_processing(&self) -> Result<(), String> {
        self.state
            .transition(SessionState::Processing)
            .map(|_| ())
            .map_err(|e| format!("State transition failed: {}", e))
    }
}

/// See [`TurnStarter::hold_for_interrupt`]. Released by dropping it, so an
/// early return or a panic cannot leave the session unable to start a turn.
pub struct InterruptHold<'a>(&'a TurnStarter);

impl Drop for InterruptHold<'_> {
    fn drop(&mut self) {
        let mut interrupting = self.0.lock();
        *interrupting = false;
        let started = self.0.start_next_queued();
        drop(interrupting);
        if started {
            (self.0.announce_processing)();
        }
    }
}

#[cfg(test)]
pub(super) mod test_support {
    use super::*;
    use std::sync::atomic::AtomicUsize;

    /// A [`TurnStarter`] whose CLI is a list.
    pub struct Harness {
        pub turns: TurnStarter,
        /// What reached the CLI, in order.
        pub wire: Arc<Mutex<Vec<String>>>,
        pub queue: Arc<Mutex<VecDeque<String>>>,
        pub announced: Arc<AtomicUsize>,
        /// Set to make every send fail.
        pub broken: Arc<AtomicBool>,
    }

    impl Harness {
        pub fn wire(&self) -> Vec<String> {
            self.wire.lock().unwrap().clone()
        }
    }

    pub fn harness(state: &SessionStateTracker) -> Harness {
        let wire = Arc::new(Mutex::new(Vec::new()));
        let queue = Arc::new(Mutex::new(VecDeque::new()));
        let announced = Arc::new(AtomicUsize::new(0));
        let broken = Arc::new(AtomicBool::new(false));
        let (wire_out, announced_out) = (wire.clone(), announced.clone());
        let broken_in = broken.clone();
        let turns = TurnStarter::new(
            state.clone(),
            queue.clone(),
            Arc::new(AtomicBool::new(false)),
            move |text: &str| {
                if broken_in.load(Ordering::SeqCst) {
                    return Err("broken pipe".to_string());
                }
                wire_out.lock().unwrap().push(text.to_string());
                Ok(())
            },
            move || {
                announced_out.fetch_add(1, Ordering::SeqCst);
            },
        );
        Harness {
            turns,
            wire,
            queue,
            announced,
            broken,
        }
    }

    /// A tracker moved through `path`, starting from `Created`.
    pub fn tracker_at(path: &[SessionState]) -> SessionStateTracker {
        let state = SessionStateTracker::new();
        for s in path {
            state.transition(*s).unwrap();
        }
        state
    }
}

#[cfg(test)]
mod tests {
    use super::test_support::{harness, tracker_at};
    use super::*;
    use std::thread;

    const READY: &[SessionState] = &[SessionState::Initializing, SessionState::Ready];
    const PROCESSING: &[SessionState] = &[
        SessionState::Initializing,
        SessionState::Ready,
        SessionState::Processing,
    ];
    const INTERRUPTING: &[SessionState] = &[
        SessionState::Initializing,
        SessionState::Ready,
        SessionState::Processing,
        SessionState::Interrupting,
    ];

    /// Without an interrupt: an idle session gets the message at once, a busy
    /// one queues it until the turn ends.
    #[test]
    fn a_message_is_sent_when_idle_and_queued_behind_a_turn() {
        let state = tracker_at(READY);
        let h = harness(&state);
        assert_eq!(h.turns.send_or_queue("one"), Ok(true));
        assert_eq!(state.get(), SessionState::Processing);
        assert_eq!(h.turns.send_or_queue("two"), Ok(false));
        assert_eq!(h.wire(), ["one"]);

        state.transition(SessionState::Ready).unwrap();
        h.turns.send_next();
        assert_eq!(h.wire(), ["one", "two"]);
        assert_eq!(state.get(), SessionState::Processing);
        assert!(h.queue.lock().unwrap().is_empty());
    }

    /// No door starts a turn while an interrupt is being written, and the end
    /// of the write starts the one that waited.
    #[test]
    fn no_turn_starts_while_an_interrupt_is_being_written() {
        let state = tracker_at(READY);
        let h = harness(&state);
        let hold = h.turns.hold_for_interrupt().expect("free");
        assert_eq!(h.turns.send_or_queue("typed"), Ok(false));
        h.turns.send_next();
        assert!(h.turns.start_first("prompt").is_err());
        assert!(h.wire().is_empty());
        assert_eq!(state.get(), SessionState::Ready);

        drop(hold);
        assert_eq!(h.wire(), ["typed"]);
        assert_eq!(state.get(), SessionState::Processing);
        assert_eq!(h.announced.load(Ordering::SeqCst), 1);
    }

    /// The hold ends while the turn still runs: its end sends the message.
    #[test]
    fn a_hold_released_mid_turn_leaves_the_queue_to_the_turns_end() {
        let state = tracker_at(PROCESSING);
        let h = harness(&state);
        h.turns.send_or_queue("next").unwrap();
        drop(h.turns.hold_for_interrupt());
        assert!(h.wire().is_empty());
        state.transition(SessionState::Ready).unwrap();
        h.turns.send_next();
        assert_eq!(h.wire(), ["next"]);
    }

    #[test]
    fn only_one_interrupt_holds_at_a_time() {
        let state = tracker_at(PROCESSING);
        let h = harness(&state);
        let hold = h.turns.hold_for_interrupt();
        assert!(hold.is_some());
        assert!(h.turns.hold_for_interrupt().is_none());
        drop(hold);
        assert!(h.turns.hold_for_interrupt().is_some());
    }

    /// A message that could not be sent stays queued, for a restart to deliver.
    #[test]
    fn an_unsent_queued_message_is_kept() {
        let state = tracker_at(PROCESSING);
        let h = harness(&state);
        h.turns.send_or_queue("next").unwrap();
        state.transition(SessionState::Ready).unwrap();
        h.broken.store(true, Ordering::SeqCst);
        h.turns.send_next();
        assert_eq!(h.queue.lock().unwrap().len(), 1);
        assert_eq!(state.get(), SessionState::Ready);
        assert_eq!(h.announced.load(Ordering::SeqCst), 0);
    }

    /// A message arriving just as the hold is released is sent exactly once,
    /// whichever comes first.
    #[test]
    fn a_message_racing_the_release_is_sent_exactly_once() {
        for _ in 0..200 {
            let state = tracker_at(READY);
            let h = harness(&state);
            let hold = h.turns.hold_for_interrupt().unwrap();
            thread::scope(|s| {
                s.spawn(move || drop(hold));
                s.spawn(|| h.turns.send_or_queue("typed").unwrap());
            });
            assert_eq!(h.wire(), ["typed"]);
            assert!(h.queue.lock().unwrap().is_empty());
        }
    }

    /// The turn's end and the release race for the same queued message.
    #[test]
    fn a_turn_end_racing_the_release_sends_the_next_message_exactly_once() {
        for _ in 0..200 {
            let state = tracker_at(INTERRUPTING);
            let h = harness(&state);
            h.queue.lock().unwrap().push_back("next".to_string());
            let hold = h.turns.hold_for_interrupt().unwrap();
            thread::scope(|s| {
                s.spawn(move || drop(hold));
                s.spawn(|| {
                    state.transition(SessionState::Ready).unwrap();
                    h.turns.send_next();
                });
            });
            assert_eq!(h.wire(), ["next"]);
            assert_eq!(state.get(), SessionState::Processing);
        }
    }
}
