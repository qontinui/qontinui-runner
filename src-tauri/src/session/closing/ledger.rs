//! What one session started, armed and edited, from its transcript.
//!
//! A command can have been started at any time in a session, so the file is
//! read once from its beginning, and after that only what was added. Most lines
//! say nothing here; a search for a few words picks out the rest before any of
//! them is parsed.
//!
//! **How a background command ends in a transcript**: with a `<task-notification>` that carries a `<status>`, or with the
//! result of the `TaskStop` that ended it, which writes no notification. A
//! monitor's notification without a status is one of its events, not its end.

use std::borrow::Cow;
use std::collections::{BTreeMap, HashMap, VecDeque};
use std::io::{BufRead, BufReader, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, Mutex, PoisonError};
use std::time::Instant;

use regex::bytes::Regex;
use serde_json::Value;

use session_lifecycle::closing::schedule::Seen;
use session_lifecycle::closing::{Ms, MINUTE};

/// A line without one of these holds nothing for the ledger.
static WORDS: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(concat!(
        r#""name":"(?:Bash|PowerShell|Monitor|Agent|Task|CronDelete|Edit|Write|MultiEdit|NotebookEdit)""#,
        r#"|backgroundTaskId|<task-notification>|session_cron_carry"#,
        r#"|"task_id":|"persistent":|"scheduledFor":|"nextFireAt":"#,
    ))
    .expect("a constant pattern")
});

/// How many tool calls are remembered until their result comes. A result names
/// only the id of its call.
const CALLS: usize = 64;
/// How long a description may get.
const WHAT: usize = 100;
/// How many transcripts are remembered. Each pass reads that of every finished
/// tab, and there can be some hundreds. With one more than this it would read all
/// of them from their beginning, every time.
const KEPT: usize = 1024;

/// A command or a monitor in the background.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Task {
    pub id: String,
    pub monitor: bool,
    /// When it was started. `None` when its record holds no time.
    pub at: Option<Ms>,
    /// A monitor that is not persistent ends by itself at this time.
    pub until: Option<Ms>,
    /// What it does, in the words of the call, shortened.
    pub what: String,
}

/// A tool call by its id, and what it is for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Call {
    pub id: String,
    pub what: String,
    /// When it was made. `None` when its record holds no time.
    pub at: Option<Ms>,
}

/// Everything read from one transcript up to now.
#[derive(Debug, Clone, Default)]
pub struct Ledger {
    /// Started, and no end seen.
    tasks: Vec<Task>,
    /// Agent calls whose result has not come.
    agent_calls: Vec<Call>,
    seen: Vec<Seen>,
    /// The files its own edit tools wrote, with the time of the last edit.
    edits: BTreeMap<String, Ms>,
    /// It is a subagent's: there, every record is one of a side chain.
    of_a_subagent: bool,
    calls: VecDeque<Call>,
    /// The time of the last record that was read.
    last: Option<Ms>,
    /// Damaged lines that would have said something here: their time, or else
    /// that of the record before.
    damaged: Vec<Option<Ms>>,
}

/// Of the `claude` that runs now, as far as anybody can tell. What an earlier one
/// started has died with it.
fn of_this_process(at: Option<Ms>, process_started: Option<Ms>) -> bool {
    !matches!((at, process_started), (Some(at), Some(start)) if at < start)
}

impl Ledger {
    /// What runs in the background now. What an earlier `claude` of this session
    /// started has died with it, and a monitor past its time is over.
    pub fn running(&self, process_started: Option<Ms>, now: Ms) -> Vec<&Task> {
        let in_time = |t: &Task| t.until.is_none_or(|until| now < until + MINUTE);
        self.tasks
            .iter()
            .filter(|t| of_this_process(t.at, process_started) && in_time(t))
            .collect()
    }

    /// Agents the session waits for in its turn. Not those of an earlier
    /// `claude`: their results never come.
    pub fn agents_in_turn(&self, process_started: Option<Ms>) -> Vec<Call> {
        let calls = self.agent_calls.iter();
        let calls = calls.filter(|call| of_this_process(call.at, process_started));
        calls.cloned().collect()
    }

    /// How many lines could not be read that may have started or ended something.
    pub fn damaged(&self, process_started: Option<Ms>) -> usize {
        let damaged = self.damaged.iter();
        damaged
            .filter(|at| of_this_process(**at, process_started))
            .count()
    }

    /// What was armed and disarmed, in order.
    pub fn seen(&self) -> &[Seen] {
        &self.seen
    }

    pub fn edits(&self) -> &BTreeMap<String, Ms> {
        &self.edits
    }

    fn line(&mut self, line: &[u8]) {
        let waits = |call: &Call| memmem(line, call.id.as_bytes());
        if !WORDS.is_match(line) && !self.agent_calls.iter().any(waits) {
            return;
        }
        // Mostly one that Claude Code was still writing when it was stopped. That
        // belongs to an earlier process and is left out by its time.
        let Ok(record) = serde_json::from_slice::<Value>(line) else {
            self.damaged.push(time_in(line).or(self.last));
            return;
        };
        if record["isSidechain"] == true && !self.of_a_subagent {
            return;
        }
        let at = time_of(&record);
        self.last = at.or(self.last);
        match record["type"].as_str() {
            Some("assistant") => self.calls_in(&record, at),
            Some("user") => {
                self.results_in(&record, at);
                self.ends_in(record["message"]["content"].as_str());
            }
            Some("queue-operation") => self.ends_in(record["content"].as_str()),
            Some("attachment") => {
                let attachment = &record["attachment"];
                self.ends_in(attachment["prompt"].as_str());
                if attachment["type"] == "session_cron_carry" {
                    self.written_down(attachment, at);
                }
            }
            _ => {}
        }
    }

    fn calls_in(&mut self, record: &Value, at: Option<Ms>) {
        for block in blocks(record).filter(|b| b["type"] == "tool_use") {
            let input = &block["input"];
            let id = block["id"].as_str().unwrap_or_default().to_string();
            match block["name"].as_str().unwrap_or_default() {
                "Bash" | "PowerShell" | "Monitor" => {
                    let what = what_for(input);
                    if self.calls.len() == CALLS {
                        self.calls.pop_front();
                    }
                    self.calls.push_back(Call { id, what, at });
                }
                "Agent" | "Task" => {
                    let what = what_for(input);
                    self.agent_calls.push(Call { id, what, at });
                }
                // Deleting a job that is not there fails and changes nothing, so
                // the call says as much as its result.
                "CronDelete" => {
                    if let Some(id) = input["id"].as_str() {
                        self.seen.push(Seen::JobGone { id: id.into() });
                    }
                }
                "Edit" | "Write" | "MultiEdit" | "NotebookEdit" => {
                    let path = input["file_path"]
                        .as_str()
                        .or(input["notebook_path"].as_str());
                    if let (Some(path), Some(at)) = (path, at) {
                        self.edits.insert(path.into(), at);
                    }
                }
                _ => {}
            }
        }
    }

    fn results_in(&mut self, record: &Value, at: Option<Ms>) {
        let call = blocks(record).find_map(|b| b["tool_use_id"].as_str());
        if let Some(call) = call {
            self.agent_calls.retain(|c| c.id != call);
        }
        let result = &record["toolUseResult"];
        let what = || {
            let made = self.calls.iter().find(|c| Some(c.id.as_str()) == call);
            made.map(|c| c.what.clone()).unwrap_or_default()
        };
        if let Some(id) = result["backgroundTaskId"].as_str() {
            let task = Task {
                id: id.into(),
                monitor: false,
                at,
                until: None,
                what: what(),
            };
            self.started(task);
        } else if let (Some(id), Some(persistent)) =
            (result["taskId"].as_str(), result["persistent"].as_bool())
        {
            let length = result["timeoutMs"].as_i64().filter(|_| !persistent);
            let task = Task {
                id: id.into(),
                monitor: true,
                at,
                until: at.zip(length).map(|(at, length)| at + length),
                what: what(),
            };
            self.started(task);
        } else if let Some(id) = result["task_id"].as_str() {
            // `TaskStop`. Reading a task's output names it differently.
            self.ended(id);
        } else if let Some(due) = result["scheduledFor"].as_i64() {
            self.seen.push(if result["stopped"] == true || due <= 0 {
                Seen::NoWakeUp
            } else {
                Seen::WakeUp {
                    at: at.unwrap_or(due),
                    due,
                }
            });
        } else if let (Some(id), Some(next)) =
            (result["id"].as_str(), result["nextFireAt"].as_f64())
        {
            self.seen.push(Seen::Job {
                at: at.unwrap_or(next as Ms),
                id: id.into(),
                repeating: result["recurring"] != false,
                durable: result["durable"] == true,
                due: Some(next as Ms),
            });
        }
    }

    /// The list of armed jobs Claude Code writes when it takes a session up
    /// again. A job in it carries no time of its next run; that of one that runs
    /// once is known from when it was armed.
    fn written_down(&mut self, list: &Value, at: Option<Ms>) {
        let Some(at) = at else { return };
        self.seen.push(Seen::Anew);
        if let Some(due) = list["wakeup"]["scheduledFor"].as_i64() {
            self.seen.push(Seen::WakeUp { at, due });
        }
        for job in list["tasks"].as_array().into_iter().flatten() {
            if let Some(id) = job["id"].as_str() {
                let repeating = job["recurring"] != false;
                let due = self.time_of_job(id).filter(|_| !repeating);
                self.seen.push(Seen::Job {
                    at,
                    id: id.into(),
                    repeating,
                    durable: false,
                    due,
                });
            }
        }
    }

    fn time_of_job(&self, job: &str) -> Option<Ms> {
        self.seen.iter().rev().find_map(|seen| match seen {
            Seen::Job { id, due, .. } if id == job => *due,
            _ => None,
        })
    }

    fn started(&mut self, task: Task) {
        self.ended(&task.id);
        self.tasks.push(task);
    }

    fn ended(&mut self, id: &str) {
        self.tasks.retain(|t| t.id != id);
    }

    /// `text` counts only when it is a notification, never when it quotes one.
    fn ends_in(&mut self, text: Option<&str>) {
        let Some(notification) =
            text.and_then(|t| t.trim_start().strip_prefix("<task-notification>"))
        else {
            return;
        };
        if let (Some(id), Some(_)) = (tag(notification, "task-id"), tag(notification, "status")) {
            self.ended(id);
        }
    }
}

/// The ledger of `path`, read on from where the last reading stopped. Reads a
/// file: not on the async executor.
pub fn read(path: &Path) -> Result<Arc<Ledger>, String> {
    static READ: LazyLock<Mutex<HashMap<PathBuf, (u64, Arc<Ledger>)>>> =
        LazyLock::new(Mutex::default);
    let kept = || READ.lock().unwrap_or_else(PoisonError::into_inner);

    // Taken out while it is read: two readers at once cost a second reading,
    // and neither waits for the other.
    let before = kept().remove(path);
    let (read_to, ledger) =
        read_on(path, before).map_err(|e| format!("{}: {e}", path.display()))?;
    let ledger = Arc::new(ledger);
    let mut kept = kept();
    if kept.len() >= KEPT {
        kept.clear();
    }
    kept.insert(path.into(), (read_to, Arc::clone(&ledger)));
    Ok(ledger)
}

/// The ledger of a subagent's transcript, which is not kept, as far as there is
/// time until `until`. Reads a file: not on the async executor.
pub fn of_subagent(path: &Path, until: Instant) -> Result<Ledger, String> {
    let empty = Ledger {
        of_a_subagent: true,
        ..Ledger::default()
    };
    let is_late = |_: &[u8]| Instant::now() >= until;
    let read = read_lines(path, Some((0, Arc::new(empty))), is_late);
    read.map(|(_, ledger)| ledger)
        .map_err(|e| format!("{}: {e}", path.display()))
}

/// The ledger of `path` as it was at `at`, and how many bytes the file had then:
/// what stands behind the first record that is later was written later too. This
/// one is not kept, and most of the time goes into the dates, which every line
/// is asked for. Reads a file: not on the async executor.
pub fn read_until(path: &Path, at: Ms) -> Result<(u64, Ledger), String> {
    let later = |line: &[u8]| written_at(line).is_some_and(|written| written > at);
    read_lines(path, None, later).map_err(|e| format!("{}: {e}", path.display()))
}

fn read_on(path: &Path, before: Option<(u64, Arc<Ledger>)>) -> std::io::Result<(u64, Ledger)> {
    read_lines(path, before, |_| false)
}

/// Reads whole lines only: the last one may still be in the writing. Ends before
/// the first line that `is_over` holds for.
fn read_lines(
    path: &Path,
    before: Option<(u64, Arc<Ledger>)>,
    is_over: impl Fn(&[u8]) -> bool,
) -> std::io::Result<(u64, Ledger)> {
    let mut file = std::fs::File::open(path)?;
    let (mut read_to, mut ledger) = match before {
        // Shorter than before: another file under the same name.
        Some((read_to, ledger)) if file.metadata()?.len() >= read_to => {
            (read_to, Arc::unwrap_or_clone(ledger))
        }
        _ => (0, Ledger::default()),
    };
    file.seek(SeekFrom::Start(read_to))?;
    let mut lines = BufReader::with_capacity(1 << 20, file);
    let mut line = Vec::new();
    loop {
        line.clear();
        let length = lines.read_until(b'\n', &mut line)?;
        if line.last() != Some(&b'\n') || is_over(&line) {
            return Ok((read_to, ledger));
        }
        read_to += length as u64;
        ledger.line(&line);
    }
}

fn blocks(record: &Value) -> impl Iterator<Item = &Value> {
    let content = record["message"]["content"].as_array();
    content.into_iter().flatten()
}

fn time_of(record: &Value) -> Option<Ms> {
    super::in_ms(record["timestamp"].as_str()?)
}

/// The time in a line that is not JSON.
fn time_in(line: &[u8]) -> Option<Ms> {
    static TIME: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r#""timestamp":"([0-9TZ:.+-]{10,40})""#).expect("a constant pattern")
    });
    let last = TIME.captures_iter(line).last()?;
    super::in_ms(std::str::from_utf8(last.get(1)?.as_bytes()).ok()?)
}

/// The time of a record, without reading the rest of it into memory.
fn written_at(line: &[u8]) -> Option<Ms> {
    #[derive(serde::Deserialize)]
    struct Dated<'a> {
        #[serde(borrow)]
        timestamp: Cow<'a, str>,
    }
    let dated: Dated = serde_json::from_slice(line).ok()?;
    super::in_ms(&dated.timestamp)
}

fn tag<'a>(text: &'a str, name: &str) -> Option<&'a str> {
    let (_, after) = text.split_once(&format!("<{name}>"))?;
    let (value, _) = after.split_once(&format!("</{name}>"))?;
    Some(value.trim()).filter(|v| !v.is_empty())
}

/// What a call is for: its description, or else the program its command begins
/// with. Never more of a command, and nothing of a prompt: a password may stand
/// there, and this goes into the runner's log and files.
fn what_for(input: &Value) -> String {
    let described = input["description"].as_str().unwrap_or_default().trim();
    let command = input["command"].as_str().unwrap_or_default();
    let program = command.split_whitespace().next();
    let program = program.filter(|word| !word.contains('='));
    let text = described.lines().next().or(program).unwrap_or_default();
    text.chars().take(WHAT).collect()
}

fn memmem(text: &[u8], word: &[u8]) -> bool {
    !word.is_empty() && text.windows(word.len()).any(|w| w == word)
}

#[cfg(test)]
#[path = "ledger_tests.rs"]
mod tests;
