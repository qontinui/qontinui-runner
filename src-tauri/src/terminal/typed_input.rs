//! What people type into one terminal, on its way to the program.
//!
//! A program that does not read blocks the write into its terminal. So typing
//! only queues here ([`TypedInput::push`]), and a thread writes it, in order.
//! Then a stuck program stops its own typing and nobody else's: not the command
//! thread all terminals share, nor the relay's read loop. The thread lives only
//! while something is typed.

use std::collections::VecDeque;
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::{Duration, Instant};

/// Prefixes the refusal of text for which there is no room.
pub const TERMINAL_INPUT_FULL: &str = "TERMINAL_INPUT_FULL";

/// How much may wait. One piece of any size is accepted when nothing waits.
const ROOM: usize = 1 << 20;

/// What an entry counts at least, so that single keys cannot pile up either.
const LEAST: usize = 64;

/// How long the thread waits for more before it ends.
const QUIET: Duration = Duration::from_secs(2);

/// A write that takes this long is logged when more is typed behind it.
const STUCK: Duration = Duration::from_secs(3);

/// The typed input of one terminal. `C` says who typed it.
pub struct TypedInput<C> {
    shared: Arc<Shared<C>>,
}

struct Shared<C> {
    terminal_id: String,
    quiet: Duration,
    state: Mutex<State<C>>,
    changed: Condvar,
}

struct State<C> {
    waiting: VecDeque<(Vec<u8>, C)>,
    /// What the waiting entries and the one being written count.
    pending: usize,
    /// Entries ever accepted, and those that are written or given up.
    accepted: u64,
    done: u64,
    /// A thread takes the entries.
    running: bool,
    writing_since: Option<Instant>,
    /// It is logged that this write takes long.
    told: bool,
    closed: bool,
}

fn weight(data: &[u8]) -> usize {
    data.len().max(LEAST)
}

impl<C: Send + 'static> TypedInput<C> {
    pub fn new(terminal_id: &str) -> Self {
        Self::with_quiet(terminal_id, QUIET)
    }

    fn with_quiet(terminal_id: &str, quiet: Duration) -> Self {
        Self {
            shared: Arc::new(Shared {
                terminal_id: terminal_id.to_string(),
                quiet,
                state: Mutex::new(State {
                    waiting: VecDeque::new(),
                    pending: 0,
                    accepted: 0,
                    done: 0,
                    running: false,
                    writing_since: None,
                    told: false,
                    closed: false,
                }),
                changed: Condvar::new(),
            }),
        }
    }

    /// Accept `data` to be written behind all that was accepted before. `write`
    /// does it, on this terminal's typing thread. Never waits, and refuses what
    /// has no room ([`TERMINAL_INPUT_FULL`]); what waits already stays.
    pub fn push(
        &self,
        data: &[u8],
        caller: C,
        write: impl Fn(&[u8], C) -> Result<(), String> + Send + Sync + 'static,
    ) -> Result<(), String> {
        let shared = &self.shared;
        let mut state = shared.lock();
        if state.closed {
            return Err(format!("terminal {} is closed", shared.terminal_id));
        }
        if state
            .writing_since
            .is_some_and(|since| since.elapsed() >= STUCK)
            && !state.told
        {
            state.told = true;
            tracing::warn!(
                terminal_id = %shared.terminal_id,
                "the program does not read its input; what is typed waits"
            );
        }
        if state.pending > 0 && state.pending + weight(data) > ROOM {
            return Err(format!(
                "{TERMINAL_INPUT_FULL}: terminal {} does not read its input, and no more can wait.",
                shared.terminal_id
            ));
        }
        state.pending += weight(data);
        state.accepted += 1;
        state.waiting.push_back((data.to_vec(), caller));
        shared.changed.notify_all();
        if state.running {
            return Ok(());
        }
        state.running = true;
        drop(state);

        let write = Arc::new(write);
        let (theirs, writes) = (Arc::clone(shared), Arc::clone(&write));
        let started = std::thread::Builder::new()
            .name("terminal-typing".to_string())
            .spawn(move || theirs.write_all(&*writes, theirs.quiet));
        if let Err(e) = started {
            tracing::warn!(
                terminal_id = %shared.terminal_id,
                "no thread for typed input ({e}); it is written by its sender"
            );
            shared.write_all(&*write, Duration::ZERO);
        }
        Ok(())
    }

    /// Wait until all that is accepted by now is written or given up, `limit` at
    /// the longest. `false`: it is not.
    pub fn wait_through(&self, limit: Duration) -> bool {
        let state = self.shared.lock();
        let upto = state.accepted;
        let (state, _) = self
            .shared
            .changed
            .wait_timeout_while(state, limit, |s| s.done < upto)
            .unwrap_or_else(|e| e.into_inner());
        state.done >= upto
    }

    /// Accepted text is not in the terminal yet.
    pub fn is_waiting(&self) -> bool {
        self.shared.lock().pending > 0
    }

    /// Not even a key would be accepted.
    pub fn is_full(&self) -> bool {
        self.shared.lock().pending + LEAST > ROOM
    }

    /// The terminal is closed: give up what waits. Does not wait for a write
    /// that is under way.
    pub fn close(&self) {
        let mut state = self.shared.lock();
        state.closed = true;
        state.give_up_waiting();
        self.shared.changed.notify_all();
    }
}

impl<C> State<C> {
    /// Returns how many bytes are lost.
    fn give_up_waiting(&mut self) -> usize {
        let mut lost = 0;
        for (data, _) in self.waiting.drain(..) {
            lost += data.len();
            self.pending -= weight(&data);
            self.done += 1;
        }
        lost
    }
}

impl<C> Shared<C> {
    fn lock(&self) -> MutexGuard<'_, State<C>> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Write entry after entry, until none has come for `quiet`.
    fn write_all(&self, write: &dyn Fn(&[u8], C) -> Result<(), String>, quiet: Duration) {
        loop {
            let state = self.lock();
            let (mut state, _) = self
                .changed
                .wait_timeout_while(state, quiet, |s| s.waiting.is_empty() && !s.closed)
                .unwrap_or_else(|e| e.into_inner());
            let Some((data, caller)) = state.waiting.pop_front() else {
                state.running = false;
                return;
            };
            state.writing_since = Some(Instant::now());
            state.told = false;
            drop(state);

            // A panic must not leave the terminal without a thread that writes.
            let written =
                std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| write(&data, caller)))
                    .unwrap_or_else(|_| Err("the write panicked".to_string()));

            let mut state = self.lock();
            state.writing_since = None;
            state.pending -= weight(&data);
            state.done += 1;
            if let Err(error) = written {
                // No Enter may arrive behind text that is missing.
                let behind = state.give_up_waiting();
                tracing::warn!(
                    terminal_id = %self.terminal_id,
                    %error,
                    bytes = data.len() + behind,
                    "typed input is lost"
                );
            }
            self.changed.notify_all();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc;

    const SOON: Duration = Duration::from_secs(20);

    /// A program that reads only when it is told to.
    #[derive(Clone, Default)]
    struct Program {
        got: Arc<Mutex<Vec<Vec<u8>>>>,
        reads: Arc<(Mutex<bool>, Condvar)>,
        /// The number of the write that fails.
        fails: Option<usize>,
    }

    impl Program {
        fn that_reads() -> Self {
            let program = Self::default();
            program.read();
            program
        }

        fn read(&self) {
            *self.reads.0.lock().unwrap() = true;
            self.reads.1.notify_all();
        }

        fn write(&self) -> impl Fn(&[u8], ()) -> Result<(), String> + Send + Sync + 'static {
            let program = self.clone();
            move |data, ()| {
                let reads = program.reads.0.lock().unwrap();
                drop(program.reads.1.wait_while(reads, |reads| !*reads).unwrap());
                let mut got = program.got.lock().unwrap();
                got.push(data.to_vec());
                match program.fails {
                    Some(n) if n == got.len() => Err("broken".to_string()),
                    _ => Ok(()),
                }
            }
        }

        fn text(&self) -> String {
            String::from_utf8(self.got.lock().unwrap().concat()).unwrap()
        }
    }

    fn until(what: &str, holds: impl Fn() -> bool) {
        let start = Instant::now();
        while !holds() {
            assert!(start.elapsed() < SOON, "{what}");
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    #[test]
    fn typed_text_arrives_in_order() {
        let (typed, program) = (TypedInput::new("t"), Program::that_reads());
        let mut all = String::new();
        for n in 0..10_000 {
            let key = format!("{n},");
            all.push_str(&key);
            typed.push(key.as_bytes(), (), program.write()).unwrap();
        }
        assert!(typed.wait_through(SOON));
        assert_eq!(program.text(), all);
        assert!(!typed.is_waiting());
    }

    #[test]
    fn a_program_that_does_not_read_holds_nobody_up_and_loses_nothing() {
        let (typed, program) = (TypedInput::new("t"), Program::default());
        // One large paste is always taken.
        let (done, came_back) = mpsc::channel();
        let (theirs, write) = (Arc::clone(&typed.shared), program.write());
        std::thread::spawn(move || {
            let paste = vec![b'a'; 5 * ROOM];
            let typed = TypedInput { shared: theirs };
            done.send(typed.push(&paste, (), write)).unwrap();
        });
        came_back.recv_timeout(SOON).expect("typing waits").unwrap();
        let refused = typed.push(b"x", (), program.write()).unwrap_err();
        assert!(refused.starts_with(TERMINAL_INPUT_FULL), "{refused}");
        assert!(typed.is_full());
        assert!(typed.is_waiting());
        assert!(!typed.wait_through(Duration::from_millis(20)));
        program.read();
        assert!(typed.wait_through(SOON));
        typed.push(b"y", (), program.write()).unwrap();
        assert!(typed.wait_through(SOON));
        assert_eq!(program.text(), "a".repeat(5 * ROOM) + "y");
    }

    #[test]
    fn a_full_queue_keeps_what_waits() {
        let (typed, program) = (TypedInput::new("t"), Program::default());
        let mut taken = 0;
        while typed.push(b"k", (), program.write()).is_ok() {
            taken += 1;
        }
        assert_eq!(taken, ROOM / LEAST);
        program.read();
        assert!(typed.wait_through(SOON));
        assert_eq!(program.text(), "k".repeat(taken));
    }

    #[test]
    fn what_waits_behind_a_failed_write_is_dropped() {
        let (typed, program) = (
            TypedInput::new("t"),
            Program {
                fails: Some(1),
                ..Program::default()
            },
        );
        for part in ["rm -r ", "./old", "\r"] {
            typed.push(part.as_bytes(), (), program.write()).unwrap();
        }
        program.read();
        assert!(typed.wait_through(SOON));
        assert_eq!(program.text(), "rm -r ");
        typed.push(b"ls", (), program.write()).unwrap();
        assert!(typed.wait_through(SOON));
        assert_eq!(program.text(), "rm -r ls");
    }

    #[test]
    fn a_write_that_panics_does_not_end_typing() {
        let (typed, program) = (TypedInput::new("t"), Program::that_reads());
        typed.push(b"a", (), |_, ()| panic!("on purpose")).unwrap();
        assert!(typed.wait_through(SOON));
        // The same thread writes on, with the write it began with.
        until("its thread ends", || !typed.shared.lock().running);
        typed.push(b"b", (), program.write()).unwrap();
        assert!(typed.wait_through(SOON));
        assert_eq!(program.text(), "b");
    }

    #[test]
    fn its_thread_ends_when_nothing_is_typed_or_the_terminal_closes() {
        let (typed, program) = (
            TypedInput::with_quiet("t", Duration::from_millis(50)),
            Program::that_reads(),
        );
        typed.push(b"a", (), program.write()).unwrap();
        until("it stays", || !typed.shared.lock().running);

        let (typed, program) = (TypedInput::new("t"), Program::default());
        typed.push(b"a", (), program.write()).unwrap();
        until("it does not start", || {
            typed.shared.lock().writing_since.is_some()
        });
        typed.push(b"b", (), program.write()).unwrap();
        typed.close();
        assert!(typed.push(b"c", (), program.write()).is_err());
        program.read();
        until("it goes on", || !typed.shared.lock().running);
        assert_eq!(program.text(), "a");
    }
}
