// People type into terminals whose program does not read. Only that terminal
// waits. A child of `session::tests`, so it uses that module's fixtures.

#![cfg(test)]

use super::*;
use crate::terminal::input_funnel::{DraftUnknownReason, PaneDraftState};
use crate::terminal::typed_input::TERMINAL_INPUT_FULL;
use crate::terminal::TerminalManager;
use std::sync::mpsc;
use std::sync::Condvar;

const SOON: Duration = Duration::from_secs(20);

/// The input of a program that reads only once it is told to.
#[derive(Clone, Default)]
struct Input {
    got: Arc<Mutex<Vec<u8>>>,
    reads: Arc<(Mutex<bool>, Condvar)>,
}

impl Input {
    fn read(&self) {
        *self.reads.0.lock().unwrap() = true;
        self.reads.1.notify_all();
    }

    fn text(&self) -> String {
        String::from_utf8(self.got.lock().unwrap().clone()).unwrap()
    }
}

impl Write for Input {
    fn write(&mut self, data: &[u8]) -> std::io::Result<usize> {
        let reads = self.reads.0.lock().unwrap();
        drop(self.reads.1.wait_while(reads, |reads| !*reads).unwrap());
        self.got.lock().unwrap().extend_from_slice(data);
        Ok(data.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// A live terminal over `input`. `close_kill_only` ends it without touching
/// anything outside the test.
fn terminal(input: &Input) -> Arc<TerminalSession> {
    let mut session = make_live_test_session(Arc::default());
    session.writer = Arc::new(Mutex::new(Box::new(input.clone())));
    session.mark_input_funnel_observed_from_spawn();
    Arc::new(session)
}

/// What `work` answers, on a thread of its own, so that work that hangs fails
/// the test instead of stopping it.
fn without_waiting<T: Send + 'static>(what: &str, work: impl FnOnce() -> T + Send + 'static) -> T {
    let (done, answer) = mpsc::channel();
    std::thread::spawn(move || {
        let _ = done.send(work());
    });
    answer
        .recv_timeout(SOON)
        .unwrap_or_else(|_| panic!("{what} waits for the program"))
}

#[test]
fn typing_waits_for_no_program_and_loses_nothing() {
    let (stuck, reading) = (Input::default(), Input::default());
    reading.read();
    let (one, other) = (terminal(&stuck), terminal(&reading));

    let typed_into = Arc::clone(&one);
    without_waiting("typing", move || {
        for key in ["l", "s", "\r"] {
            typed_into
                .type_input(key.as_bytes(), PtyWriteCaller::TauriTerminalWrite)
                .expect("accepted");
        }
    });
    assert!(!one.flush_typed(Duration::from_millis(20)));
    other
        .type_input(b"pwd", PtyWriteCaller::TauriTerminalWrite)
        .expect("accepted");
    assert!(other.flush_typed(SOON));
    assert_eq!(reading.text(), "pwd");

    stuck.read();
    assert!(one.flush_typed(SOON));
    assert_eq!(stuck.text(), "ls\r");
    one.close_kill_only();
    other.close_kill_only();
}

/// Nobody may paste behind text that the funnel has not seen.
#[test]
fn the_draft_is_unknown_while_typed_text_waits() {
    let input = Input::default();
    let session = terminal(&input);
    assert_eq!(session.draft_state(), PaneDraftState::NoDraft);
    session
        .type_input(b"half a line", PtyWriteCaller::TauriTerminalWrite)
        .expect("accepted");
    assert_eq!(
        session.draft_state(),
        PaneDraftState::Unknown {
            reason: DraftUnknownReason::InputWaiting
        }
    );
    input.read();
    assert!(session.flush_typed(SOON));
    assert!(session.draft_state().is_draft());
    session.close_kill_only();
}

#[test]
fn a_prompt_stands_behind_the_text_typed_before_it() {
    let input = Input::default();
    let session = terminal(&input);
    session
        .type_input(b"first ", PtyWriteCaller::TauriTerminalWrite)
        .expect("accepted");
    let (pasted_into, reads) = (Arc::clone(&session), input.clone());
    let prompt =
        std::thread::spawn(move || pasted_into.insert_prompt("second", PtyWriteCaller::Test));
    std::thread::sleep(Duration::from_millis(50));
    reads.read();
    prompt.join().unwrap().expect("inserted");
    let text = input.text();
    assert!(
        text.starts_with("first ") && text.contains("second"),
        "{text:?}"
    );
    session.close_kill_only();
}

/// A prompt behind text that no program reads is refused, and none of it is
/// written later.
#[test]
fn a_prompt_does_not_wait_for_ever_behind_typed_text() {
    let input = Input::default();
    let session = terminal(&input);
    session
        .type_input(b"typed", PtyWriteCaller::TauriTerminalWrite)
        .expect("accepted");
    let pasted_into = Arc::clone(&session);
    without_waiting("the prompt", move || {
        pasted_into.insert_prompt("prompt", PtyWriteCaller::Test)
    })
    .expect_err("the typed text still waits");
    input.read();
    assert!(session.flush_typed(SOON));
    assert_eq!(input.text(), "typed");
    session.close_kill_only();
}

/// What `submit` answers, which types a prompt into a terminal that shows
/// `screen`, at the latest after `start`. Typed text that no program reads is in
/// front of it, and the rest of the runtime must go on meanwhile. Run it in a
/// runtime with one worker, which stands still if the prompt waits there.
pub(crate) async fn waits_alone<F>(
    screen: &str,
    start: Duration,
    submit: impl FnOnce(Arc<TerminalSession>) -> F,
) -> F::Output
where
    F: std::future::Future + Send + 'static,
    F::Output: Send + 'static,
{
    let input = Input::default();
    let session = terminal(&input);
    session
        .grid()
        .lock()
        .unwrap()
        .feed(&mut vte::Parser::new(), screen.as_bytes());
    session
        .type_input(b"typed", PtyWriteCaller::TauriTerminalWrite)
        .expect("accepted");
    let prompt = tokio::spawn(submit(Arc::clone(&session)));
    let started = std::time::Instant::now();
    tokio::time::sleep(start + Duration::from_millis(100)).await;
    assert!(started.elapsed() < start + TYPED_BEFORE_PROMPT / 2);
    assert!(!prompt.is_finished(), "it still waits");
    input.read();
    let answer = prompt.await.unwrap();
    let text = input.text();
    assert!(
        text.starts_with("typed") && text.ends_with('\r'),
        "{text:?}"
    );
    session.close_kill_only();
    answer
}

#[tokio::test]
async fn a_waiting_prompt_does_not_hold_up_async_code() {
    waits_alone("", Duration::ZERO, |session| {
        session.submit_prompt_async("go on".to_string(), PtyWriteCaller::Test)
    })
    .await
    .expect("submitted");
}

#[test]
fn a_full_terminal_refuses_more_and_says_so_to_a_probe() {
    let input = Input::default();
    let session = terminal(&input);
    session
        .type_input(&vec![b'x'; 2 << 20], PtyWriteCaller::HttpWrite)
        .expect("one paste of any size is accepted");
    for refused in [
        session.type_input(b"y", PtyWriteCaller::HttpWrite),
        session.probe_writable(),
    ] {
        let error = refused.expect_err("there is no room");
        assert!(error.starts_with(TERMINAL_INPUT_FULL), "{error}");
    }
    input.read();
    assert!(session.flush_typed(SOON));
    session.probe_writable().expect("there is room again");
    session.close_kill_only();
}

#[test]
fn a_terminal_that_has_ended_refuses_typing_at_once() {
    let input = Input::default();
    let session = terminal(&input);
    session
        .type_input(b"a", PtyWriteCaller::TauriTerminalWrite)
        .expect("accepted");
    session
        .type_input(b"b", PtyWriteCaller::TauriTerminalWrite)
        .expect("accepted");
    session.close_kill_only();
    let error = session
        .type_input(b"c", PtyWriteCaller::TauriTerminalWrite)
        .expect_err("it has ended");
    assert!(error.starts_with(TERMINAL_EXITED), "{error}");
    input.read();
    assert!(session.flush_typed(SOON));
    assert!(!input.text().contains('b'), "the close gives up what waits");
}

/// A pane whose writer never blocks tells its typist of a failure at once.
#[test]
fn a_remote_pane_is_written_by_its_typist() {
    struct Remote;
    impl PaneIo for Remote {
        fn reader(&self) -> Result<Box<dyn Read + Send>, String> {
            Ok(Box::new(std::io::empty()))
        }
        fn writer(&self) -> Result<Box<dyn Write + Send>, String> {
            Ok(Box::new(std::io::sink()))
        }
        fn writer_can_block(&self) -> bool {
            false
        }
        fn resize(&self, _cols: u16, _rows: u16) -> Result<(), String> {
            Ok(())
        }
        fn wait(&self) -> Result<i32, String> {
            Ok(0)
        }
        fn kill(&self, _budget: Duration) -> Result<(), String> {
            Ok(())
        }
        fn set_paused(&self, _paused: bool) -> Result<(), String> {
            Ok(())
        }
        fn pid(&self) -> Option<u32> {
            None
        }
        fn credential_scrub(&self) -> crate::terminal::pane_io::CredentialScrub {
            crate::terminal::pane_io::CredentialScrub::NoChildEnv
        }
        fn release(&self, _budget: Duration) -> Result<(), String> {
            Ok(())
        }
    }
    struct Broken;
    impl Write for Broken {
        fn write(&mut self, _data: &[u8]) -> std::io::Result<usize> {
            Err(std::io::ErrorKind::BrokenPipe.into())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    let mut session = make_live_test_session(Arc::default());
    session.io = Arc::new(Remote);
    session.writer = Arc::new(Mutex::new(Box::new(Broken)));
    let session = Arc::new(session);
    session
        .type_input(b"x", PtyWriteCaller::TauriTerminalWrite)
        .expect_err("the link is down");
    session.close_kill_only();
}

/// A shutdown waits for typed text in all terminals together, not for each.
#[test]
fn a_shutdown_waits_once_for_all_terminals() {
    let manager = TerminalManager::new();
    let stuck: Vec<Input> = (0..20).map(|_| Input::default()).collect();
    for (n, input) in stuck.iter().enumerate() {
        let session = terminal(input);
        session
            .type_input(b"x", PtyWriteCaller::TauriTerminalWrite)
            .expect("accepted");
        manager.insert_for_test(&format!("t{n}"), session);
    }
    let start = Instant::now();
    assert!(!manager.flush_typed(Duration::from_secs(1)));
    assert!(start.elapsed() < Duration::from_secs(10), "one limit each");
    stuck.iter().for_each(Input::read);
    assert!(manager.flush_typed(SOON));
    for (_, session) in manager.sessions_snapshot() {
        session.close_kill_only();
    }
}
