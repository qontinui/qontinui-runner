//! Whether the thread of the window answers, on Linux.
//!
//! Plan `2027-01-02-the-runner-keeps-its-window-and-its-clean-up-on-a-busy-machine`,
//! Phase 3.
//!
//! A question is an empty job in the queue of the window thread. There is never
//! more than one open question: whoever asks while one is open waits for that
//! one, for what is left of its [`ANSWER_LIMIT`], and so a thread that is
//! silent for an hour finds one job in its queue, not seven hundred.
//!
//! The job waits behind everything that is in the queue already, unlike the
//! `WM_NULL` of the Windows probe, which a window procedure takes ahead of it.
//! So a thread that works through a long backlog reads as silent too, although
//! it is not stuck. For the person at the window it is the same.
//!
//! Asking waits, so it is for threads that may wait
//! (`health_monitor::ui_thread_pumping`). [`now`] and [`describe`] only read
//! what is stored, for a caller that must decide at once.
//!
//! Elsewhere nobody asks, and the stored answer stays [`WindowThread::Unknown`]:
//! Windows has its own probe (`SendMessageTimeoutW`), macOS has none.

use std::sync::{Condvar, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

/// How long the window thread has for an answer. The same bound as the Windows
/// probe and the window getters.
pub const ANSWER_LIMIT: Duration =
    Duration::from_millis(crate::health_monitor::UI_THREAD_PROBE_TIMEOUT_MS as u64);

/// What is known about the window thread.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WindowThread {
    /// It answered the last question, and none is open.
    Answers,
    /// The open question is older than [`ANSWER_LIMIT`].
    Silent {
        /// The number of that question: one per silence.
        question: u64,
        lasting: Duration,
    },
    /// It has not answered yet (the event loop may not run), the last question
    /// was lost, or the open one still has time. Never to be read as silence.
    Unknown,
}

/// The verdict, from stored facts alone: whether the thread has ever answered,
/// the number and age of the open question, and how long it may stay open.
fn judge(answered: bool, open: Option<(u64, Duration)>, limit: Duration) -> WindowThread {
    match open {
        _ if !answered => WindowThread::Unknown,
        None => WindowThread::Answers,
        Some((question, lasting)) if lasting >= limit => WindowThread::Silent { question, lasting },
        Some(_) => WindowThread::Unknown,
    }
}

#[derive(Debug, Clone, Copy)]
struct Question {
    number: u64,
    /// `Instant`: a clock step or a resume from sleep must not age a question.
    asked_at: Instant,
}

#[derive(Debug)]
struct State {
    /// How many questions there were. The last one's number.
    asked: u64,
    open: Option<Question>,
    /// The last answer. `None` before the first, and after a question was lost.
    answered_at: Option<Instant>,
    /// The question whose silence somebody was told of, and its length once it
    /// was closed.
    told: Option<(u64, Option<Duration>)>,
}

impl State {
    fn is_open(&self, number: u64) -> Option<Question> {
        self.open.filter(|q| q.number == number)
    }
}

/// The one question and its answer.
struct Line {
    /// [`ANSWER_LIMIT`], except in tests.
    limit: Duration,
    state: Mutex<State>,
    closed: Condvar,
}

static LINE: Line = Line::new(ANSWER_LIMIT);

/// The job in the queue of the window thread. Running it answers the question.
/// Dropped without having run, it takes the question back, because nobody will
/// ever answer it. That is a job the event loop refused because it has ended.
/// One that was in the queue by then is neither run nor dropped: `tao` ends the
/// process there, and the question with it.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
struct Job {
    line: &'static Line,
    number: u64,
    ran: bool,
}

#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
impl Job {
    fn run(mut self) {
        self.ran = true;
    }
}

impl Drop for Job {
    fn drop(&mut self) {
        let mut state = self.line.lock();
        if let Some(question) = state.is_open(self.number) {
            state.open = None;
            state.answered_at = self.ran.then(Instant::now);
            if let Some((told, over)) = &mut state.told {
                if *told == question.number {
                    *over = Some(question.asked_at.elapsed());
                }
            }
            self.line.closed.notify_all();
        }
    }
}

impl Line {
    const fn new(limit: Duration) -> Self {
        Self {
            limit,
            state: Mutex::new(State {
                asked: 0,
                open: None,
                answered_at: None,
                told: None,
            }),
            closed: Condvar::new(),
        }
    }

    /// Held for a few instructions only, never while a job is queued or run.
    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn judge(&self, state: &State) -> WindowThread {
        let open = state.open.map(|q| (q.number, q.asked_at.elapsed()));
        judge(state.answered_at.is_some(), open, self.limit)
    }

    fn tell_once(&self, question: u64) -> bool {
        let mut state = self.lock();
        let first = state.told.is_none_or(|(told, _)| told != question);
        if !first || state.is_open(question).is_none() {
            return false;
        }
        state.told = Some((question, None));
        true
    }

    fn told_silence_over(&self) -> Option<Duration> {
        let mut state = self.lock();
        let over = state.told?.1?;
        state.told = None;
        Some(over)
    }

    /// Ask, or join the open question, and wait for what is left of its time.
    ///
    /// `queue` puts the job into the queue of the window thread; on that thread
    /// itself it runs it at once. `on_window_thread`: the asker is that thread.
    /// It must not wait for itself, so it reads what is known.
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    fn ask(&'static self, on_window_thread: bool, queue: impl FnOnce(Job)) -> WindowThread {
        let mut state = self.lock();
        let open = state.open;
        let question = match open {
            Some(open) => open,
            None => {
                state.asked += 1;
                let question = Question {
                    number: state.asked,
                    asked_at: Instant::now(),
                };
                state.open = Some(question);
                drop(state);
                queue(Job {
                    line: self,
                    number: question.number,
                    ran: false,
                });
                state = self.lock();
                question
            }
        };
        while !on_window_thread && state.is_open(question.number).is_some() {
            let Some(left) = self.limit.checked_sub(question.asked_at.elapsed()) else {
                break;
            };
            if left.is_zero() {
                break;
            }
            state = self
                .closed
                .wait_timeout(state, left)
                .unwrap_or_else(PoisonError::into_inner)
                .0;
        }
        if state.is_open(question.number).is_some() {
            return self.judge(&state);
        }
        // It is closed. Another asker may have opened the next one by now, and
        // that one says nothing about this answer.
        judge(state.answered_at.is_some(), None, self.limit)
    }
}

/// Ask the window thread. Waits up to [`ANSWER_LIMIT`], except on the window
/// thread itself.
#[cfg(target_os = "linux")]
pub fn ask(app: &tauri::AppHandle) -> WindowThread {
    // SAFETY: both only read ids of the caller. GTK runs the event loop on the
    // main thread (`tao` refuses any other), and its id is the process id.
    let on_window_thread = unsafe { libc::gettid() == libc::getpid() };
    LINE.ask(on_window_thread, |job| {
        // Refused (the event loop has ended): the job is dropped, and that
        // takes the question back.
        let _ = app.run_on_main_thread(move || job.run());
    })
}

/// Whether the thread has answered yet. False again after a lost question, when
/// the event loop has ended. Does not change while a question is open.
pub fn has_answered() -> bool {
    LINE.lock().answered_at.is_some()
}

/// What is known right now. Takes no time and asks nobody.
pub fn now() -> WindowThread {
    LINE.judge(&LINE.lock())
}

/// Whether the caller is the first to tell somebody of the silence of this
/// question. False too when it is over by now.
pub fn tell_once(question: u64) -> bool {
    LINE.tell_once(question)
}

/// The length of the silence that [`tell_once`] was about, once, when it is over.
pub fn told_silence_over() -> Option<Duration> {
    LINE.told_silence_over()
}

/// [`now`], in words for a log line.
pub fn describe() -> String {
    let (verdict, open, answered) = {
        let state = LINE.lock();
        (
            LINE.judge(&state),
            state.open.map(|q| q.asked_at.elapsed()),
            state.answered_at.map(|at| at.elapsed()),
        )
    };
    describe_from(verdict, open, answered)
}

fn describe_from(
    verdict: WindowThread,
    open: Option<Duration>,
    answered: Option<Duration>,
) -> String {
    let verdict = match verdict {
        WindowThread::Answers => "answers",
        WindowThread::Silent { .. } => "silent",
        WindowThread::Unknown => "unknown",
    };
    let ago = |age: Option<Duration>| {
        age.map_or_else(|| "none".to_string(), |a| format!("{} ms", a.as_millis()))
    };
    format!(
        "{verdict} (open question: {}, since the last answer: {})",
        ago(open),
        ago(answered)
    )
}

/// TEMPORARY: one build that carries every planted fault; `MUT_FAULT` names the
/// one that is on.
#[cfg(not(test))]
pub fn fault(_label: &str) -> bool {
    false
}
#[cfg(test)]
pub fn fault(label: &str) -> bool {
    static ON: std::sync::OnceLock<Option<String>> = std::sync::OnceLock::new();
    ON.get_or_init(|| std::env::var("MUT_FAULT").ok())
        .as_deref()
        == Some(label)
}

/// For the tests that read source text: `src`, the text of `file`, with the
/// fault that is on, where that one is a change of this file's text.
#[cfg(test)]
pub fn faulted(file: &str, src: &str) -> String {
    let table: Vec<serde_json::Value> =
        serde_json::from_str(include_str!("mutants.json")).expect("mutants.json");
    let mut text = src.to_string();
    for entry in &table {
        if entry["file"] != file || !fault(entry["fault"].as_str().expect("fault")) {
            continue;
        }
        for edit in entry["edits"].as_array().expect("edits") {
            let (old, new) = (
                edit[0].as_str().expect("old"),
                edit[1].as_str().expect("new"),
            );
            if !text.contains(old) {
                // Not by a panic: that would read as a test turned red.
                std::process::exit(99);
            }
            text = text.replacen(old, new, 1);
        }
    }
    text
}

#[cfg(all(test, target_os = "linux"))]
mod mutants {
    use std::io::Write;
    use std::process::{Command, Stdio};
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Mutex;
    use std::time::{Duration, Instant};

    /// Every fault, and the test that must turn red.
    const RED: &[(&str, &str)] = &[
        ("rec-a", "webview_recovery::tests::the_debt_is_recorded_before_the_destroy_and_settled_after_the_rebuild"),
        ("rec-b", "webview_recovery::tests::a_recreate_retires_the_renderer_before_destroying_its_window"),
        ("rec-c", "webview_recovery::tests::an_owed_window_keeps_its_first_placement_until_it_is_settled"),
        ("rec-d1", "webview_recovery::tests::the_debt_is_recorded_before_the_destroy_and_settled_after_the_rebuild"),
        ("rec-d2", "webview_recovery::tests::the_debt_is_recorded_before_the_destroy_and_settled_after_the_rebuild"),
        ("rec-e", "off_runtime::tests::work_on_its_own_thread_runs_while_the_blocking_pool_is_full"),
        ("rec-f", "renderer_process::tests::the_process_table_is_read_off_the_blocking_pool"),
        ("p5-01", "terminal::transcript_watcher::tests::two_first_batches_of_one_session_read_its_history_once"),
        ("p5-02", "terminal::transcript_watcher::tests::a_batch_whose_session_was_read_meanwhile_needs_no_permit"),
        ("p5-03", "terminal::transcript_watcher::tests::the_first_heartbeat_is_sent_before_the_history_is_read"),
        ("p5-04", "terminal::transcript_watcher::tests::later_batches_go_out_while_more_sessions_wait_than_there_are_permits"),
        ("p5-05", "terminal::transcript_watcher::tests::a_restarted_runner_reaches_the_totals_of_one_that_read_all_along"),
        ("p5-06", "looping_agent_supervisor::turn_ending_search_tests::a_search_that_outlasts_the_tick_is_not_started_twice"),
        ("p5-07", "looping_agent_supervisor::turn_ending_search_tests::an_idle_agent_is_searched_at_once_and_then_once_a_minute"),
        ("p5-08", "terminal::transcript_watcher::tests::later_batches_go_out_while_more_sessions_wait_than_there_are_permits"),
        ("p5-09", "looping_agent_supervisor::turn_ending_search_tests::a_first_look_that_finds_nothing_is_repeated_once"),
        ("p5-10", "looping_agent_supervisor::turn_ending_search_tests::a_first_look_that_finds_nothing_is_repeated_once"),
        ("p5-11", "session::session_transcript_tailer::tests::transcript_writes_take_a_few_pool_threads_however_many_sessions_write"),
        ("p5-12", "session::session_transcript_tailer::tests::a_bind_never_sends_a_withheld_batch_that_still_waits"),
        ("p5-13", "session::session_transcript_tailer::tests::no_bind_goes_to_the_pool_around_the_writers"),
        ("p5-14", "mcp::sessions::tests::transcript_bind::sync_turned_off_while_the_bind_waits_writes_nothing"),
        ("p5-15", "session::transcript_autobind::tests::sync_turned_off_while_an_autobind_waits_binds_nothing"),
        ("p5-16", "session::session_transcript_tailer::tests::a_replay_stops_when_sync_is_turned_off"),
        ("p5-17", "session::session_transcript_tailer::tests::a_panic_between_waiting_batches_loses_no_withheld_one"),
        ("p5-18", "session::session_transcript_tailer::tests::two_tails_of_one_key_lose_no_waiting_batch"),
        ("p5-19", "session::session_transcript_tailer::tests::a_replay_stops_at_a_batch_that_is_withheld_while_it_runs"),
        ("p5-20", "session::session_transcript_tailer::tests::a_restart_remembers_a_withheld_batch_that_waited"),
        ("p5-21", "session::session_transcript_tailer::tests::a_restart_remembers_a_withheld_batch_that_waited"),
        ("p5-22", "session::session_transcript_tailer::tests::a_restart_holds_back_what_it_has_no_record_of"),
        ("p5-23", "session::withheld_ranges::tests::a_record_that_cannot_be_written_is_removed"),
        ("p5-24", "session::withheld_ranges::tests::a_start_finds_what_was_saved_and_does_not_guess"),
        ("p5-25", "session::session_transcript_tailer::tests::a_joined_batch_keeps_to_the_replay_batch_size"),
        ("p5-26", "session::session_transcript_tailer::tests::a_batch_is_written_inline_only_when_no_other_write_runs"),
        ("p5-27", "terminal::transcript_watcher::tests::a_batch_is_counted_without_the_lock_all_sessions_share"),
        ("p5-28", "terminal::transcript_watcher::tests::a_batch_that_panics_does_not_end_its_sessions_count"),
        ("p5-29", "session::session_transcript_tailer::tests::a_block_is_written_when_the_call_returns_or_its_caller_left"),
        ("p5-30", "session::session_transcript_tailer::tests::a_block_is_written_when_the_call_returns_or_its_caller_left"),
        ("p5-31", "session::session_transcript_tailer::tests::a_batch_that_waits_while_its_session_closes_is_still_sent"),
        ("p5-32", "session::session_transcript_tailer::tests::a_batch_that_waits_while_its_session_closes_is_still_sent"),
        ("p5-33", "session::session_transcript_tailer::tests::a_block_waits_only_with_sync_on_and_is_sent_only_with_sync_on"),
        ("p5-34", "session::session_transcript_tailer::tests::a_block_waits_only_with_sync_on_and_is_sent_only_with_sync_on"),
        ("p5-35", "session::session_transcript_tailer::tests::a_first_start_without_a_record_sends_what_is_unsent"),
        ("p5-36", "session::session_transcript_tailer::tests::a_withheld_batch_that_joins_a_queue_is_recorded"),
        ("p5-37", "session::session_transcript_tailer::tests::a_first_record_that_fails_is_not_read_as_nothing_withheld"),
        ("p5-38", "session::session_transcript_tailer::tests::withheld_batches_join_but_never_the_one_that_is_applied"),
        ("p5-39", "egress::tests::session_aware_paths_ask_in_the_sessions_tenant"),
        ("p9-01", "headless_scope::tests::started::a_headless_claude_starts_through_the_scope_command"),
        ("p9-02", "headless_scope::tests::started::a_blocking_headless_start_goes_through_the_scope_command"),
        ("p9-03", "headless_scope::tests::a_start_is_judged_by_its_scope_and_its_name"),
        ("p9-04", "headless_scope::tests::started::a_scope_that_cannot_be_made_starts_the_program_directly_once"),
        ("p9-05", "headless_scope::tests::started::a_missing_program_reports_the_direct_spawns_error"),
        ("p9-06", "headless_scope::tests::the_scope_is_bound_to_the_runner_and_does_not_describe_itself_by_the_prompt"),
        ("p9-07", "headless_scope::tests::the_missing_scope_is_said_once"),
        ("p9-08", "headless_scope::tests::a_runner_outside_a_user_managers_unit_has_no_route"),
        ("p9-09", "fleet::slice_telemetry::cpu::tests::holders_are_looked_for_under_the_runners_user_manager"),
        ("p9-10", "headless_scope::tests::every_headless_session_start_goes_through_the_scope"),
        ("p9-11", "headless_scope::tests::started::a_program_caught_by_the_deadline_is_not_run_twice"),
        ("p9-12", "headless_scope::tests::started::a_cancelled_start_leaves_no_child"),
        ("p9-13", "headless_scope::tests::the_scope_is_bound_to_the_runner_and_does_not_describe_itself_by_the_prompt"),
        ("p9-14", "headless_scope::tests::the_scope_is_bound_to_the_runner_and_does_not_describe_itself_by_the_prompt"),
        ("p9-15", "headless_scope::tests::a_start_is_judged_by_its_scope_and_its_name"),
        ("p9-16", "mcp::task_runs::tests::an_ad_hoc_session_is_started_completely_before_the_handler_is_resumed"),
        ("p9-17", "ai_provider::process::tests::a_one_shot_does_not_hold_its_thread_for_ever"),
        ("p9-18", "ai_provider::process::tests::a_one_shot_does_not_hold_its_thread_for_ever"),
        ("p9-19", "ai_provider::process::tests::a_one_shot_does_not_hold_its_thread_for_ever"),
        ("p9-20", "headless_scope::tests::started::a_failed_launcher_whose_stderr_stays_open_holds_nobody_up"),
        ("p9-21", "headless_scope::tests::started::a_failed_launcher_whose_stderr_stays_open_holds_nobody_up"),
        ("p9-22", "ai_provider::process::tests::only_a_cut_stdout_makes_an_answer_incomplete"),
        ("p9-23", "ai_provider::process::tests::only_a_missing_cli_is_asked_about"),
        ("notice-1", "webview_recovery::tests::the_exhaustion_notice_gives_advice_that_works_in_each_case"),
        ("notice-2", "webview_recovery::tests::the_exhaustion_notice_gives_advice_that_works_in_each_case"),
        ("notice-3", "webview_recovery::tests::the_exhaustion_notice_gives_advice_that_works_in_each_case"),
        ("notice-4", "webview_recovery::tests::the_exhaustion_notice_gives_advice_that_works_in_each_case"),
        ("notice-5", "webview_recovery::tests::the_exhaustion_notice_gives_advice_that_works_in_each_case"),
        ("notice-6", "webview_recovery::tests::a_relaunch_starts_a_fresh_recovery_for_an_owed_window"),
        ("notice-7", "webview_recovery::tests::the_exhaustion_notice_gives_advice_that_works_in_each_case"),
        ("notice-8", "webview_recovery::tests::the_exhaustion_notice_gives_advice_that_works_in_each_case"),
        ("notice-9", "webview_recovery::tests::the_exhaustion_notice_gives_advice_that_works_in_each_case"),
        ("notice-10", "webview_recovery::tests::a_relaunch_starts_a_fresh_recovery_for_an_owed_window"),
        ("scan-1", "session::reconcile::tests::a_pass_starts_no_second_prescan_beside_one_that_was_given_up"),
        ("scan-2", "session::reconcile::tests::a_pass_starts_no_second_prescan_beside_one_that_was_given_up"),
        ("scan-3", "session::reconcile::tests::a_plain_shell_causes_no_transcript_scan"),
    ];

    /// Children at a time, and how long one may take.
    const AT_ONCE: usize = 3;
    const LIMIT: Duration = Duration::from_secs(180);

    /// Past the capture of libtest, so that a green run shows it too.
    fn say(line: &str) {
        let _ = std::io::stderr().write_all(format!("{line}\n").as_bytes());
    }

    /// Runs `test` alone in a child process: `GREEN`, `RED`, or why it is neither,
    /// and for a red one where and with what it failed.
    fn run(fault: &str, test: &str) -> (&'static str, String) {
        // Into a file: a grandchild that lives on would keep a pipe open.
        let out = tempfile::NamedTempFile::new().unwrap();
        let mut child = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", test])
            .env("MUT_FAULT", fault)
            .stdin(Stdio::null())
            .stdout(out.reopen().unwrap())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let began = Instant::now();
        let status = loop {
            if let Some(status) = child.try_wait().unwrap() {
                break status;
            }
            if began.elapsed() > LIMIT {
                let _ = child.kill();
                let _ = child.wait();
                return ("HUNG", String::new());
            }
            std::thread::sleep(Duration::from_millis(50));
        };
        let text = String::from_utf8_lossy(&std::fs::read(out.path()).unwrap()).into_owned();
        if status.code() == Some(99) {
            return ("TEXT GONE", String::new());
        }
        if text.contains("test result: ok. 1 passed;") {
            return ("GREEN", String::new());
        }
        if text.contains("test result: FAILED. 0 passed; 1 failed;") {
            let why = text
                .split_once("panicked at ")
                .map_or("", |(_, rest)| rest)
                .lines()
                .take(2)
                .collect::<Vec<_>>()
                .join(" ");
            return ("RED", why.chars().take(200).collect());
        }
        if text.contains("test result: ok. 0 passed;") {
            return ("NOT RUN", String::new());
        }
        ("CRASHED", format!("{status}"))
    }

    /// Each job in a child, [`AT_ONCE`] of them at a time, in any order.
    fn each<T: Sync>(jobs: &[T], job: impl Fn(&T) + Sync) {
        let next = AtomicUsize::new(0);
        std::thread::scope(|s| {
            for _ in 0..AT_ONCE {
                s.spawn(|| {
                    while let Some(j) = jobs.get(next.fetch_add(1, Ordering::SeqCst)) {
                        job(j);
                    }
                });
            }
        });
    }

    /// Runs every named test without a fault, and then each fault's own test with
    /// it. One line for each run, and the count last.
    #[test]
    fn every_fault_turns_its_test_red() {
        let mut tests: Vec<&str> = RED.iter().map(|(_, test)| *test).collect();
        tests.sort_unstable();
        tests.dedup();
        let (unsound, missed) = (Mutex::new(Vec::new()), Mutex::new(Vec::new()));
        each(&tests, |test| {
            let began = Instant::now();
            let (got, why) = run("none", test);
            say(&format!(
                "MUTANT none: {got} {test} ({} s) {why}",
                began.elapsed().as_secs()
            ));
            if got != "GREEN" {
                unsound.lock().unwrap().push(*test);
            }
        });
        each(RED, |(fault, test)| {
            let began = Instant::now();
            let (got, why) = run(fault, test);
            let verdict = match got {
                "RED" => "CAUGHT",
                "GREEN" => "MISSED",
                other => other,
            };
            say(&format!(
                "MUTANT {fault}: {verdict} {test} ({} s) {why}",
                began.elapsed().as_secs()
            ));
            if got != "RED" {
                missed.lock().unwrap().push(*fault);
            }
        });
        let (unsound, missed) = (unsound.into_inner().unwrap(), missed.into_inner().unwrap());
        say(&format!(
            "MUTANTS caught {} of {}, {} of {} tests not green without a fault",
            RED.len() - missed.len(),
            RED.len(),
            unsound.len(),
            tests.len()
        ));
        assert!(unsound.is_empty(), "not green without a fault: {unsound:?}");
        assert!(missed.is_empty(), "not caught: {missed:?}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc;

    const MS: Duration = Duration::from_millis(1);

    /// Long enough that a busy machine does not use it up between two steps of a
    /// test.
    const LONG: Duration = Duration::from_secs(20);

    fn line() -> &'static Line {
        Box::leak(Box::new(Line::new(LONG)))
    }

    /// A line whose thread answered once and then got a question `age` ago.
    fn asked(age: Duration) -> (&'static Line, Job) {
        let line = line();
        assert_eq!(line.ask(false, Job::run), WindowThread::Answers);
        let mut state = line.lock();
        state.asked += 1;
        let number = state.asked;
        state.open = Some(Question {
            number,
            asked_at: Instant::now().checked_sub(age).expect("uptime"),
        });
        let job = Job {
            line,
            number,
            ran: false,
        };
        (line, job)
    }

    #[test]
    fn only_an_old_open_question_after_a_first_answer_is_silence() {
        let old = Some((7, ANSWER_LIMIT));
        let young = Some((7, ANSWER_LIMIT - MS));
        let judge = |answered, open| judge(answered, open, ANSWER_LIMIT);
        assert_eq!(
            judge(true, old),
            WindowThread::Silent {
                question: 7,
                lasting: ANSWER_LIMIT
            }
        );
        assert_eq!(judge(true, None), WindowThread::Answers);
        assert_eq!(judge(true, young), WindowThread::Unknown);
        assert_eq!(judge(true, Some((7, 5 * MS))), WindowThread::Unknown);
        // The monitor asks before the event loop runs.
        for open in [None, young, old, Some((7, 3600 * 1000 * MS))] {
            assert_eq!(judge(false, open), WindowThread::Unknown, "{open:?}");
        }
    }

    #[test]
    fn nobody_asks_a_second_question_while_one_is_open() {
        let (line, job) = asked(LONG * 2);
        for _ in 0..3 {
            let said = line.ask(false, |_| panic!("a second question"));
            assert!(
                matches!(said, WindowThread::Silent { question: 2, .. }),
                "{said:?}"
            );
        }
        job.run();
        // The silence is over, and the next question is a new one.
        assert_eq!(line.ask(false, Job::run), WindowThread::Answers);
        assert_eq!(line.lock().asked, 3);
    }

    /// The second asker comes 5 ms after the first and gets the same answer. One
    /// that is late asks anew, which is no fault.
    #[test]
    fn a_second_asker_waits_for_the_open_question() {
        let (line, job) = asked(5 * MS);
        let (said, heard) = mpsc::channel();
        let (begins, begun) = mpsc::channel();
        for _ in 0..2 {
            let (said, begins) = (said.clone(), begins.clone());
            std::thread::spawn(move || {
                let _ = begins.send(());
                let _ = said.send(line.ask(false, Job::run));
            });
        }
        for _ in 0..2 {
            begun.recv().expect("both threads begin");
        }
        drop(said);
        let early = heard.recv_timeout(500 * MS);
        assert!(early.is_err(), "answered before the thread: {early:?}");
        job.run();
        for _ in 0..2 {
            assert_eq!(heard.recv(), Ok(WindowThread::Answers));
        }
    }

    /// It waits only for what is left of the question's time.
    #[test]
    fn a_second_asker_gets_the_rest_of_the_time() {
        let (line, _job) = asked(LONG - 50 * MS);
        let before = Instant::now();
        let said = line.ask(false, |_| panic!("a second question"));
        assert!(matches!(said, WindowThread::Silent { .. }), "{said:?}");
        assert!(before.elapsed() < LONG, "{:?}", before.elapsed());
    }

    /// The event loop refused the job. A question that nobody can answer would
    /// read as silence for ever.
    #[test]
    fn a_lost_job_takes_its_question_back() {
        let (line, job) = asked(LONG * 2);
        drop(job);
        assert!(line.lock().answered_at.is_none());
        assert_eq!(line.ask(false, drop), WindowThread::Unknown);
        assert!(line.lock().open.is_none());
        assert_eq!(line.ask(false, Job::run), WindowThread::Answers);
    }

    /// Told once per silence, however often somebody looks, and once more when it
    /// is over.
    #[test]
    fn a_silence_is_told_once_and_so_is_its_end() {
        let (line, job) = asked(LONG * 2);
        assert!(line.tell_once(2));
        for _ in 0..3 {
            assert!(!line.tell_once(2), "told again");
            assert_eq!(line.told_silence_over(), None, "it lasts");
        }
        job.run();
        // The next question does not hide the end of the last one.
        assert_eq!(line.ask(false, Job::run), WindowThread::Answers);
        let over = line.told_silence_over().expect("it is over");
        assert!(over >= LONG * 2, "{over:?}");
        assert_eq!(line.told_silence_over(), None, "told again");
        assert!(!line.tell_once(2), "told of a silence that is over");
    }

    #[test]
    fn the_window_thread_does_not_wait_for_itself() {
        // Its own question runs at once.
        assert_eq!(line().ask(true, Job::run), WindowThread::Answers);
        // Somebody else's waits behind what the thread does now.
        let (line, _job) = asked(Duration::ZERO);
        let before = Instant::now();
        let said = line.ask(true, |_| panic!("a second question"));
        assert_eq!(said, WindowThread::Unknown);
        assert!(before.elapsed() < LONG, "{:?}", before.elapsed());
    }

    #[test]
    fn the_log_line_says_what_was_known_and_since_when() {
        let silent = WindowThread::Silent {
            question: 2,
            lasting: 4_000 * MS,
        };
        assert_eq!(
            describe_from(silent, Some(4_000 * MS), Some(9_000 * MS)),
            "silent (open question: 4000 ms, since the last answer: 9000 ms)"
        );
        assert_eq!(
            describe_from(WindowThread::Unknown, None, None),
            "unknown (open question: none, since the last answer: none)"
        );
    }
}
