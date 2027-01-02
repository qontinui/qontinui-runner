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
