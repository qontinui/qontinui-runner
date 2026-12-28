use std::path::Path;

use serde_json::json;
use session_lifecycle::closing::HOUR;
use tempfile::TempDir;

use super::super::memory::Closed;
use super::super::now;
use super::*;
use crate::session::closed_sessions::{ClosedSession, FILE_NAME};

/// A runner with its records, its list, and what its closer knows.
struct Runner {
    folder: TempDir,
    records: SessionLifecycleStore,
    list: SessionOrgStore,
    state: State,
}

impl Runner {
    fn new() -> Self {
        let folder = tempfile::tempdir().unwrap();
        Runner {
            records: SessionLifecycleStore::open(folder.path().join("records.json")).unwrap(),
            list: SessionOrgStore::open(folder.path().join("org.json")).unwrap(),
            state: State::default(),
            folder,
        }
    }

    /// A session that finished in its tab.
    fn finished(&self, id: &str) {
        self.finished_in(id, "C:/work", "C:/accounts/one");
    }

    fn finished_in(&self, id: &str, folder: &str, account: &str) {
        let record = json!({
            "claudeSessionId": id, "configDir": account, "workingDir": folder,
            "pageId": "p", "zoneIndex": 0, "terminalId": tab_of(id), "title": "a title",
            "openedAt": 1, "lastSeenAt": 1, "state": "open",
        });
        self.records
            .record_open(serde_json::from_value(record).unwrap());
        self.records.set_finished(id, true, None).unwrap();
    }

    fn record(&self, id: &str) -> TerminalSessionRecord {
        self.records.get(id).unwrap()
    }

    /// The look of one pass, while the sessions `with_a_tab` have theirs.
    /// Answers how many it added.
    fn look(&mut self, with_a_tab: &[&str]) -> usize {
        let tabs = with_a_tab.iter().map(|id| (*id).to_string()).collect();
        self.look_at(ended(&self.records, &tabs))
    }

    fn look_at(&mut self, ended: Vec<TerminalSessionRecord>) -> usize {
        let listed = self.list.closed_sessions().unwrap();
        let missing = missing(&mut self.state, ended, &listed, None, now());
        let added = missing.len();
        self.add(missing);
        added
    }

    fn add(&mut self, gone: Vec<Gone>) {
        let told = tell(&self.list, &[self.folder.path().into()], gone).unwrap();
        self.state.told_the_list.extend(told);
    }

    /// So many finished sessions that ended that one pass does not list them all,
    /// the oldest first.
    fn many(&self) -> Vec<TerminalSessionRecord> {
        self.finished("s");
        self.records.record_close("s", "pty-exit");
        let ended = (0..PER_PASS as i64 + 3).map(|i| TerminalSessionRecord {
            claude_session_id: format!("s{i}"),
            closed_at: Some(now() - 1_000 + i),
            ..self.record("s")
        });
        ended.collect()
    }

    /// Claude Code left, and an hour later somebody closed the tab in the window,
    /// which wrote what it knew. Answers when that was.
    fn left_and_closed_by_hand(&self, id: &str, resume_cmd: Option<&str>) -> Ms {
        self.records.record_close(id, "poll-dead");
        let at = self.record(id).closed_at.unwrap() + HOUR;
        self.list
            .apply(&[by_the_window(id, at, resume_cmd)])
            .unwrap();
        at
    }

    fn lines(&self) -> Vec<ClosedSession> {
        self.list.closed_sessions().unwrap().newest(99, now()).0
    }

    /// The only line there is.
    fn line(&self) -> ClosedSession {
        let mut lines = self.lines();
        assert_eq!(lines.len(), 1, "{lines:?}");
        lines.remove(0)
    }

    fn listed(&self) -> Vec<(String, Option<ClosedBy>)> {
        let lines = self.lines().into_iter();
        lines
            .map(|line| (line.session_key, line.closed_by))
            .collect()
    }

    /// The files of the list. Whatever is written makes them anew.
    fn files(&self) -> [PathBuf; 2] {
        ["org.json", FILE_NAME].map(|name| self.folder.path().join(name))
    }
}

fn by_the_window(id: &str, at: Ms, resume_cmd: Option<&str>) -> SessionOrgOp {
    SessionOrgOp::RecordClosed {
        session_key: id.into(),
        title: "its name in the window".into(),
        closed_at: at,
        resume_cmd: resume_cmd.map(str::to_string),
        closed_by: Some(ClosedBy::Person),
        last_message: None,
        working_dir: None,
        config_dir: None,
    }
}

fn tab_of(id: &str) -> String {
    format!("tab-of-{id}")
}

fn only(id: &str, by: ClosedBy) -> Vec<(String, Option<ClosedBy>)> {
    vec![(id.into(), Some(by))]
}

#[test]
fn a_session_lost_in_a_restart_is_listed_once_whatever_coord_knows_of_it() {
    // The closer remembers nothing about it: coord has no row, or has heard.
    let mut r = Runner::new();
    r.finished("s");
    r.records.record_close("s", "no-terminal");
    assert_eq!(r.look(&[]), 1);
    assert_eq!(r.listed(), only("s", ClosedBy::Restart));
    assert_eq!(r.look(&[]), 0);
    // Nor again after the next start, whatever that one looks up anew.
    let before = r.lines();
    r.list = SessionOrgStore::open(r.folder.path().join("org.json")).unwrap();
    r.state = State::default();
    r.look(&[]);
    assert_eq!(r.lines(), before);
}

#[test]
fn a_session_whose_tab_was_left_over_is_listed_once_when_the_tab_goes() {
    let left_over = || {
        let mut r = Runner::new();
        r.finished("s");
        r.state.saw([tab_of("s")]);
        r.records.record_close("s", "poll-dead");
        assert_eq!(r.look(&["s"]), 0);
        r
    };
    // The pass that removes the tab lists it. The next one adds nothing.
    let mut r = left_over();
    r.add(vec![Gone {
        record: r.record("s"),
        by: Some(ClosedBy::Exited),
        at: now(),
    }]);
    assert_eq!(r.look(&[]), 0);
    assert_eq!(r.listed(), only("s", ClosedBy::Exited));

    // Somebody else removed it, or that line could not be written.
    let mut r = left_over();
    assert_eq!((r.look(&[]), r.look(&[])), (1, 0));
    assert_eq!(r.listed(), only("s", ClosedBy::Exited));
}

#[test]
fn a_session_whose_finish_was_taken_back_is_not_listed() {
    let mut r = Runner::new();
    for id in ["finished", "taken_back", "still_open"] {
        r.finished(id);
    }
    let at = r.record("taken_back").finished_at.unwrap();
    r.records
        .take_finish_back("taken_back", at, |_| ())
        .unwrap();
    r.records.record_close("finished", "explicit");
    r.records.record_close("taken_back", "explicit");
    assert_eq!(r.look(&[]), 1);
    assert_eq!(r.listed(), only("finished", ClosedBy::Person));
}

#[test]
fn a_close_the_runner_made_is_known_long_after_it() {
    let mut r = Runner::new();
    r.finished("s");
    let at = now() - 3 * HOUR;
    r.state.memory.closes.push(Closed {
        claude_session_id: "s".into(),
        at,
        ..Closed::default()
    });
    // Its record was closed hours later, by the poll after a restart.
    r.records.record_close("s", "no-terminal");
    let mut record = r.record("s");
    let closed = record.closed_at.unwrap();
    record.last_seen_at = at;
    assert_eq!(what_ended(&r.state, &record, None), (ClosedBy::Runner, at));
    // It was opened again after that close, and this end is another one.
    record.last_seen_at = at + HOUR;
    assert_eq!(
        what_ended(&r.state, &record, None),
        (ClosedBy::Restart, closed)
    );
}

#[test]
fn many_are_added_in_several_passes_the_newest_first() {
    let mut r = Runner::new();
    let ended = r.many();
    assert_eq!(r.look_at(ended.clone()), PER_PASS);
    let last = format!("s{}", PER_PASS + 2);
    assert_eq!(r.lines()[0].session_key, last);
    assert_eq!(r.lines().last().unwrap().session_key, "s3");
    let more = [(); 2].map(|()| r.look_at(ended.clone()));
    assert_eq!((more, r.lines().len()), ([3, 0], PER_PASS + 3));
}

#[test]
fn many_lines_are_completed_in_several_passes() {
    let mut r = Runner::new();
    let ended = r.many();
    let lines = ended.iter();
    let lines = lines.map(|gone| by_the_window(&gone.claude_session_id, now(), None));
    r.list.apply(&lines.collect::<Vec<_>>()).unwrap();
    let passes = [(); 3].map(|()| r.look_at(ended.clone()));
    assert_eq!(passes, [PER_PASS, 3, 0]);
    assert!(r.lines().iter().all(|line| line.resume_cmd.is_some()));
    // Of a session without a record nothing is kept.
    assert_eq!(r.state.told_the_list.len(), ended.len());
    r.look_at(Vec::new());
    assert!(r.state.told_the_list.is_empty());
}

/// The window does not say how to open a session again that had left its tab, nor
/// what one said last that ran in a worktree.
#[test]
fn a_tab_closed_by_hand_after_its_session_had_left_can_be_opened_again() {
    for (has_finished, known) in [
        (true, None),
        (false, None),
        (true, Some("claude --resume s")),
    ] {
        let mut r = Runner::new();
        r.finished("s");
        if !has_finished {
            let at = r.record("s").finished_at.unwrap();
            r.records.take_finish_back("s", at, |_| ()).unwrap();
        }
        let said = [prompt(1, "go"), answer(1, text("It is done."))];
        write(r.folder.path(), &said);
        r.left_and_closed_by_hand("s", known);
        assert_eq!((r.look(&[]), r.look(&[])), (1, 0));
        let line = r.line();
        assert_eq!(
            line.resume_cmd.as_deref(),
            Some(r#"cd "C:/work" && CLAUDE_CONFIG_DIR="C:/accounts/one" claude --resume s"#)
        );
        assert_eq!(line.last_message.as_deref(), Some("It is done."));
    }
}

/// The runner itself would say that it exited, an hour before.
#[test]
fn who_closed_a_tab_by_hand_and_when_stays_as_the_window_said() {
    let mut r = Runner::new();
    r.finished("s");
    let at = r.left_and_closed_by_hand("s", None);
    assert_eq!(r.look(&[]), 1);
    let line = r.line();
    assert!(line.resume_cmd.is_some());
    assert_eq!(
        (line.closed_by, line.closed_at),
        (Some(ClosedBy::Person), at)
    );
    assert_eq!(line.title, "its name in the window");
}

#[test]
fn what_the_runner_does_not_know_either_is_looked_up_once_and_writes_nothing() {
    let mut r = Runner::new();
    r.finished_in("s", "", "");
    let at = r.left_and_closed_by_hand("s", None);
    let before = r.lines();
    for file in r.files() {
        std::fs::remove_file(file).unwrap();
    }
    assert_eq!((r.look(&[]), r.look(&[])), (1, 0));
    assert_eq!(r.lines(), before);
    assert_eq!(r.files().map(|file| file.exists()), [false, false]);

    // It was opened again elsewhere, and that end is another one.
    r.finished("s");
    r.records.record_close("s", "poll-dead");
    let again = by_the_window("s", at + HOUR, None);
    r.list.apply(&[again]).unwrap();
    assert_eq!((r.look(&[]), r.look(&[])), (1, 0));
    assert!(r.line().resume_cmd.is_some());
}

/// The list opens a session with Claude Code, which has no conversation of
/// another CLI.
#[test]
fn a_session_of_another_cli_is_listed_without_a_way_to_open_it() {
    for (provider, opens) in [("claude", true), ("codex", false)] {
        let mut runner = Runner::new();
        runner.finished("s");
        runner.records.record_close("s", "pty-exit");
        let ended = TerminalSessionRecord {
            provider: provider.into(),
            ..runner.record("s")
        };
        assert_eq!(runner.look_at(vec![ended]), 1);
        let line = runner.line();
        assert_eq!(line.title, "a title");
        assert_eq!(line.resume_cmd.is_some(), opens, "{provider}");
        assert_eq!(line.working_dir.is_some(), opens, "{provider}");
        assert_eq!(line.config_dir.is_some(), opens, "{provider}");
    }
}

/// There is no command line for it, and the window opens it from the two folders.
#[test]
fn a_folder_that_goes_into_no_command_line_is_named() {
    let mut r = Runner::new();
    let folder = r#"C:/a "b""#;
    r.finished_in("s", folder, "C:/accounts/one");
    r.left_and_closed_by_hand("s", None);
    assert_eq!((r.look(&[]), r.look(&[])), (1, 0));
    let line = r.line();
    assert_eq!(line.resume_cmd, None);
    assert_eq!(line.working_dir.as_deref(), Some(folder));
    assert_eq!(line.config_dir.as_deref(), Some("C:/accounts/one"));
}

fn write(account: &Path, lines: &[String]) {
    let folder = account.join("projects").join("p");
    std::fs::create_dir_all(&folder).unwrap();
    std::fs::write(folder.join("s.jsonl"), lines.join("\n") + "\n").unwrap();
}

fn prompt(minute: u32, text: &str) -> String {
    json!({
        "type": "user", "timestamp": format!("2026-12-24T10:{minute:02}:00.000Z"),
        "message": {"role": "user", "content": text},
    })
    .to_string()
}

fn answer(minute: u32, content: serde_json::Value) -> String {
    json!({
        "type": "assistant", "timestamp": format!("2026-12-24T10:{minute:02}:30.000Z"),
        "uuid": format!("answer-{minute}"),
        "message": {"role": "assistant", "content": [content]},
    })
    .to_string()
}

fn text(text: &str) -> serde_json::Value {
    json!({"type": "text", "text": text})
}

#[test]
fn a_line_says_how_to_open_it_again_and_what_it_said_last() {
    let r = Runner::new();
    r.finished("s");
    // The session moved from one account to another and went on there.
    let accounts = [r.folder.path().join("one"), r.folder.path().join("two")];
    write(&accounts[0], &[prompt(1, "go"), answer(1, text("before"))]);
    let call = json!({"type": "tool_use", "id": "t", "name": "Bash", "input": {}});
    write(
        &accounts[1],
        &[
            prompt(2, "go on"),
            answer(2, text("It is done.")),
            answer(3, call),
        ],
    );
    let gone = Gone {
        record: r.record("s"),
        by: Some(ClosedBy::Person),
        at: 7,
    };
    let lines = lines(&accounts, vec![gone]);
    let [SessionOrgOp::RecordClosed {
        session_key,
        title,
        closed_at,
        resume_cmd,
        closed_by,
        last_message,
        working_dir,
        config_dir,
    }] = &lines[..]
    else {
        panic!("{lines:?}");
    };
    assert_eq!((session_key.as_str(), title.as_str()), ("s", "a title"));
    assert_eq!((*closed_at, *closed_by), (7, Some(ClosedBy::Person)));
    assert_eq!(last_message.as_deref(), Some("It is done."));
    let ran = (working_dir.as_deref(), config_dir.as_deref());
    assert_eq!(ran, (Some("C:/work"), Some("C:/accounts/one")));
    assert_eq!(
        resume_cmd.as_deref(),
        Some(r#"cd "C:/work" && CLAUDE_CONFIG_DIR="C:/accounts/one" claude --resume s"#)
    );
}

/// Every tab gets a record with an id for a session, a plain shell too.
#[test]
fn a_tab_in_which_no_session_ever_started_is_not_listed() {
    let r = Runner::new();
    r.finished("s");
    let ended = |id: &str, confirmed_at| Gone {
        record: TerminalSessionRecord {
            claude_session_id: id.into(),
            finished_at: None,
            confirmed_at,
            ..r.record("s")
        },
        by: Some(ClosedBy::Person),
        at: now(),
    };
    let account = r.folder.path();
    let listed = |gone| lines(&[account.into()], vec![gone]).len();
    assert_eq!(listed(ended("a_shell", None)), 0);
    assert_eq!(listed(ended("a_shell", Some(1))), 1);
    // It never reported in, but it left a transcript.
    write(account, &[prompt(1, "go")]);
    assert_eq!(listed(ended("s", None)), 1);
    // An account that cannot be read may hold its transcript.
    let unreadable = PathBuf::from("no\0folder");
    assert_eq!(lines(&[unreadable], vec![ended("a_shell", None)]).len(), 1);
}

#[test]
fn a_last_message_far_back_is_found() {
    let r = Runner::new();
    let long = "x".repeat(DEFAULT_READ_CAP_BYTES as usize + 9);
    write(
        r.folder.path(),
        &[
            prompt(1, "go"),
            answer(1, text("It is done.")),
            prompt(2, &long),
        ],
    );
    let found = activity::find(&[r.folder.path().into()], &["s".to_string()].into());
    let copies = found.of("s").unwrap();
    assert_eq!(last_message(copies).as_deref(), Some("It is done."));
    assert_eq!(last_message(Vec::new()), None);
}
