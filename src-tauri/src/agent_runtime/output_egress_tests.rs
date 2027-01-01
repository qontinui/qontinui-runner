//! A headless agent's output leaves this machine only while both switches of
//! its tenant and the user's own toggle are on, and with its secrets masked. A
//! line coord refuses is dropped and counted; one it could not take waits. The
//! local log keeps every line as it came.
//!
//! A shell stands in for the agent and a double for coord. The egress pins are
//! per thread, and so is a `#[tokio::test]` with the tasks it spawns. All lines
//! and secrets here are made up.

#![cfg(test)]

use super::*;
use crate::egress::test_support::{pin, pin_for};
use crate::egress::{Flow, Level};
use crate::test_coord::{a_port_nothing_listens_on, coord_fixture, CoordFixture, ScriptedCoord};
use uuid::Uuid;

const AGENT: Uuid = Uuid::from_u128(0xC);
/// The tenant the agent works for.
const OWN: Uuid = Uuid::from_u128(0xA);
const SWITCHES: [Flow; 2] = [Flow::TranscriptSync, Flow::TerminalStream];
/// Every line is posted under this path.
const ROUTE: &str = "/agents/";

/// The coord this machine is connected to. It answers each line with the next of
/// `answers` (the last one repeats).
async fn connected_coord(answers: &[u16]) -> (ScriptedCoord, CoordFixture) {
    let fixture = coord_fixture();
    let answers = answers
        .iter()
        .map(|status| (*status, "{}".to_string()))
        .collect();
    let coord = ScriptedCoord::start(vec![(ROUTE, answers)]).await;
    fixture.connect(&coord.base);
    (coord, fixture)
}

/// A run of an agent of [`OWN`] with `lines` waiting to be offered again.
async fn run_with_waiting(lines: &[&str]) -> Arc<OutputForwarder> {
    let output = OutputForwarder::new(AGENT, Some(OWN));
    for line in lines {
        output.queue.lock().await.push_back(LogLine {
            stream: "stdout".to_string(),
            line: line.to_string(),
            at: chrono::Utc::now(),
        });
    }
    output
}

/// The lines coord was offered, in order.
fn offered(coord: &ScriptedCoord) -> Vec<String> {
    let bodies = coord.bodies(ROUTE);
    let lines = bodies.iter().filter_map(|body| body["line"].as_str());
    lines.map(str::to_string).collect()
}

/// Pump an agent of `tenant` that prints `out`, then a line on stderr, and
/// exits; its local log.
async fn pump(tenant: Option<Uuid>, out: &str) -> String {
    let shell = if cfg!(windows) {
        ["cmd", "/c"]
    } else {
        ["sh", "-c"]
    };
    let mut child = crate::process_helpers::tokio_no_window(shell[0])
        .args([shell[1], &format!("echo {out}&& echo the error words>&2")])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("a shell in the agent's place");
    let dir = tempfile::tempdir().expect("tempdir");
    let log = dir.path().join("agent.log");
    let exit = pump_subprocess(AGENT, tenant, &mut child, Some(&log), None).await;
    assert_eq!(exit.expect("the pump ends with the child"), 0);
    std::fs::read_to_string(&log).expect("the agent's local log")
}

/// The lines coord received, sorted: an agent's two streams race.
fn received(coord: &ScriptedCoord) -> Vec<String> {
    let mut lines: Vec<String> = coord
        .bodies(ROUTE)
        .iter()
        .map(|body| format!("{}: {}", body["stream"], body["line"]))
        .collect();
    lines.sort();
    lines
}

/// An agent of `tenant` speaks: its local log has all of it, coord nothing.
async fn assert_stays_here(coord: &ScriptedCoord, tenant: Option<Uuid>, why: &str) {
    let log = pump(tenant, "the reply words").await;
    assert!(log.contains("[stdout] the reply words"), "{log}");
    assert!(log.contains("[stderr] the error words"), "{log}");
    assert_eq!(received(coord), [""; 0], "{why}");
}

/// How many sends the switch of `flow` has refused, as `/health` says it.
fn refusals(flow: Flow) -> u64 {
    let health = crate::egress::health_json();
    health[flow.key()]["refused"].as_u64().expect("a count")
}

/// Either switch alone keeps the output here, and so does the user's toggle.
#[tokio::test]
async fn a_closed_switch_keeps_an_agents_output_on_the_machine() {
    let (coord, _fixture) = connected_coord(&[200]).await;
    let _open = SWITCHES.map(|flow| pin(flow, Level::On));
    for closed in SWITCHES {
        let _closed = pin_for(closed, OWN, Level::Off);
        let before = refusals(closed);
        assert_stays_here(&coord, Some(OWN), &format!("{closed:?} is off")).await;
        assert!(refusals(closed) > before, "{closed:?} counts no refusal");
    }
    crate::settings::save_coord_sync_enabled(false).expect("save the user's toggle");
    assert_stays_here(&coord, Some(OWN), "the user's toggle is off").await;
}

/// No answer is not a yes.
#[tokio::test]
async fn output_whose_switches_cannot_be_read_stays_on_the_machine() {
    let (coord, _fixture) = connected_coord(&[200]).await;
    let unanswered = Some(Uuid::new_v4());
    assert_stays_here(&coord, unanswered, "coord has not answered for it").await;

    let _open = SWITCHES.map(|flow| pin(flow, Level::On));
    assert_stays_here(&coord, None, "nothing says whose agent it is").await;
}

/// With its tenant's own switches open, every line goes.
#[tokio::test]
async fn an_open_agents_output_leaves_with_its_secrets_masked() {
    let (coord, _fixture) = connected_coord(&[200]).await;
    let _others = SWITCHES.map(|flow| pin(flow, Level::Off));
    let _own = SWITCHES.map(|flow| pin_for(flow, OWN, Level::On));
    let secret = ["made", "up", "password"].join("-");
    let log = pump(Some(OWN), &format!("token={secret}")).await;
    assert!(log.contains(&secret), "the local log is not masked: {log}");
    assert_eq!(
        received(&coord),
        [
            r#""stderr": "the error words""#,
            r#""stdout": "token=***REDACTED***""#
        ]
    );
}

/// A waiting line is judged again before it is offered again, and a line that
/// may not leave never waits. The stall watch hears the agent either way.
#[tokio::test]
async fn a_line_queued_before_a_switch_closed_is_dropped() {
    let (coord, _fixture) = connected_coord(&[503]).await;
    let _open = SWITCHES.map(|flow| pin(flow, Level::On));
    for closed in SWITCHES {
        let output = run_with_waiting(&[]).await;
        let print = |line: &'static [u8]| {
            let heard = Arc::new(AtomicBool::new(false));
            let (output, flag) = (output.clone(), heard.clone());
            async move {
                forward_stream("stdout", line, output, None, flag).await;
                heard.load(Ordering::Relaxed)
            }
        };
        assert!(print(b"the reply words\n").await);
        let offered = coord.hits(ROUTE);
        assert_eq!(output.queue.lock().await.len(), 1, "fixture: it waits");

        let _closed = pin_for(closed, OWN, Level::Off);
        assert!(print(b"more words\n").await, "the stall watch went deaf");
        flush_log_queue(&output).await;
        assert_eq!(coord.hits(ROUTE), offered, "{closed:?} is off");
        assert!(output.queue.lock().await.is_empty(), "{closed:?} is off");
    }
}

/// A line coord refuses would only be refused again. It is dropped and counted,
/// and the lines behind it are offered.
#[tokio::test]
async fn a_refused_line_holds_up_no_line_behind_it() {
    let (coord, _fixture) = connected_coord(&[400, 200]).await;
    let _open = SWITCHES.map(|flow| pin(flow, Level::On));
    let output = run_with_waiting(&["one", "two", "three"]).await;

    flush_log_queue(&output).await;
    assert_eq!(offered(&coord), ["one", "two", "three"], "each once");
    assert!(output.queue.lock().await.is_empty(), "none still waits");
    assert_eq!(output.refused.load(Ordering::Relaxed), 1);
}

/// A 503 is no refusal. The line keeps its place and is offered again.
#[tokio::test]
async fn a_line_coord_could_not_take_keeps_its_place() {
    let (coord, _fixture) = connected_coord(&[503, 200]).await;
    let _open = SWITCHES.map(|flow| pin(flow, Level::On));
    let output = run_with_waiting(&["one", "two", "three"]).await;

    flush_log_queue(&output).await;
    assert_eq!(offered(&coord), ["one"]);
    assert_eq!(output.queue.lock().await.len(), 3, "all of them still wait");
    flush_log_queue(&output).await;
    assert_eq!(offered(&coord), ["one", "one", "two", "three"]);
    assert!(output.queue.lock().await.is_empty(), "none still waits");
    assert_eq!(output.refused.load(Ordering::Relaxed), 0);
}

/// Without any answer a line waits too, and what waits is masked already.
#[tokio::test]
async fn a_line_without_an_answer_waits_with_its_secrets_masked() {
    let fixture = coord_fixture();
    let (_closed, port) = a_port_nothing_listens_on();
    fixture.connect(&format!("http://127.0.0.1:{port}"));
    let _open = SWITCHES.map(|flow| pin(flow, Level::On));
    let output = run_with_waiting(&[]).await;
    let secret = ["made", "up", "password"].join("-");
    let printed = std::io::Cursor::new(format!("token={secret}\n"));
    forward_stream("stdout", printed, output.clone(), None, Arc::default()).await;

    let waiting = output.queue.lock().await;
    let waiting: Vec<&str> = waiting.iter().map(|log| log.line.as_str()).collect();
    assert_eq!(waiting, ["token=***REDACTED***"]);
    assert_eq!(output.refused.load(Ordering::Relaxed), 0);
}

/// A stream that ends offers the waiting lines a last time. After an operator's
/// stop nobody else is left to do it.
#[tokio::test]
async fn a_waiting_line_is_offered_a_last_time_as_its_stream_ends() {
    let (coord, _fixture) = connected_coord(&[503, 200]).await;
    let _open = SWITCHES.map(|flow| pin(flow, Level::On));
    let output = run_with_waiting(&[]).await;
    forward_stream("stdout", &b"one\n"[..], output, None, Arc::default()).await;
    assert_eq!(offered(&coord), ["one", "one"]);
}

/// What the runner's own log says while `run` runs and coord gives every line
/// `answer`.
fn logged(answer: u16, run: impl std::future::Future<Output = ()>) -> String {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("a runtime");
    let ((), log) = crate::resource_guard::capture_logs(|| {
        runtime.block_on(async {
            let (_coord, _fixture) = connected_coord(&[answer]).await;
            let _open = SWITCHES.map(|flow| pin(flow, Level::On));
            run.await;
        })
    });
    log
}

/// The runner's own log says once, as a run ends, how many of its lines coord
/// refused, and none of their words. It says nothing of a run without any.
#[test]
fn the_end_of_a_run_says_how_many_lines_were_refused() {
    for (answer, said) in [(400, 1), (200, 0)] {
        let log = logged(answer, async {
            pump(Some(OWN), "the reply words").await;
        });
        let count = |text: &str| log.matches(text).count();
        assert_eq!(count("coord refused"), said, "{log}");
        assert_eq!(count("coord refused 2 line(s)"), said, "{log}");
        assert!(!log.contains("words"), "text in the log: {log}");
    }
}

/// An operator's stop ends the pump, but the agent's streams are still read to
/// their end. What coord refuses of them is said all the same.
#[test]
fn a_stream_read_after_a_stop_says_how_many_lines_were_refused() {
    let log = logged(400, async {
        let output = run_with_waiting(&[]).await;
        let rest = &b"the last\nwords\n"[..];
        forward_stream("stdout", rest, output, None, Arc::default()).await;
    });
    assert_eq!(log.matches("coord refused 2 line(s)").count(), 1, "{log}");
}
