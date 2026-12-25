use super::*;
use serde_json::json;
use session_lifecycle::closing::schedule::{ahead, Ahead};
use std::io::Write;

const START: Ms = 1_766_500_000_000;

fn stamp(at: Ms) -> String {
    chrono::DateTime::from_timestamp_millis(START + at)
        .unwrap()
        .to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
}

/// A tool call, as Claude Code writes it.
fn call(at: Ms, id: &str, name: &str, input: Value) -> Value {
    json!({
        "type": "assistant", "timestamp": stamp(at),
        "message": {"role": "assistant", "stop_reason": "tool_use",
                    "content": [{"type": "tool_use", "id": id, "name": name, "input": input}]},
    })
}

/// The result of that call.
fn result(at: Ms, id: &str, result: Value) -> Value {
    json!({
        "type": "user", "timestamp": stamp(at),
        "message": {"role": "user",
                    "content": [{"type": "tool_result", "tool_use_id": id, "content": "done"}]},
        "toolUseResult": result,
    })
}

fn command(at: Ms, task: &str, what: &str) -> [Value; 2] {
    let id = format!("toolu_{task}");
    [
        call(
            at,
            &id,
            "Bash",
            json!({"command": what, "run_in_background": true}),
        ),
        result(at + 1, &id, json!({"stdout": "", "backgroundTaskId": task})),
    ]
}

fn monitor(at: Ms, task: &str, timeout: Ms, persistent: bool) -> [Value; 2] {
    let id = format!("toolu_{task}");
    [
        call(
            at,
            &id,
            "Monitor",
            json!({"description": format!("watch {task}")}),
        ),
        result(
            at + 1,
            &id,
            json!({"taskId": task, "timeoutMs": timeout, "persistent": persistent}),
        ),
    ]
}

fn notification(task: &str, status: Option<&str>) -> String {
    let status = status
        .map(|s| format!("<status>{s}</status>\n"))
        .unwrap_or_default();
    format!("<task-notification>\n<task-id>{task}</task-id>\n{status}</task-notification>")
}

fn queued(at: Ms, text: String) -> Value {
    json!({"type": "queue-operation", "operation": "enqueue", "timestamp": stamp(at), "content": text})
}

fn folded(records: &[Value]) -> Ledger {
    let mut ledger = Ledger::default();
    for record in records {
        ledger.line(format!("{record}\n").as_bytes());
    }
    ledger
}

fn running(ledger: &Ledger, started: Option<Ms>, now: Ms) -> Vec<&str> {
    ledger
        .running(started.map(|s| START + s), START + now)
        .iter()
        .map(|t| t.id.as_str())
        .collect()
}

#[test]
fn a_command_runs_until_its_end_is_reported() {
    let started = command(0, "b1", "npm run dev\nsecond line");
    let ledger = folded(&started);
    let [task] = ledger.running(None, START)[..] else {
        panic!("{ledger:?}");
    };
    // Only the program: what follows may be anybody's password.
    assert_eq!((task.what.as_str(), task.monitor), ("npm", false));
    let secret = folded(&command(0, "b1", "TOKEN=abc make"));
    assert_eq!(secret.running(None, START)[0].what, "");

    let texts = notification("b1", Some("failed"));
    let ends = [
        queued(9, texts.clone()),
        json!({"type": "user", "timestamp": stamp(9), "message": {"role": "user", "content": texts.clone()}}),
        json!({"type": "attachment", "timestamp": stamp(9),
               "attachment": {"type": "queued_command", "prompt": texts}}),
        result(
            9,
            "toolu_stop",
            json!({"message": "stopped", "task_id": "b1", "task_type": "local_bash"}),
        ),
    ];
    for end in ends {
        let mut records = started.to_vec();
        records.push(end);
        assert!(
            running(&folded(&records), None, 10).is_empty(),
            "{records:?}"
        );
    }
}

#[test]
fn what_only_mentions_an_end_ends_nothing() {
    let mut records = command(0, "b1", "make").to_vec();
    records.push(queued(2, notification("b2", Some("completed"))));
    records.push(queued(
        3,
        format!("read this: {}", notification("b1", Some("completed"))),
    ));
    // A subagent's own records stand in the same file.
    let mut aside = queued(4, notification("b1", Some("completed")));
    aside["isSidechain"] = json!(true);
    records.push(aside);
    assert_eq!(running(&folded(&records), None, 10), ["b1"]);
}

#[test]
fn a_monitor_ends_with_a_status_or_at_its_time() {
    let mut records = monitor(0, "m1", 5 * MINUTE, false).to_vec();
    records.push(queued(9, notification("m1", None)));
    let ledger = folded(&records);
    assert_eq!(
        running(&ledger, None, 5 * MINUTE),
        ["m1"],
        "an event is no end"
    );
    assert!(running(&ledger, None, 7 * MINUTE).is_empty());

    let lasting = folded(&monitor(0, "m2", 5 * MINUTE, true));
    assert_eq!(running(&lasting, None, 500 * MINUTE), ["m2"]);
    records.push(queued(10, notification("m1", Some("completed"))));
    assert!(running(&folded(&records), None, 11).is_empty());
}

#[test]
fn what_an_earlier_process_started_died_with_it() {
    let mut records = command(0, "old", "make").to_vec();
    records.extend(command(100, "new", "make test"));
    let ledger = folded(&records);
    assert_eq!(running(&ledger, None, 200), ["old", "new"]);
    assert_eq!(running(&ledger, Some(50), 200), ["new"]);
}

#[test]
fn an_agent_is_waited_for_until_its_result_comes() {
    let mut records = vec![call(
        0,
        "toolu_a",
        "Agent",
        json!({"description": "look around"}),
    )];
    records.push(json!({"type": "assistant", "timestamp": stamp(1), "message": {"content": []}}));
    let ledger = folded(&records);
    let waits_for = ledger.agents_in_turn(None);
    assert_eq!(waits_for.len(), 1);
    assert_eq!(waits_for[0].what, "look around");
    // The `claude` that made the call was killed: nobody waits any more.
    assert_eq!(ledger.agents_in_turn(Some(START)), waits_for);
    assert_eq!(ledger.agents_in_turn(Some(START + 1)), []);
    let unnamed = folded(&[call(0, "a", "Agent", json!({"prompt": "the key is 7"}))]);
    assert_eq!(unnamed.agents_in_turn(None)[0].what, "");
    // Nothing but the id of the call says whose result this is.
    records.push(result(2, "toolu_a", json!("found it")));
    assert_eq!(folded(&records).agents_in_turn(None), []);
}

#[test]
fn a_damaged_line_that_may_have_started_something_is_counted() {
    let mut ledger = folded(&command(0, "b1", "make"));
    ledger.line(b"{\"type\":\"user\", half of nothing we look for\n");
    assert_eq!(ledger.damaged(None), 0);
    let whole = command(50, "b2", "make test")[1].to_string();
    ledger.line(whole.replacen("\"type\"", "type", 1).as_bytes());
    assert_eq!(ledger.damaged(Some(START + 51)), 1);
    assert_eq!(ledger.damaged(Some(START + 52)), 0);
    // Broken off before its time: as old as the record before it.
    let mut ledger = folded(&command(0, "b1", "make"));
    ledger.line(b"{\"message\":{\"content\":[{\"name\":\"Bash\"\n");
    assert_eq!(ledger.damaged(Some(START + 1)), 1);
    assert_eq!(ledger.damaged(Some(START + 2)), 0);
}

#[test]
fn wake_ups_and_jobs_are_kept_in_their_order() {
    let wake = |at: Ms, due: Ms| {
        result(
            at,
            "toolu_w",
            json!({"scheduledFor": START + due, "clampedDelaySeconds": 60}),
        )
    };
    let job = |at: Ms, id: &str, recurring: bool, durable: bool| {
        result(
            at,
            "toolu_c",
            json!({"id": id, "humanSchedule": "hourly", "recurring": recurring,
                   "durable": durable, "nextFireAt": (START + at + 60_000) as f64 + 0.25}),
        )
    };
    let ahead_after = |records: &[Value]| ahead(folded(records).seen(), None);
    let once = Ahead {
        wake_up: Some(START + 900),
        repeating: false,
    };
    assert_eq!(ahead_after(&[wake(0, 900)]), once);
    let stopped = result(5, "toolu_w", json!({"scheduledFor": 0, "stopped": true}));
    assert_eq!(ahead_after(&[wake(0, 900), stopped]), Ahead::default());

    let armed = [job(0, "j1", true, false), job(1, "j2", false, false)];
    assert!(ahead_after(&armed).repeating);
    let mut gone = armed.to_vec();
    gone.push(call(2, "toolu_d", "CronDelete", json!({"id": "j1"})));
    assert_eq!(
        ahead_after(&gone),
        Ahead {
            wake_up: Some(START + 60_001),
            repeating: false
        }
    );

    // Taken up again: the list says what is armed now, durable jobs apart.
    let list = |tasks: Value, wakeup: Value| {
        json!({"type": "attachment", "timestamp": stamp(50),
               "attachment": {"type": "session_cron_carry", "tasks": tasks, "wakeup": wakeup}})
    };
    // One that runs once keeps the time it was armed for.
    let once_more = list(json!([{"id": "j2", "recurring": false}]), Value::Null);
    let mut taken_up = armed.to_vec();
    taken_up.push(once_more);
    assert_eq!(
        ahead_after(&taken_up),
        Ahead {
            wake_up: Some(START + 60_001),
            repeating: false
        }
    );
    let nothing = list(json!([]), Value::Null);
    let mut resumed = vec![wake(0, 900), job(1, "j1", true, false), nothing];
    assert_eq!(ahead_after(&resumed), Ahead::default());
    resumed.insert(0, job(0, "kept", true, true));
    assert!(ahead_after(&resumed).repeating);
    let carried = list(
        json!([{"id": "j9", "cron": "0 * * * *", "prompt": "look", "recurring": true}]),
        json!({"prompt": "go on", "scheduledFor": START + 990}),
    );
    assert_eq!(
        ahead_after(&[wake(0, 900), carried]),
        Ahead {
            wake_up: Some(START + 990),
            repeating: true
        }
    );
}

#[test]
fn its_own_edits_are_remembered_by_file() {
    let ledger = folded(&[
        call(
            1,
            "e1",
            "Edit",
            json!({"file_path": "D:/a.rs", "old_string": "x"}),
        ),
        call(
            2,
            "e2",
            "NotebookEdit",
            json!({"notebook_path": "D:/b.ipynb"}),
        ),
        call(
            3,
            "e3",
            "Write",
            json!({"file_path": "D:/a.rs", "content": "y"}),
        ),
        call(4, "r1", "Read", json!({"file_path": "D:/c.rs"})),
    ]);
    let edits: Vec<_> = ledger
        .edits()
        .iter()
        .map(|(f, at)| (f.as_str(), at - START))
        .collect();
    assert_eq!(edits, [("D:/a.rs", 3), ("D:/b.ipynb", 2)]);
}

#[test]
fn a_file_is_read_on_from_where_the_last_reading_stopped() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("t.jsonl");
    let mut file = std::fs::File::create(&path).unwrap();
    let ids = || running(&read(&path).unwrap(), None, 0).join(",");

    for record in command(0, "b1", "make") {
        writeln!(file, "{record}").unwrap();
    }
    assert_eq!(ids(), "b1");

    // A line in the writing is read when it is whole.
    let [asked, answered] = command(5, "b2", "make test").map(|r| r.to_string());
    let (first, second) = answered.split_at(40);
    write!(file, "{asked}\n{first}").unwrap();
    assert_eq!(ids(), "b1");
    writeln!(file, "{second}").unwrap();
    assert_eq!(ids(), "b1,b2");

    // Another file under the same name is read from its beginning.
    let mut file = std::fs::File::create(&path).unwrap();
    writeln!(file, "{}", command(0, "b3", "ls")[1]).unwrap();
    assert_eq!(ids(), "b3");

    assert!(read(&dir.path().join("none.jsonl")).is_err());
}
