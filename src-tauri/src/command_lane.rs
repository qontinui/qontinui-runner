//! The command threads: the app's Tauri commands run here, never on the window
//! thread.
//!
//! Tauri calls a command that is not `async` on the thread that received it,
//! which is the window's own. While such a command runs, the window cannot
//! repaint, move or close, and Windows marks it "not responding". One slow file
//! read in one command is enough (plan
//! `2026-12-29-selecting-a-terminal-tab-runs-slow-commands-on-the-window-thread`).
//!
//! So the router in `main.rs` hands every command to [`CommandLanes`] and
//! returns at once. There are three lanes. Each is ONE thread that runs its
//! commands in the order they arrived:
//!
//! - the commands of a terminal's live stream ([`TERMINAL_STREAM`]), whose order
//!   among each other matters and which must not wait for anything else, or
//!   typing would;
//! - the two of the clipboard ([`CLIPBOARD`]), so that a paste brings the copy
//!   made just before it. They may wait for another program, which must hold up
//!   neither typing nor the rest, and copying goes on while a terminal takes no
//!   input;
//! - all others. A new command belongs here, without anyone having to say so.
//!
//! What this does not do is make a slow command fast: the commands behind it in
//! its lane wait. So work that reads many files, starts a process or asks the
//! network still belongs in an `async` command over `spawn_blocking_tracked`.
//! [`LaneReport`] names the command that is running and the ones that were slow,
//! the page is told while one holds up the others ([`HeldUp`]), and
//! `health_monitor` reports one that does not end.

use std::collections::{BTreeMap, HashMap};
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};
use std::time::{Duration, Instant};

use serde::Serialize;

/// The commands of a terminal's live stream. They only touch sessions in memory,
/// one each (`terminal_set_visibility` several). `terminal_write` too: it hands the
/// text to the terminal's typing thread, and only that waits for the program.
pub const TERMINAL_STREAM: &[&str] = &[
    "terminal_ack",
    "terminal_flow_reset",
    "terminal_get_bracketed_paste",
    "terminal_get_grid",
    "terminal_get_scrollback",
    "terminal_grid_text",
    "terminal_resize",
    "terminal_set_visibility",
    "terminal_write",
];

/// Copying and pasting. Both wait for whichever program owns the clipboard.
pub const CLIPBOARD: &[&str] = &["clipboard_read_text", "clipboard_write_text"];

/// A command that has run this long holds up the ones behind it.
pub const HELD_UP: Duration = Duration::from_secs(3);

/// The event that tells the page so, with a [`HeldUp`] in it.
pub const HELD_UP_EVENT: &str = "commands-held-up";

/// The event with which a page asks for that one, and for the window's last
/// freeze (`window_freeze_notice.rs`): when it starts to listen, it may have
/// missed them.
pub const ASK_EVENT: &str = "ask-window-trouble";

/// The main thread's own reservation (`build.rs`, `.cargo/config.toml`), for the
/// reason given there: in an unoptimised build the generated handler alone needs
/// about 916 KB of stack.
const STACK_BYTES: usize = 8 * 1024 * 1024;

/// A command that ran at least this long is counted in [`LaneReport::slow`].
const SLOW: Duration = Duration::from_millis(250);

/// …and one that ran this long is also logged.
const LOG_SLOW: Duration = Duration::from_secs(1);

/// How many commands [`LaneReport::slow`] names.
const SLOW_NAMED: usize = 20;

/// The command that is running now.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RunningCommand {
    pub command: String,
    pub running_ms: u64,
}

/// A command that took at least 250 ms, once or more often.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SlowCommand {
    pub command: String,
    pub times: u64,
    pub longest_ms: u64,
}

/// What one lane is doing, and what has been slow in it since the start. Names
/// and times only: never an argument or a result, for the reason
/// `tauri_command_audit` gives.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LaneReport {
    pub running: Option<RunningCommand>,
    /// Commands that wait for the running one.
    pub waiting: usize,
    pub completed: u64,
    pub panicked: u64,
    /// The longest first.
    pub slow: Vec<SlowCommand>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LanesReport {
    pub terminals: LaneReport,
    pub clipboard: LaneReport,
    pub others: LaneReport,
}

/// Sent when others wait for a command that has been running for [`HELD_UP`],
/// and again, with no command, when it has ended.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct HeldUp {
    /// Whether typed text is what waits.
    pub typing: bool,
    pub by: Option<RunningCommand>,
}

struct Job {
    command: String,
    /// Runs the command. `false`: nobody handles a command of that name.
    handle: Box<dyn FnOnce(&str) -> bool + Send>,
    /// Answers the page when `handle` did not.
    reject: Box<dyn FnOnce(String) + Send>,
}

struct Shared {
    /// Accepted and not finished: the waiting commands and the running one.
    unfinished: AtomicUsize,
    progress: Mutex<Progress>,
    held_up_after: Duration,
    on_held_up: Box<dyn Fn(Option<RunningCommand>) + Send + Sync>,
    on_panic: fn(),
}

#[derive(Default)]
struct Progress {
    running: Option<Running>,
    panicked: u64,
    /// By command name. Only names that somebody handles, so that a page asking
    /// for commands that do not exist cannot grow it.
    runs: HashMap<String, Runs>,
}

struct Running {
    command: String,
    since: Instant,
    /// Whether `on_held_up` has been told about it.
    told: bool,
}

#[derive(Default)]
struct Runs {
    completed: u64,
    slow: u64,
    longest: Duration,
}

impl Progress {
    /// Count a run that has ended.
    fn count(&mut self, command: String, took: Duration) {
        let runs = self.runs.entry(command).or_default();
        runs.completed += 1;
        runs.slow += u64::from(took >= SLOW);
        runs.longest = runs.longest.max(took);
    }
}

impl Shared {
    fn progress(&self) -> MutexGuard<'_, Progress> {
        self.progress.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Run `step`. A panic in it ends the step, not the thread.
    fn catch<T>(&self, step: impl FnOnce() -> T) -> Option<T> {
        let result = catch_unwind(AssertUnwindSafe(step));
        if result.is_err() {
            (self.on_panic)();
        }
        result.ok()
    }

    /// Tell that others wait for the running command: once, or `again` for
    /// somebody who may have missed it.
    fn tell_if_held_up(&self, again: bool) {
        if self.unfinished.load(Ordering::SeqCst) < 2 {
            return;
        }
        let mut progress = self.progress();
        let Some(running) = progress.running.as_mut() else {
            return;
        };
        if (running.told && !again) || running.since.elapsed() < self.held_up_after {
            return;
        }
        running.told = true;
        let by = running.report();
        drop(progress);
        tracing::warn!(
            command = by.command,
            running_ms = by.running_ms,
            "a command is still running and others wait for it"
        );
        (self.on_held_up)(Some(by));
        // It may have ended, and said so, before this was said.
        let still_running = self.progress().running.as_ref().is_some_and(|r| r.told);
        if !still_running {
            (self.on_held_up)(None);
        }
    }
}

impl Running {
    fn report(&self) -> RunningCommand {
        RunningCommand {
            command: self.command.clone(),
            running_ms: millis(self.since.elapsed()),
        }
    }
}

/// One thread and its queue.
struct CommandLane {
    /// `None` when the thread could not be started. Commands then run on the
    /// caller, as they did before there were lanes.
    jobs: Option<Sender<Job>>,
    shared: Arc<Shared>,
}

impl CommandLane {
    fn start(
        thread_name: &str,
        held_up_after: Duration,
        on_held_up: impl Fn(Option<RunningCommand>) + Send + Sync + 'static,
        on_panic: fn(),
    ) -> Self {
        let (jobs, inbox) = mpsc::channel::<Job>();
        let shared = Arc::new(Shared {
            unfinished: AtomicUsize::new(0),
            progress: Mutex::default(),
            held_up_after,
            on_held_up: Box::new(on_held_up),
            on_panic,
        });
        let lane = Arc::clone(&shared);
        let started = std::thread::Builder::new()
            .name(thread_name.to_string())
            .stack_size(STACK_BYTES)
            .spawn(move || {
                for job in inbox {
                    run(&lane, job);
                }
            });
        if let Err(error) = &started {
            tracing::error!(%error, thread_name, "no command thread: these commands run on the window thread");
        }
        Self {
            jobs: started.is_ok().then_some(jobs),
            shared,
        }
    }

    /// Run `command` after everything submitted before it. Never waits.
    fn submit(
        &self,
        command: String,
        handle: impl FnOnce(&str) -> bool + Send + 'static,
        reject: impl FnOnce(String) + Send + 'static,
    ) {
        let job = Job {
            command,
            handle: Box::new(handle),
            reject: Box::new(reject),
        };
        self.shared.unfinished.fetch_add(1, Ordering::SeqCst);
        let refused = match &self.jobs {
            Some(jobs) => jobs.send(job).err().map(|e| e.0),
            None => Some(job),
        };
        match refused {
            Some(job) => run(&self.shared, job),
            None => self.shared.tell_if_held_up(false),
        }
    }

    /// Hears once every command submitted before this call has run.
    fn marker(&self) -> Receiver<()> {
        let (done, is_done) = mpsc::channel();
        if self.shared.unfinished.load(Ordering::SeqCst) == 0 {
            let _ = done.send(());
        } else {
            // Not handled, like a name nobody knows: it is not a command's run.
            let handle = move |_: &str| {
                let _ = done.send(());
                false
            };
            self.submit("(flush)".to_string(), handle, |_| {});
        }
        is_done
    }

    fn report(&self) -> LaneReport {
        let progress = self.shared.progress();
        let running = progress.running.as_ref().map(Running::report);
        let mut slow: Vec<_> = progress.runs.iter().filter(|(_, r)| r.slow > 0).collect();
        slow.sort_unstable_by_key(|(name, r)| (std::cmp::Reverse(r.longest), *name));
        LaneReport {
            waiting: self
                .shared
                .unfinished
                .load(Ordering::SeqCst)
                .saturating_sub(usize::from(running.is_some())),
            running,
            completed: progress.runs.values().map(|r| r.completed).sum(),
            panicked: progress.panicked,
            slow: slow
                .into_iter()
                .take(SLOW_NAMED)
                .map(|(command, r)| SlowCommand {
                    command: command.clone(),
                    times: r.slow,
                    longest_ms: millis(r.longest),
                })
                .collect(),
        }
    }
}

/// One command from start to finish. A panic ends the command, not the lane.
fn run(shared: &Shared, job: Job) {
    let Job {
        command,
        handle,
        reject,
    } = job;
    let since = Instant::now();
    shared.progress().running = Some(Running {
        command: command.clone(),
        since,
        told: false,
    });

    let handled = shared.catch(|| handle(&command));
    let refusal = match handled {
        Some(true) => None,
        // Word for word what Tauri answers when the app's handler returns
        // `false`. The router has already returned `true` for this command.
        Some(false) => Some(format!("Command {command} not found")),
        None => Some(format!("Command {command} panicked")),
    };
    if let Some(message) = refusal {
        // A command that panicked after it had answered makes this panic too.
        shared.catch(|| reject(message));
    }

    let took = since.elapsed();
    let mut progress = shared.progress();
    let told = progress.running.take().is_some_and(|running| running.told);
    progress.panicked += u64::from(handled.is_none());
    if handled != Some(false) {
        progress.count(command.clone(), took);
    }
    drop(progress);
    let waited_for_it = shared.unfinished.fetch_sub(1, Ordering::SeqCst) - 1;
    if took >= LOG_SLOW {
        tracing::warn!(
            command,
            took_ms = millis(took),
            waited_for_it,
            "slow command: every command behind it waited"
        );
    }
    if told {
        (shared.on_held_up)(None);
    }
}

fn millis(duration: Duration) -> u64 {
    u64::try_from(duration.as_millis()).unwrap_or(u64::MAX)
}

pub struct CommandLanes {
    terminals: CommandLane,
    clipboard: CommandLane,
    others: CommandLane,
}

impl CommandLanes {
    fn start(
        held_up_after: Duration,
        tell: impl Fn(HeldUp) + Send + Sync + 'static,
        on_panic: fn(),
    ) -> Self {
        let tell = Arc::new(tell);
        let lane = |thread_name, typing| {
            let tell = Arc::clone(&tell);
            let on_held_up = move |by| tell(HeldUp { typing, by });
            CommandLane::start(thread_name, held_up_after, on_held_up, on_panic)
        };
        Self {
            terminals: lane("ui-terminals", true),
            // The page is not told: its notice speaks of typing and buttons, and
            // both go on. The log and `/health` name the command.
            clipboard: CommandLane::start("ui-clipboard", held_up_after, |_| {}, on_panic),
            others: lane("ui-commands", false),
        }
    }

    fn all(&self) -> [&CommandLane; 3] {
        [&self.terminals, &self.clipboard, &self.others]
    }

    /// Run `command` after everything submitted to its lane before it. Never
    /// waits.
    ///
    /// `handle` gets the command's name and answers whether anyone handles it.
    /// If nobody does, or if `handle` panics, `reject` gets the message for the
    /// page, whose promise would otherwise never settle.
    pub fn submit(
        &self,
        command: String,
        handle: impl FnOnce(&str) -> bool + Send + 'static,
        reject: impl FnOnce(String) + Send + 'static,
    ) {
        let lane = if TERMINAL_STREAM.contains(&command.as_str()) {
            &self.terminals
        } else if CLIPBOARD.contains(&command.as_str()) {
            &self.clipboard
        } else {
            &self.others
        };
        lane.submit(command, handle, reject);
    }

    /// Wait until every command submitted before this call has run, at most
    /// `limit`. Answers whether they all did.
    ///
    /// Not for the window thread: the command being waited for may itself be
    /// asking that thread something.
    pub fn flush(&self, limit: Duration) -> bool {
        let deadline = Instant::now() + limit;
        let markers = self.all().map(CommandLane::marker);
        markers.iter().all(|reached| {
            let left = deadline.saturating_duration_since(Instant::now());
            reached.recv_timeout(left).is_ok()
        })
    }

    /// Tell the page if a command holds up others: once, or `again` for a page
    /// that may have missed it. [`CommandLanes::submit`] does this too, but when
    /// nothing more is submitted, somebody else has to.
    pub fn tell_if_held_up(&self, again: bool) {
        for lane in self.all() {
            lane.shared.tell_if_held_up(again);
        }
    }

    /// The command that has been running longest.
    pub fn running(&self) -> Option<RunningCommand> {
        let lanes = self.all().map(|lane| lane.shared.progress());
        let running = lanes.iter().filter_map(|lane| lane.running.as_ref());
        running.min_by_key(|r| r.since).map(Running::report)
    }

    pub fn report(&self) -> LanesReport {
        LanesReport {
            terminals: self.terminals.report(),
            clipboard: self.clipboard.report(),
            others: self.others.report(),
        }
    }

    /// How often each command has run since the start.
    pub fn runs(&self) -> BTreeMap<String, u64> {
        let mut all = BTreeMap::new();
        for lane in self.all() {
            for (command, runs) in &lane.shared.progress().runs {
                *all.entry(command.clone()).or_default() += runs.completed;
            }
        }
        all
    }
}

static LANES: OnceLock<CommandLanes> = OnceLock::new();

/// Start the app's lanes, before the window that will use them exists. `tell`
/// is called on a thread of its own; `on_panic` is called on the one whose
/// command has just panicked.
pub fn start(tell: impl Fn(HeldUp) + Send + 'static, on_panic: fn()) {
    LANES.get_or_init(|| CommandLanes::start(HELD_UP, on_its_own_thread(tell), on_panic));
}

/// `tell` on a thread of its own, in the order it is called. Telling the page can
/// mean waiting for the window: `emit` takes a lock that the window thread holds
/// while it sends the page something itself. Nobody who calls this may wait for
/// the window, least of all `health_monitor`, which watches it.
fn on_its_own_thread(
    tell: impl Fn(HeldUp) + Send + 'static,
) -> impl Fn(HeldUp) + Send + Sync + 'static {
    let (send, to_tell) = mpsc::channel();
    let started = std::thread::Builder::new()
        .name("ui-held-up".to_string())
        .spawn(move || to_tell.into_iter().for_each(tell));
    if let Err(error) = started {
        tracing::error!(%error, "no thread to tell the page when a command holds up others");
    }
    move |held_up| drop(send.send(held_up))
}

/// The app's lanes. A command that comes before [`start`] starts them, and then
/// nobody is told when one is held up.
pub fn global() -> &'static CommandLanes {
    LANES.get_or_init(|| CommandLanes::start(HELD_UP, |_| {}, || {}))
}

/// The app's lanes, if there are any: a runner without a window has none.
pub fn started() -> Option<&'static CommandLanes> {
    LANES.get()
}

#[cfg(test)]
mod tests {
    use super::*;

    const LONG: Duration = Duration::from_secs(30);

    /// For a command whose answer is not what the test is about.
    fn ignored(_: String) {}

    fn lane(thread_name: &str) -> CommandLane {
        CommandLane::start(thread_name, LONG, |_| {}, || {})
    }

    fn lanes() -> CommandLanes {
        CommandLanes::start(LONG, |_| {}, || {})
    }

    impl CommandLane {
        fn flush(&self) -> bool {
            self.marker().recv_timeout(LONG).is_ok()
        }

        fn without_a_thread(shared: Shared) -> Self {
            Self {
                jobs: None,
                shared: Arc::new(shared),
            }
        }
    }

    impl Default for Shared {
        fn default() -> Self {
            Self {
                unfinished: AtomicUsize::new(0),
                progress: Mutex::default(),
                held_up_after: LONG,
                on_held_up: Box::new(|_| {}),
                on_panic: || {},
            }
        }
    }

    /// A handler that runs until the returned sender is used or dropped, and a
    /// receiver that hears when it has begun.
    fn blocker() -> (
        Sender<()>,
        Receiver<()>,
        impl FnOnce(&str) -> bool + Send + 'static,
    ) {
        let (release, released) = mpsc::channel();
        let (begin, begun) = mpsc::channel();
        let handle = move |_: &str| {
            begin.send(()).unwrap();
            let _ = released.recv();
            true
        };
        (release, begun, handle)
    }

    /// Submit a command that runs until the returned sender is used or dropped.
    /// Returns once it is running.
    fn hold(lane: &CommandLane, command: &str) -> Sender<()> {
        let (release, begun, handle) = blocker();
        lane.submit(command.to_string(), handle, ignored);
        begun.recv_timeout(LONG).unwrap();
        release
    }

    fn answers(lane: &CommandLane, command: &str, handle: fn(&str) -> bool) -> Receiver<String> {
        let (answer, answered) = mpsc::channel();
        lane.submit(command.to_string(), handle, move |message| {
            answer.send(message).unwrap();
        });
        answered
    }

    /// The property the module exists for: while one command blocks, the thread
    /// that submitted it goes on.
    #[test]
    fn a_blocking_command_does_not_hold_the_thread_that_submits() {
        let on_held_up = |by| panic!("told too early: {by:?}");
        let lane = CommandLane::start("t-block", LONG, on_held_up, || {});
        let release = hold(&lane, "slow");
        for _ in 0..3 {
            lane.submit("behind".into(), |_| true, ignored);
        }
        let report = lane.report();
        assert_eq!(report.running.unwrap().command, "slow");
        assert_eq!((report.waiting, report.completed), (3, 0));

        drop(release);
        assert!(lane.flush());
        let runs = &lane.shared.progress().runs;
        assert_eq!((runs["slow"].completed, runs["behind"].completed), (1, 3));
    }

    #[test]
    fn commands_run_one_at_a_time_in_the_order_they_came() {
        let lane = lane("t-order");
        let (ran, has_run) = mpsc::channel();
        let running = Arc::new(AtomicUsize::new(0));
        for n in 0..2_000 {
            let (ran, running) = (ran.clone(), Arc::clone(&running));
            lane.submit(
                "c".into(),
                move |_| {
                    assert_eq!(running.fetch_add(1, Ordering::SeqCst), 0, "two at once");
                    ran.send(n).unwrap();
                    running.fetch_sub(1, Ordering::SeqCst);
                    true
                },
                ignored,
            );
        }
        assert!(lane.flush());
        assert_eq!(
            has_run.try_iter().collect::<Vec<_>>(),
            (0..2_000).collect::<Vec<_>>()
        );
    }

    /// Why there is more than one lane: text typed into a terminal arrives while any
    /// other command takes its time, and the other way round.
    #[test]
    fn typing_does_not_wait_for_other_commands() {
        let lanes = lanes();
        for (slow, quick) in [
            ("terminal_session_list_open", "terminal_write"),
            ("terminal_write", "get_settings"),
        ] {
            let (release, begun, handle) = blocker();
            lanes.submit(slow.into(), handle, ignored);
            begun.recv_timeout(LONG).unwrap();

            let (ran, has_run) = mpsc::channel();
            lanes.submit(quick.into(), move |_| ran.send(()).is_ok(), ignored);
            assert!(has_run.recv_timeout(LONG).is_ok(), "{quick} beside {slow}");
            drop(release);
            assert!(lanes.flush(LONG));
        }
        assert_eq!(lanes.runs()["terminal_write"], 2);
    }

    /// A paste brings the copy made just before it, however long that copy takes
    /// and however long a terminal has been taking no input.
    #[test]
    fn a_paste_brings_the_copy_before_it_while_a_terminal_takes_no_input() {
        let lanes = lanes();
        let (release, begun, handle) = blocker();
        lanes.submit("terminal_write".into(), handle, ignored);
        begun.recv_timeout(LONG).unwrap();

        let clipboard = Arc::new(Mutex::new("old"));
        let (paste, pasted) = mpsc::channel();
        let copied_to = Arc::clone(&clipboard);
        let copy = move |_: &str| {
            std::thread::sleep(Duration::from_millis(100));
            *copied_to.lock().unwrap() = "new";
            true
        };
        lanes.submit("clipboard_write_text".into(), copy, ignored);
        let read = move |_: &str| paste.send(*clipboard.lock().unwrap()).is_ok();
        lanes.submit("clipboard_read_text".into(), read, ignored);
        assert_eq!(pasted.recv_timeout(Duration::from_secs(10)), Ok("new"));
        assert_eq!(lanes.running().unwrap().command, "terminal_write");
        drop(release);
        assert!(lanes.flush(LONG));
    }

    /// A program that does not hand out the clipboard holds up no typing and no
    /// button, `/health` names the command, and the page's notice, which speaks
    /// of typing and buttons, stays away.
    #[test]
    fn a_held_clipboard_is_reported_and_holds_up_nothing_else() {
        let (tell, told) = mpsc::channel();
        let after = Duration::from_millis(1);
        let tell = move |held_up: HeldUp| tell.send(held_up).unwrap();
        let lanes = CommandLanes::start(after, tell, || {});
        let (release, begun, handle) = blocker();
        lanes.submit("clipboard_read_text".into(), handle, ignored);
        begun.recv_timeout(LONG).unwrap();
        lanes.submit("clipboard_write_text".into(), |_| true, ignored);
        for quick in ["terminal_write", "get_settings"] {
            let (ran, has_run) = mpsc::channel();
            lanes.submit(quick.into(), move |_| ran.send(()).is_ok(), ignored);
            assert!(has_run.recv_timeout(LONG).is_ok(), "{quick}");
        }
        std::thread::sleep(after * 20);
        lanes.tell_if_held_up(true);

        let health = serde_json::to_value(lanes.report()).unwrap();
        let clipboard = &health["clipboard"];
        assert_eq!(clipboard["running"]["command"], "clipboard_read_text");
        assert_eq!(clipboard["waiting"], 1);
        assert_eq!(lanes.running().unwrap().command, "clipboard_read_text");
        drop(release);
        assert!(lanes.flush(LONG));
        assert_eq!(lanes.runs()["clipboard_write_text"], 1);
        let about_the_clipboard = told
            .try_iter()
            .filter_map(|held_up| held_up.by)
            .any(|by| by.command.starts_with("clipboard_"));
        assert!(!about_the_clipboard);
    }

    #[test]
    fn the_longest_running_command_of_all_lanes_is_the_one_named() {
        let lanes = lanes();
        assert_eq!(lanes.running(), None);
        for (first, second) in [
            ("terminal_write", "get_settings"),
            ("get_settings", "terminal_write"),
            ("clipboard_read_text", "terminal_write"),
        ] {
            let releases = [first, second].map(|command| {
                let (release, begun, handle) = blocker();
                lanes.submit(command.into(), handle, ignored);
                begun.recv_timeout(LONG).unwrap();
                release
            });
            assert_eq!(lanes.running().unwrap().command, first);
            drop(releases);
            assert!(lanes.flush(LONG));
        }
    }

    #[test]
    fn the_commands_of_a_terminals_stream_keep_their_order() {
        let lanes = lanes();
        let (release, begun, handle) = blocker();
        lanes.submit("terminal_write".into(), handle, ignored);
        begun.recv_timeout(LONG).unwrap();
        let (ran, has_run) = mpsc::channel();
        let stream = [
            "terminal_resize",
            "terminal_write",
            "terminal_ack",
            "terminal_flow_reset",
            "terminal_set_visibility",
            "terminal_get_scrollback",
            "terminal_get_grid",
            "terminal_grid_text",
            "terminal_get_bracketed_paste",
        ];
        for command in stream {
            let ran = ran.clone();
            let handle = move |name: &str| ran.send(name.to_string()).is_ok();
            lanes.submit(command.to_string(), handle, ignored);
        }
        assert_eq!(lanes.report().terminals.waiting, stream.len());
        drop(release);
        assert!(lanes.flush(LONG));
        assert_eq!(has_run.try_iter().collect::<Vec<_>>(), stream);
    }

    /// The router returns `true` before it knows, so the lane has to say what
    /// Tauri would have said.
    #[test]
    fn only_a_command_nobody_handles_is_rejected() {
        let lane = lane("t-unknown");
        let handled = answers(&lane, "get_settings", |_| true);
        let unknown = answers(&lane, "no_such_command", |command| {
            assert_eq!(command, "no_such_command");
            false
        });
        assert!(lane.flush());
        assert_eq!(handled.try_iter().next(), None);
        assert_eq!(
            unknown.try_iter().collect::<Vec<_>>(),
            ["Command no_such_command not found"]
        );
        assert!(!lane.shared.progress().runs.contains_key("no_such_command"));
    }

    #[test]
    fn a_panicking_command_is_rejected_and_the_next_one_still_runs() {
        static CAUGHT_ON: Mutex<Vec<String>> = Mutex::new(Vec::new());
        fn on_panic() {
            let thread = std::thread::current()
                .name()
                .unwrap_or_default()
                .to_string();
            CAUGHT_ON.lock().unwrap().push(thread);
        }
        let lane = CommandLane::start("t-panic", LONG, |_| {}, on_panic);
        let answered = answers(&lane, "bad", |_| panic!("on purpose"));
        assert_eq!(answered.recv_timeout(LONG).unwrap(), "Command bad panicked");
        // Even when the answer panics as well.
        let refuse = |_| panic!("on purpose");
        lane.submit("worse".into(), |_| panic!("on purpose"), refuse);
        assert!(lane.flush(), "the lane still runs");
        assert_eq!(lane.report().panicked, 2);
        // The panic hook leaves the crash file's path with that thread alone.
        assert_eq!(*CAUGHT_ON.lock().unwrap(), ["t-panic"; 3]);
    }

    /// See [`STACK_BYTES`]. A thread gets 2 MiB when nobody asks for more.
    #[test]
    fn the_lane_has_the_stack_the_generated_handler_needs() {
        const NEEDED: usize = 4 * 1024 * 1024;
        #[inline(never)]
        fn descend(top: usize) -> bool {
            let frame = std::hint::black_box([0u8; 4096]);
            let used = top.abs_diff(frame.as_ptr() as usize);
            let reached = used > NEEDED || descend(top);
            std::hint::black_box(&frame);
            reached
        }
        let lane = lane("t-stack");
        let deep = |_: &str| {
            let top = 0u8;
            descend(&raw const top as usize)
        };
        lane.submit("deep".into(), deep, ignored);
        assert!(lane.flush());
    }

    #[test]
    fn a_slow_command_is_named_with_its_longest_run() {
        let lane = CommandLane::without_a_thread(Shared::default());
        for (command, ms) in [
            ("fast", 249),
            ("slow", 320),
            ("slow", 250),
            ("slow", 10),
            ("slower", 400),
        ] {
            let took = Duration::from_millis(ms);
            lane.shared.progress().count(command.to_string(), took);
        }
        let report = lane.report();
        let named = |s: &SlowCommand| (s.command.clone(), s.times, s.longest_ms);
        assert_eq!(
            report.slow.iter().map(named).collect::<Vec<_>>(),
            [("slower".to_string(), 1, 400), ("slow".to_string(), 2, 320)]
        );
        assert_eq!(report.completed, 5);

        let took = Duration::from_millis(500);
        let slowest = move |_: &str| {
            std::thread::sleep(took);
            true
        };
        lane.submit("slowest".to_string(), slowest, ignored);
        let slowest = &lane.report().slow[0];
        assert_eq!((slowest.command.as_str(), slowest.times), ("slowest", 1));
        assert!(slowest.longest_ms >= 500, "{slowest:?}");
    }

    /// Once when a command has waited long enough behind another, once when that
    /// one has ended, and not at all for a quick one.
    #[test]
    fn a_held_up_lane_is_told_once_and_told_when_it_is_over() {
        let (tell, told) = mpsc::channel();
        // Longer than a quick command takes on a machine that is busy.
        let after = Duration::from_millis(500);
        let tell = move |held_up| tell.send(held_up).unwrap();
        let lanes = CommandLanes::start(after, tell, || {});
        let quick = |command: &str| lanes.submit(command.into(), |_| true, ignored);

        quick("terminal_ack");
        assert!(lanes.flush(LONG));
        let (release, begun, handle) = blocker();
        lanes.submit("terminal_write".into(), handle, ignored);
        begun.recv_timeout(LONG).unwrap();
        std::thread::sleep(after * 2);
        lanes.tell_if_held_up(true);
        assert!(told.try_recv().is_err(), "nothing waits for it yet");
        quick("terminal_ack");
        quick("terminal_ack");
        quick("get_settings");
        let HeldUp { typing, by } = told.try_recv().unwrap();
        let by = by.unwrap();
        assert_eq!((typing, by.command.as_str()), (true, "terminal_write"));
        assert!(by.running_ms >= 500, "{by:?}");
        lanes.tell_if_held_up(false);
        assert!(told.try_recv().is_err(), "once is enough");
        lanes.tell_if_held_up(true);
        let again = told.try_recv().unwrap();
        assert!(again.typing && again.by.unwrap().command == "terminal_write");
        assert!(told.try_recv().is_err(), "the other lane is free");

        drop(release);
        let over = HeldUp {
            typing: true,
            by: None,
        };
        assert_eq!(told.recv_timeout(LONG).unwrap(), over);
        assert!(lanes.flush(LONG));
        lanes.tell_if_held_up(true);
        assert!(told.try_recv().is_err());
    }

    /// The last command came before the running one had taken long.
    #[test]
    fn a_held_up_lane_is_noticed_without_another_command() {
        let (tell, told) = mpsc::channel();
        let after = Duration::from_millis(200);
        let tell = move |held_up| tell.send(held_up).unwrap();
        let lanes = CommandLanes::start(after, tell, || {});
        let (release, begun, handle) = blocker();
        lanes.submit("slow".into(), handle, ignored);
        begun.recv_timeout(LONG).unwrap();
        lanes.submit("behind".into(), |_| true, ignored);
        std::thread::sleep(after);
        lanes.tell_if_held_up(false);
        let by = told.try_recv().unwrap().by.unwrap();
        assert_eq!(by.command, "slow");
        assert!(told.try_recv().is_err());
        drop(release);
        assert!(lanes.flush(LONG));
    }

    /// Whoever finds that a command holds up others goes on, even when the page
    /// cannot be told now, and the page hears everything in the right order.
    #[test]
    fn telling_the_page_holds_nobody() {
        let (release, released) = mpsc::channel::<()>();
        let (tell, told) = mpsc::channel();
        let tell = on_its_own_thread(move |held_up: HeldUp| {
            let _ = released.recv_timeout(LONG);
            tell.send(held_up.typing).unwrap();
        });
        for typing in [true, false, true] {
            tell(HeldUp { typing, by: None });
        }
        assert!(told.try_recv().is_err(), "the page cannot be told yet");
        drop(release);
        let heard = [(); 3].map(|()| told.recv_timeout(LONG).unwrap());
        assert_eq!(heard, [true, false, true]);
    }

    /// The command can end, and say so, while the page is still being told that
    /// others wait for it. A notice nobody takes back would stay for good.
    #[test]
    fn the_last_word_about_a_command_is_that_it_has_ended() {
        let (release, begun, handle) = blocker();
        let release = Mutex::new(Some(release));
        let (tell, told) = mpsc::channel();
        let (end, ended) = mpsc::channel();
        let ended = Mutex::new(ended);
        let after = Duration::from_millis(500);
        let on_held_up = move |by: Option<RunningCommand>| {
            if by.is_some() {
                drop(release.lock().unwrap().take());
                ended.lock().unwrap().recv_timeout(LONG).unwrap();
            }
            tell.send(by.is_some()).unwrap();
            end.send(()).unwrap();
        };
        let lane = CommandLane::start("t-last-word", after, on_held_up, || {});
        lane.submit("slow".into(), handle, ignored);
        begun.recv_timeout(LONG).unwrap();
        std::thread::sleep(after * 2);
        lane.submit("behind".into(), |_| true, ignored);
        assert!(lane.flush());
        assert_eq!(told.try_iter().collect::<Vec<_>>(), [false, true, false]);
    }

    /// `HeldUp` in `WindowTroubleNotices.tsx`, whose test looks for this line.
    #[test]
    fn the_page_is_told_in_the_words_it_knows() {
        let held_up = HeldUp {
            typing: true,
            by: Some(RunningCommand {
                command: "git_status".to_string(),
                running_ms: 3000,
            }),
        };
        assert_eq!(
            serde_json::to_string(&held_up).unwrap(),
            r#"{"typing":true,"by":{"command":"git_status","runningMs":3000}}"#
        );
        let over = HeldUp {
            typing: false,
            by: None,
        };
        assert_eq!(
            serde_json::to_string(&over).unwrap(),
            r#"{"typing":false,"by":null}"#
        );
    }

    #[test]
    fn a_flush_gives_up_at_its_limit() {
        let lanes = lanes();
        assert!(lanes.flush(Duration::ZERO), "nothing to wait for");
        for command in ["terminal_write", "clipboard_read_text", "get_settings"] {
            let (release, begun, handle) = blocker();
            lanes.submit(command.into(), handle, ignored);
            begun.recv_timeout(LONG).unwrap();
            let asked = Instant::now();
            assert!(!lanes.flush(Duration::from_millis(50)), "{command}");
            assert!(asked.elapsed() < Duration::from_secs(4), "{command}");
            drop(release);
            assert!(lanes.flush(LONG));
        }
        assert_eq!(lanes.runs().len(), 3, "a flush is not a command");
    }

    /// The page goes on sending while the runner shuts down.
    #[test]
    fn a_flush_does_not_wait_for_commands_that_come_after_it() {
        let lane = lane("t-flush");
        let release = hold(&lane, "before");
        let reached = lane.marker();
        let (release_later, begun, handle) = blocker();
        lane.submit("after".into(), handle, ignored);
        drop(release);
        assert!(reached.recv_timeout(LONG).is_ok());
        begun.recv_timeout(LONG).unwrap();
        drop(release_later);
    }

    #[test]
    fn without_a_thread_commands_run_where_they_are_submitted() {
        let lane = CommandLane::without_a_thread(Shared::default());
        let (ran, has_run) = mpsc::channel();
        let handle = move |_: &str| ran.send(std::thread::current().id()).is_ok();
        lane.submit("c".into(), handle, ignored);
        assert_eq!(has_run.try_recv(), Ok(std::thread::current().id()));
        assert!(lane.flush());
        assert_eq!(lane.report().waiting, 0);
    }
}
