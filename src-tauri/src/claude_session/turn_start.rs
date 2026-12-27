//! The one place a stream-json session starts a turn.
//!
//! Three doors send the CLI a user message: the first prompt, an operator's
//! message to an idle session, and the message queued behind the turn that just
//! ended. All of them go through [`TurnStarter`], for two reasons:
//!
//! - an interrupt must never hit the turn AFTER the one it was meant for, so no
//!   turn starts while an interrupt is being written ([`TurnStarter::hold`]);
//!   a restarted session is held the same way until it has its conversation;
//! - the doors run on different threads, and "is the session idle?" followed by
//!   a send must be one step, or two of them start a turn at once, or a message
//!   is queued just after the last look at the queue and stays there.
//!
//! It therefore also knows what the CLI never got and which turn it had not
//! finished, which a restart of the session must deliver ([`Undelivered`]).
//!
//! Plan `2026-12-26-structured-crash-resume-and-interrupt-race`, Design
//! decision 3.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};

use tracing::{info, warn};

use super::outgoing::Outgoing;
use super::resume::ConversationTurn;
use super::state::{SessionState, SessionStateTracker};

/// Maximum number of user messages waiting for the running turn to end.
const MAX_PENDING_MESSAGES: usize = 10;

/// What a session's CLI did not get to or not finish, for the restart that
/// replaces it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Undelivered {
    /// Messages the CLI never started on, oldest first.
    pub messages: Vec<Outgoing>,
    /// Messages it read but had not finished answering, oldest first. Resuming
    /// the conversation brings them back; replaying a stored one does not say
    /// that they are still to be done.
    pub started: Vec<Outgoing>,
    pub continues: Continues,
    pub cli_history: CliHistory,
    /// The operator asked to interrupt after the exit was judged.
    pub interrupted: bool,
}

/// Whether the CLI has the conversation that led up to its last turn.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum CliHistory {
    #[default]
    Complete,
    /// It never read the restart prompt that was to give it the conversation:
    /// these turns, then [`Undelivered::started`]. The stored copies of the
    /// started messages are still among the turns, because an operator who
    /// stops the session wants them mentioned but not carried out. The restart
    /// adds a note on those that were not stored.
    Unread(Vec<ConversationTurn>),
}

/// Whether there is a cut-off turn to continue.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Continues {
    /// If the exit cut one off, which only the exit can tell.
    #[default]
    IfCutOff,
    /// No: the turn had only just been sent, so [`Undelivered::messages`] holds
    /// it, and the conversation before it was complete.
    No,
    /// Yes, whatever the exit says: a restart was to continue it, but its own
    /// prompt was never read.
    Yes,
}

/// The turn started last.
struct StartedTurn {
    number: u64,
    owes: Undelivered,
}

pub struct TurnStarter {
    state: SessionStateTracker,
    /// Messages waiting for the running turn to end, oldest first.
    queue: Arc<Mutex<VecDeque<Outgoing>>>,
    user_has_interacted: Arc<AtomicBool>,
    /// Writes one user message to the CLI.
    send: Box<dyn Fn(&str) -> Result<(), String> + Send + Sync>,
    /// Tells the frontend that a queued message started a turn. Never called
    /// with a lock held: a listener may call back into the session.
    announce_processing: Box<dyn Fn() + Send + Sync>,
    /// Whether turns are held back ([`Self::hold`]). Locked from the look at the state
    /// until the turn has started, which is what makes that one step. Taken
    /// before the queue, state and stdin locks, and never while one is held.
    held: Mutex<bool>,
    /// What the turn started last still owes, until it is finished. Its
    /// messages count as undelivered until the CLI's first frame shows it read
    /// them: a write into the pipe of a dying CLI succeeds. Locked only for a
    /// moment, so the stdout thread never waits for a write.
    unfinished: Mutex<Option<StartedTurn>>,
    /// How many turns were started or tried, which numbers them.
    turns_started: AtomicU64,
    /// Whether the operator asked to interrupt the turn started last, even if
    /// the interrupt could not be written.
    interrupt_requested: AtomicBool,
}

impl TurnStarter {
    pub fn new(
        state: SessionStateTracker,
        queue: Arc<Mutex<VecDeque<Outgoing>>>,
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
            held: Mutex::new(false),
            unfinished: Mutex::new(None),
            turns_started: AtomicU64::new(0),
            interrupt_requested: AtomicBool::new(false),
        }
    }

    fn lock(&self) -> MutexGuard<'_, bool> {
        self.held.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn unfinished(&self) -> MutexGuard<'_, Option<StartedTurn>> {
        self.unfinished.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn queue(&self) -> MutexGuard<'_, VecDeque<Outgoing>> {
        self.queue.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// `owes` as the record of a new turn.
    fn new_turn(&self, owes: Undelivered) -> StartedTurn {
        let number = self.turns_started.fetch_add(1, Ordering::SeqCst);
        StartedTurn { number, owes }
    }

    /// Start the first turn. Refused, not queued, while turns are held: a
    /// prompt the runner wrote must not follow the operator's stop.
    pub fn start_first(&self, prompt: Outgoing) -> Result<(), String> {
        let held = self.lock();
        if *held {
            return Err("Cannot send initial prompt while another turn is being settled".into());
        }
        self.start_idle(&prompt.text(), Undelivered::message(prompt))
    }

    /// Call with `held` locked. `if_unread` is what to deliver again should the
    /// CLI die before it reads `prompt`.
    fn start_idle(&self, prompt: &str, if_unread: Undelivered) -> Result<(), String> {
        let state = self.state.get();
        if state != SessionState::Ready {
            return Err(format!("Cannot send initial prompt in state: {}", state));
        }
        self.write(prompt, if_unread)?;
        self.mark_processing()
    }

    /// Call with `held` locked.
    fn write(&self, text: &str, if_unread: Undelivered) -> Result<(), String> {
        // Before the write, because the first frame can come before it returns.
        let before = self.unfinished().replace(self.new_turn(if_unread));
        if let Err(e) = (self.send)(text) {
            *self.unfinished() = before;
            return Err(e);
        }
        self.interrupt_requested.store(false, Ordering::SeqCst);
        Ok(())
    }

    /// The CLI's output shows that it read what was sent last.
    pub fn first_frame_arrived(&self) {
        if let Some(turn) = self.unfinished().as_mut() {
            let owes = &mut turn.owes;
            owes.started.append(&mut owes.messages);
            owes.continues = Continues::IfCutOff;
            owes.cli_history = CliHistory::Complete;
        }
    }

    /// The turn the CLI's next frame belongs to. Ask before that frame moves the
    /// state: once the session is idle, any thread can start the next turn.
    pub fn running_turn(&self) -> Option<u64> {
        self.unfinished().as_ref().map(|turn| turn.number)
    }

    /// `turn` ended and is not to be tried again. A newer one is left alone.
    pub fn turn_finished(&self, turn: Option<u64>) {
        self.unfinished()
            .take_if(|unfinished| Some(unfinished.number) == turn);
    }

    /// The operator asked to interrupt the running turn, or the one that a dead
    /// CLI left behind.
    pub fn note_interrupt(&self) {
        self.interrupt_requested.store(true, Ordering::SeqCst);
    }

    /// Whether the operator asked to interrupt the turn started last, since this
    /// was last asked.
    pub fn take_interrupt_request(&self) -> bool {
        self.interrupt_requested.swap(false, Ordering::SeqCst)
    }

    /// Take everything the CLI did not get to or not finish, once it is gone.
    pub fn take_undelivered(&self) -> Undelivered {
        // A message moves from the queue to `unfinished` under this lock.
        let _held = self.lock();
        let unfinished = self.unfinished().take();
        let mut undelivered = unfinished.map(|turn| turn.owes).unwrap_or_default();
        undelivered.messages.extend(self.queue().drain(..));
        undelivered.interrupted = self.take_interrupt_request();
        undelivered
    }

    /// Send an operator's message now if the session is idle, else queue it
    /// behind the running turn. Returns true if sent, false if queued.
    pub fn send_or_queue(&self, message: Outgoing) -> Result<bool, String> {
        let held = self.lock();
        let state = self.state.get();
        if !state.can_send_message() {
            return Err(format!("Cannot send message in state: {}", state));
        }
        if state == SessionState::Ready && !*held {
            self.write(&message.text(), Undelivered::message(message))?;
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
        let chars = message.text().len();
        queue.push_back(message);
        info!(
            "Queued user message ({chars} chars, {} in queue)",
            queue.len()
        );
        Ok(false)
    }

    /// A turn ended: start the next queued message's turn, if there is one.
    /// While turns are held this does nothing, and the end of the hold does it
    /// instead.
    pub fn send_next(&self) {
        let held = self.lock();
        if !*held {
            self.start_next_queued();
        }
        // Another thread may have started the next turn before the caller
        // announced the end of the last one. Saying `Processing` again leaves
        // the frontend with the state the session is in.
        let processing = self.state.get() == SessionState::Processing;
        drop(held);
        if processing {
            (self.announce_processing)();
        }
    }

    /// Let no turn start until the returned hold is dropped, which then starts
    /// the next queued message's turn if the session is idle. `None` when
    /// somebody else holds them.
    #[must_use]
    pub fn hold(&self) -> Option<TurnHold<'_>> {
        let mut held = self.lock();
        if *held {
            return None;
        }
        *held = true;
        Some(TurnHold(self))
    }

    /// Call with `held` locked. Returns whether a turn started.
    fn start_next_queued(&self) -> bool {
        if self.state.get() != SessionState::Ready {
            return false;
        }
        let Some(message) = self.queue().front().cloned() else {
            return false;
        };
        let text = message.text();
        info!("Sending queued user message ({} chars)", text.len());
        if let Err(e) = self.write(&text, Undelivered::message(message)) {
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

impl Undelivered {
    fn message(message: Outgoing) -> Self {
        Self {
            messages: vec![message],
            continues: Continues::No,
            ..Self::default()
        }
    }
}

/// See [`TurnStarter::hold`]. Released by dropping it, so an early return or a
/// panic cannot leave the session unable to start a turn.
pub struct TurnHold<'a>(&'a TurnStarter);

impl TurnHold<'_> {
    /// Start the turn this hold was taken for, ahead of everything queued
    /// meanwhile. If it cannot start, it is still owed, so the restart after
    /// this one finds it.
    pub fn start(&self, prompt: &str, if_unread: Undelivered) -> Result<(), String> {
        let _held = self.0.lock();
        let started = self.0.start_idle(prompt, if_unread.clone());
        if started.is_err() {
            *self.0.unfinished() = Some(self.0.new_turn(if_unread));
        }
        started
    }
}

impl Drop for TurnHold<'_> {
    fn drop(&mut self) {
        let mut held = self.0.lock();
        *held = false;
        let started = self.0.start_next_queued();
        drop(held);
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
        pub queue: Arc<Mutex<VecDeque<Outgoing>>>,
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

    /// A message from a door that does not store it.
    pub fn typed(text: &str) -> Outgoing {
        Outgoing::unstored(text)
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
    use super::test_support::{harness, tracker_at, typed};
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
        assert_eq!(h.turns.send_or_queue(typed("one")), Ok(true));
        assert_eq!(state.get(), SessionState::Processing);
        assert_eq!(h.turns.send_or_queue(typed("two")), Ok(false));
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
        let hold = h.turns.hold().expect("free");
        assert_eq!(h.turns.send_or_queue(typed("typed")), Ok(false));
        h.turns.send_next();
        assert!(h.turns.start_first(typed("prompt")).is_err());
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
        h.turns.send_or_queue(typed("next")).unwrap();
        drop(h.turns.hold());
        assert!(h.wire().is_empty());
        state.transition(SessionState::Ready).unwrap();
        h.turns.send_next();
        assert_eq!(h.wire(), ["next"]);
    }

    fn undelivered(started: &[&str], messages: &[&str], continues: Continues) -> Undelivered {
        let owned = |texts: &[&str]| texts.iter().map(|m| typed(m)).collect();
        Undelivered {
            messages: owned(messages),
            started: owned(started),
            continues,
            ..Undelivered::default()
        }
    }

    /// A message written to a CLI that dies before its first frame was not
    /// delivered; after that frame, only the queue behind it was not.
    #[test]
    fn what_the_cli_never_read_is_undelivered() {
        let state = tracker_at(READY);
        let h = harness(&state);
        h.turns.send_or_queue(typed("sent")).unwrap();
        h.turns.send_or_queue(typed("queued")).unwrap();
        assert_eq!(
            h.turns.take_undelivered(),
            undelivered(&[], &["sent", "queued"], Continues::No)
        );
        assert_eq!(h.turns.take_undelivered(), Undelivered::default());

        let state = tracker_at(READY);
        let h = harness(&state);
        h.turns.send_or_queue(typed("sent")).unwrap();
        h.turns.send_or_queue(typed("queued")).unwrap();
        h.turns.first_frame_arrived();
        assert_eq!(
            h.turns.take_undelivered(),
            undelivered(&["sent"], &["queued"], Continues::IfCutOff)
        );

        // The same for a message that went through the queue.
        let state = tracker_at(PROCESSING);
        let h = harness(&state);
        h.turns.send_or_queue(typed("next")).unwrap();
        state.transition(SessionState::Ready).unwrap();
        h.turns.send_next();
        assert_eq!(
            h.turns.take_undelivered(),
            undelivered(&[], &["next"], Continues::No)
        );
    }

    /// The running turn is remembered to its end, not only to its first frame.
    #[test]
    fn a_turn_is_unfinished_until_it_ends() {
        let state = tracker_at(READY);
        let h = harness(&state);
        h.turns.send_or_queue(typed("task")).unwrap();
        h.turns.first_frame_arrived();
        h.turns.first_frame_arrived();
        assert_eq!(h.turns.take_undelivered().started, [typed("task")]);

        let state = tracker_at(READY);
        let h = harness(&state);
        h.turns.send_or_queue(typed("task")).unwrap();
        h.turns.first_frame_arrived();
        h.turns.turn_finished(h.turns.running_turn());
        assert_eq!(h.turns.take_undelivered(), Undelivered::default());
    }

    /// An interrupt asked for while a restart is under way is handed to it.
    #[test]
    fn a_late_interrupt_reaches_the_restart() {
        let state = tracker_at(PROCESSING);
        let h = harness(&state);
        h.turns.note_interrupt();
        assert!(h.turns.take_interrupt_request(), "the exit is judged by it");
        h.turns.note_interrupt();
        assert!(h.turns.take_undelivered().interrupted);
        assert!(!h.turns.take_undelivered().interrupted);
    }

    /// The operator's interrupt is remembered until the next turn starts; a
    /// turn that could not be sent has not started.
    #[test]
    fn an_interrupt_request_lasts_until_the_next_turn_starts() {
        let state = tracker_at(PROCESSING);
        let h = harness(&state);
        h.turns.note_interrupt();
        state.transition(SessionState::Ready).unwrap();
        h.broken.store(true, Ordering::SeqCst);
        assert!(h.turns.send_or_queue(typed("next")).is_err());
        assert!(h.turns.take_interrupt_request());
        h.turns.note_interrupt();
        h.broken.store(false, Ordering::SeqCst);
        h.turns.send_or_queue(typed("next")).unwrap();
        assert!(!h.turns.take_interrupt_request());
    }

    /// A restart's own turn goes ahead of a message that arrives before it.
    #[test]
    fn a_holders_turn_goes_before_what_arrives_meanwhile() {
        let state = tracker_at(READY);
        let h = harness(&state);
        let hold = h.turns.hold().unwrap();
        assert_eq!(h.turns.send_or_queue(typed("typed")), Ok(false));
        let owed = undelivered(&["task"], &["old"], Continues::Yes);
        hold.start("continue", owed).unwrap();
        drop(hold);
        assert_eq!(h.wire(), ["continue"]);
        // Its CLI dies unread: the messages it carried come first.
        assert_eq!(
            h.turns.take_undelivered(),
            undelivered(&["task"], &["old", "typed"], Continues::Yes)
        );
    }

    /// A restart's turn that cannot be sent is still owed, with its messages.
    #[test]
    fn a_holders_unsent_turn_is_still_owed() {
        let state = tracker_at(READY);
        let h = harness(&state);
        let hold = h.turns.hold().unwrap();
        h.turns.send_or_queue(typed("typed")).unwrap();
        h.broken.store(true, Ordering::SeqCst);
        let owed = undelivered(&["task"], &["one", "two"], Continues::Yes);
        assert!(hold.start("continue", owed).is_err());
        drop(hold);
        assert_eq!(
            h.turns.take_undelivered(),
            undelivered(&["task"], &["one", "two", "typed"], Continues::Yes)
        );
    }

    #[test]
    fn only_one_holder_at_a_time() {
        let state = tracker_at(PROCESSING);
        let h = harness(&state);
        let hold = h.turns.hold();
        assert!(hold.is_some());
        assert!(h.turns.hold().is_none());
        drop(hold);
        assert!(h.turns.hold().is_some());
    }

    /// A message that could not be sent stays queued, for a restart to deliver.
    #[test]
    fn an_unsent_queued_message_is_kept() {
        let state = tracker_at(PROCESSING);
        let h = harness(&state);
        h.turns.send_or_queue(typed("next")).unwrap();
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
            let hold = h.turns.hold().unwrap();
            thread::scope(|s| {
                s.spawn(move || drop(hold));
                s.spawn(|| h.turns.send_or_queue(typed("typed")).unwrap());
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
            h.queue.lock().unwrap().push_back(typed("next"));
            let hold = h.turns.hold().unwrap();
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
