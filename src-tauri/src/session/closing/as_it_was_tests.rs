use std::io::Write;
use std::time::{Duration, SystemTime};

use serde_json::{json, Value};
use session_lifecycle::closing::{HOUR, MINUTE};
use tempfile::TempDir;

use super::*;
use crate::session::transcript_facts::find_copies;

/// 2026-12-24T10:00:00Z, when the `claude` began that was closed.
pub(in super::super) const BEGAN: Ms = 1_798_106_400_000;
pub(in super::super) const CLOSED: Ms = BEGAN + 30 * MINUTE;

/// A session in a folder of its own.
pub(in super::super) struct Session(TempDir);

impl Session {
    pub fn that_wrote(records: &[Value]) -> Self {
        let session = Session(tempfile::tempdir().unwrap());
        session.writes(records);
        session
    }

    pub fn writes(&self, records: &[Value]) {
        append(&self.project().join("s.jsonl"), records);
    }

    pub fn copies(&self) -> Vec<TranscriptCopy> {
        find_copies(&[self.0.path().into()], "s").unwrap()
    }

    fn project(&self) -> std::path::PathBuf {
        self.0.path().join("projects").join("p")
    }

    /// An agent it started in the background, with the minute in which its
    /// record was last written.
    fn agent(&self, id: &str, finished: bool, minute: Ms, records: &[Value]) {
        let folder = self.project().join("s").join("subagents");
        append(&folder.join(format!("agent-{id}.jsonl")), records);
        let mut meta = json!({"requestShape": "background"});
        if finished {
            meta["finished"] = json!(true);
        }
        let path = folder.join(format!("agent-{id}.meta.json"));
        std::fs::write(&path, meta.to_string()).unwrap();
        let written = Duration::from_millis((BEGAN + minute * MINUTE).unsigned_abs());
        let file = std::fs::File::options().write(true).open(&path).unwrap();
        file.set_modified(SystemTime::UNIX_EPOCH + written).unwrap();
    }
}

fn append(path: &Path, records: &[Value]) {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    let file = std::fs::File::options()
        .create(true)
        .append(true)
        .open(path);
    let mut file = file.unwrap();
    for record in records {
        writeln!(file, "{record}").unwrap();
    }
}

fn stamp(minute: Ms) -> String {
    let time = chrono::DateTime::from_timestamp_millis(BEGAN + minute * MINUTE).unwrap();
    time.to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
}

pub(in super::super) fn prompt(minute: Ms) -> Value {
    json!({"type": "user", "timestamp": stamp(minute), "message": {"role": "user", "content": "go"}})
}

pub(in super::super) fn answer(minute: Ms) -> Value {
    json!({
        "type": "assistant", "timestamp": stamp(minute),
        "message": {"role": "assistant", "stop_reason": "end_turn",
                    "content": [{"type": "text", "text": "done"}]},
    })
}

/// A call of `tool` and its result.
fn call(minute: Ms, tool: &str, result: Value) -> [Value; 2] {
    let id = format!("toolu_{minute}");
    [
        json!({
            "type": "assistant", "timestamp": stamp(minute),
            "message": {"role": "assistant", "stop_reason": "tool_use",
                        "content": [{"type": "tool_use", "id": id, "name": tool, "input": {}}]},
        }),
        json!({
            "type": "user", "timestamp": stamp(minute), "toolUseResult": result,
            "message": {"role": "user",
                        "content": [{"type": "tool_result", "tool_use_id": id, "content": "ok"}]},
        }),
    ]
}

fn command(minute: Ms, task: &str) -> [Value; 2] {
    call(minute, "Bash", json!({"backgroundTaskId": task}))
}

pub(in super::super) fn wake_up(minute: Ms, due: Ms) -> [Value; 2] {
    let due = BEGAN + due * MINUTE;
    call(minute, "ScheduleWakeup", json!({"scheduledFor": due}))
}

/// Claude Code says that a command has ended.
fn ended(minute: Ms, task: &str, how: &str) -> Value {
    let text = format!(
        "<task-notification>\n<task-id>{task}</task-id>\n<status>{how}</status>\n</task-notification>"
    );
    json!({"type": "queue-operation", "operation": "enqueue", "timestamp": stamp(minute),
           "content": text})
}

fn at_the_close(session: &Session) -> Then {
    read(session.copies(), Some(BEGAN), CLOSED).unwrap()
}

const NOTHING: Then = Then {
    turn_open: false,
    background_open: false,
    schedule: Ahead {
        wake_up: None,
        repeating: false,
    },
};

#[test]
fn what_came_later_was_not_so_yet() {
    let session = Session::that_wrote(&[prompt(1), answer(2)]);
    assert_eq!(at_the_close(&session), NOTHING);
    session.writes(&[prompt(31)]);
    session.writes(&command(32, "b1"));
    session.writes(&wake_up(33, 90));
    assert_eq!(at_the_close(&session), NOTHING);

    let later = read(session.copies(), Some(BEGAN), CLOSED + HOUR).unwrap();
    assert!(later.turn_open && later.background_open);
    assert_eq!(later.schedule.wake_up, Some(BEGAN + 90 * MINUTE));
}

#[test]
fn a_command_that_died_with_the_close_was_running_at_it() {
    let started = || [&[prompt(1)][..], &command(2, "b1"), &[answer(3)]].concat();
    let session = Session::that_wrote(&started());
    assert!(at_the_close(&session).background_open);
    // Written when the session is opened again.
    session.writes(&[ended(40, "b1", "killed"), answer(41)]);
    assert!(at_the_close(&session).background_open);

    let session = Session::that_wrote(&started());
    session.writes(&[ended(10, "b1", "completed"), answer(11)]);
    assert_eq!(at_the_close(&session), NOTHING);
}

#[test]
fn a_turn_without_its_end_was_open() {
    let session = Session::that_wrote(&[prompt(1), answer(2), prompt(29)]);
    assert!(at_the_close(&session).turn_open);
    session.writes(&[answer(31)]);
    assert!(at_the_close(&session).turn_open);
}

#[test]
fn what_an_earlier_claude_started_had_died_with_it() {
    let session = Session::that_wrote(&[prompt(1)]);
    session.writes(&command(2, "b1"));
    session.writes(&wake_up(3, 90));
    session.writes(&[answer(4), prompt(21), answer(22)]);
    let read = |started| read(session.copies(), started, CLOSED).unwrap();
    assert_eq!(read(Some(BEGAN + 20 * MINUTE)), NOTHING);
    // Nobody knows when the last one began: everything counts.
    let all = read(None);
    assert!(all.background_open && all.schedule.wake_up.is_some());
}

#[test]
fn an_agent_is_asked_what_it_did_at_the_close() {
    let working = call(25, "Bash", json!({}));
    let worked = |finished, minute, records: &[Value], started: Ms| {
        let session = Session::that_wrote(&[prompt(1), answer(2)]);
        session.agent("a", finished, minute, records);
        let started = Some(BEGAN + started * MINUTE);
        read(session.copies(), started, CLOSED)
            .unwrap()
            .background_open
    };
    assert!(worked(false, 1, &working, 0));
    // Its record was finished before the close, or its last word came before it.
    assert!(!worked(true, 29, &working, 0));
    assert!(!worked(true, 45, &[prompt(1), answer(10)], 0));
    // It went on after the close: the session was opened again.
    let went_on = [&working[..], &[answer(40)]].concat();
    assert!(worked(true, 45, &went_on, 0));
    // Launched after the close, or before the `claude` that was closed.
    assert!(!worked(false, 35, &call(35, "Bash", json!({})), 0));
    assert!(!worked(false, 1, &working, 26));
}

#[test]
fn what_cannot_be_read_is_an_error() {
    let read = |copies| read(copies, Some(BEGAN), CLOSED);
    assert!(read(Vec::new()).is_err());
    // It has only what came later.
    assert!(read(Session::that_wrote(&[prompt(31)]).copies()).is_err());
    let cut = Session::that_wrote(&[prompt(1), answer(2)]);
    cut.writes(&[json!({"type": "user", "timestamp": "?", "message": {}})]);
    assert!(read(cut.copies()).is_err());

    let session = Session::that_wrote(&[prompt(1), answer(2)]);
    session.agent("a", false, 1, &[]);
    std::fs::remove_file(session.project().join("s/subagents/agent-a.jsonl")).unwrap();
    assert!(read(session.copies()).is_err());
    // Another one was at work. That is an answer.
    session.agent("b", false, 1, &call(25, "Bash", json!({})));
    assert!(read(session.copies()).unwrap().background_open);
}
