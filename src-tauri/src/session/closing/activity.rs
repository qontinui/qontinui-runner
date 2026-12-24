//! What a session did last, and what it left running or armed, from its
//! transcript.

use std::collections::{HashMap, HashSet};
use std::io::ErrorKind;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::SystemTime;

use session_lifecycle::closing::{schedule, Ms, Transcript, CLOCK_BAND};

use super::ledger::{self, Ledger};
use crate::agent_worktree::custody::TranscriptCopy;
use crate::mcp::continuation_verdict::background;
use crate::session::transcript_facts::{newest_copy, read_facts, TranscriptFacts, TAIL_DEEP};
use crate::session::transcript_last_turn::{FileStamp, TAIL_WIDE};

/// Every transcript of the sessions asked for.
pub(super) type Found = HashMap<String, Vec<TranscriptCopy>>;

#[derive(Debug, Clone, Default)]
pub(super) struct Activity {
    pub transcript: Transcript,
    /// What still runs in the background.
    pub running: Vec<Running>,
    /// Agents of which nobody can tell whether they still run, and why.
    pub unread: Vec<String>,
    pub ledger: Arc<Ledger>,
    /// The file all of this was read from.
    pub path: PathBuf,
}

/// Something of the session that still runs in the background.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Running {
    /// Claude Code's id of the task; `agent:<id>` for an agent.
    pub id: String,
    /// In the words of the call that started it, where they are known.
    pub what: String,
    pub kind: Kind,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Kind {
    Command,
    Monitor,
    Agent,
}

impl Activity {
    /// Is an agent of the session at work, in its turn or beside it?
    pub fn has_an_agent(&self) -> bool {
        let beside = || self.running.iter().any(|r| r.kind == Kind::Agent);
        !self.ledger.agents_in_turn().is_empty() || beside()
    }

    /// What still runs, and what might, in words.
    pub fn in_words(&self) -> impl Iterator<Item = String> + '_ {
        let running = self.running.iter().map(|r| match r.what.as_str() {
            "" => r.id.clone(),
            what => what.to_string(),
        });
        running.chain(self.unread.iter().cloned())
    }
}

/// Every copy of the transcripts of `wanted`, in one walk over all accounts: a
/// session that moved to another account has one under each, and only the
/// newest is right. Reads the disk: not on the async executor.
///
/// A folder that cannot be listed could hide the newest copy, so it is an error
/// for all of them.
pub(super) fn find(accounts: &[PathBuf], wanted: &HashSet<String>) -> Result<Found, String> {
    let mut found = Found::new();
    for account in accounts {
        for project in listed(&account.join("projects"))? {
            for file in listed(&project)? {
                let name = file
                    .file_name()
                    .and_then(|n| n.to_str())
                    .unwrap_or_default();
                let Some(id) = name
                    .strip_suffix(".jsonl")
                    .filter(|id| wanted.contains(*id))
                else {
                    continue;
                };
                // Asked of the file itself: a folder's listing tells the size of
                // a file that is being written too late on Windows.
                let Ok(meta) = std::fs::metadata(&file) else {
                    continue;
                };
                found
                    .entry(id.to_string())
                    .or_default()
                    .push(TranscriptCopy {
                        config_dir: account.clone(),
                        path: file,
                        stamp: Some(FileStamp::of(&meta)),
                    });
            }
        }
    }
    Ok(found)
}

/// What is in `folder`; nothing when it is not a folder.
fn listed(folder: &PathBuf) -> Result<Vec<PathBuf>, String> {
    let failed = |e: std::io::Error| format!("{} could not be listed: {e}", folder.display());
    let entries = match std::fs::read_dir(folder) {
        Ok(entries) => entries,
        Err(e) if matches!(e.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory) => {
            return Ok(Vec::new())
        }
        Err(e) => return Err(failed(e)),
    };
    entries.map(|e| Ok(e.map_err(failed)?.path())).collect()
}

/// Read the newest of `copies`, all of one session. `finished`: the reading has
/// to show whether anything happened after that time. `process_started`: when
/// the `claude` in the tab began; what an earlier one started died with it.
/// Reads the disk: not on the async executor.
pub(super) fn read(
    copies: Vec<TranscriptCopy>,
    finished: Option<Ms>,
    process_started: Option<Ms>,
    now: Ms,
) -> Result<Activity, String> {
    let copy = newest_copy(copies)?.ok_or("its transcript was not found")?;
    let path = copy.path.as_path();
    let read = |window| {
        read_facts(path, copy.stamp, window)
            .ok_or_else(|| format!("{} could not be read", path.display()))
    };
    // Enough when it reaches back to the finish, or shows a turn after it.
    let enough = |facts: &TranscriptFacts| {
        finished.is_none_or(|at| {
            facts.reaches(at, CLOCK_BAND)
                || facts
                    .last_turn_open_ms
                    .is_some_and(|opened| opened > at + CLOCK_BAND)
        })
    };
    let mut facts = read(TAIL_WIDE)?;
    if !enough(&facts) {
        facts = read(TAIL_DEEP)?;
    }
    if !enough(&facts) {
        return Err(format!(
            "{} does not reach back to the finish",
            path.display()
        ));
    }

    let ledger = ledger::read(path)?;
    let tasks = ledger.running(process_started, now).into_iter();
    let mut running: Vec<Running> = tasks
        .map(|task| Running {
            id: task.id.clone(),
            what: task.what.clone(),
            kind: if task.monitor {
                Kind::Monitor
            } else {
                Kind::Command
            },
        })
        .collect();
    let (mut agents, mut unread) = (Vec::new(), Vec::new());
    background::running_subagents(path, SystemTime::now(), &mut agents, &mut unread);
    for (id, age) in agents {
        let launched = now - Ms::try_from(age.as_millis()).unwrap_or(Ms::MAX);
        if process_started.is_none_or(|start| launched >= start) {
            running.push(Running {
                id,
                what: String::new(),
                kind: Kind::Agent,
            });
        }
    }
    Ok(Activity {
        transcript: Transcript {
            last_turn_opened: facts.last_turn_open_ms,
            last_work: facts.last_asst_ms,
            turn_ended: facts.turn_ended,
            background_open: !running.is_empty() || !unread.is_empty(),
            schedule: schedule::ahead(ledger.seen(), process_started),
        },
        running,
        unread,
        ledger,
        path: copy.path,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use session_lifecycle::closing::HOUR;
    use std::path::Path;

    const PROMPT: &str = r#"{"type":"user","timestamp":"2026-12-24T10:00:00.000Z","message":{"role":"user","content":"go"}}"#;
    const ANSWER: &str = r#"{"type":"assistant","timestamp":"2026-12-24T10:01:00.000Z","message":{"role":"assistant","content":[{"type":"text","text":"done"}]}}"#;
    const ENDED: &str =
        r#"{"type":"system","subtype":"turn_duration","timestamp":"2026-12-24T10:01:01.000Z"}"#;
    const LAUNCH: &str = r#"{"type":"assistant","timestamp":"2026-12-24T10:00:10.000Z","message":{"role":"assistant","content":[{"type":"tool_use","id":"t1","name":"Bash","input":{"command":"npm run dev","run_in_background":true}}]}}"#;
    const LAUNCHED: &str = r#"{"type":"user","timestamp":"2026-12-24T10:00:11.000Z","toolUseResult":{"backgroundTaskId":"b1"},"message":{"role":"user","content":[{"type":"tool_result","tool_use_id":"t1","content":"ok"}]}}"#;

    /// 2026-12-24T10:02:00Z
    const FINISHED: Ms = 1_798_106_520_000;

    fn write(account: &Path, project: &str, id: &str, lines: &[&str]) -> PathBuf {
        let folder = account.join("projects").join(project);
        std::fs::create_dir_all(&folder).unwrap();
        let path = folder.join(format!("{id}.jsonl"));
        std::fs::write(&path, lines.join("\n") + "\n").unwrap();
        path
    }

    fn wanted(ids: &[&str]) -> HashSet<String> {
        ids.iter().map(|id| (*id).to_string()).collect()
    }

    fn words(activity: &Activity) -> Vec<String> {
        activity.in_words().collect()
    }

    fn read_one(account: &Path, started: Option<Ms>) -> Activity {
        let found = find(&[account.into()], &wanted(&["s"])).unwrap();
        read(found["s"].clone(), Some(FINISHED), started, FINISHED + HOUR).unwrap()
    }

    #[test]
    fn copies_are_found_under_every_account() {
        let root = tempfile::tempdir().unwrap();
        let (one, two) = (root.path().join("one"), root.path().join("two"));
        write(&one, "p", "s", &[PROMPT]);
        write(&two, "q", "s", &[PROMPT, ANSWER]);
        write(&two, "q", "other", &[PROMPT]);
        // Beside the project folders, and an account without any.
        std::fs::write(two.join("projects").join("note.txt"), "x").unwrap();
        let accounts = [one, two, root.path().join("none")];
        let found = find(&accounts, &wanted(&["s", "not_there"])).unwrap();
        assert_eq!(found.len(), 1);
        assert_eq!(found["s"].len(), 2);
    }

    #[test]
    fn an_ended_turn_with_nothing_left() {
        let root = tempfile::tempdir().unwrap();
        write(root.path(), "p", "s", &[PROMPT, ANSWER, ENDED]);
        let activity = read_one(root.path(), None);
        assert!(activity.transcript.turn_ended);
        assert!(!activity.transcript.background_open);
        assert_eq!(words(&activity), Vec::<String>::new());
        assert!(!activity.has_an_agent());
        let opened = activity.transcript.last_turn_opened.unwrap();
        assert!(opened < FINISHED && activity.transcript.last_work.unwrap() > opened);
    }

    #[test]
    fn a_command_and_an_agent_left_running() {
        let root = tempfile::tempdir().unwrap();
        let path = write(
            root.path(),
            "p",
            "s",
            &[PROMPT, LAUNCH, LAUNCHED, ANSWER, ENDED],
        );
        let agents = path.with_file_name("s").join("subagents");
        std::fs::create_dir_all(&agents).unwrap();
        let meta = r#"{"requestShape":"background"}"#;
        std::fs::write(agents.join("agent-a1.meta.json"), meta).unwrap();
        let activity = read_one(root.path(), None);
        assert!(activity.transcript.background_open);
        assert_eq!(words(&activity), ["npm run dev", "agent:a1"]);
        let kinds: Vec<Kind> = activity.running.iter().map(|r| r.kind).collect();
        assert_eq!(kinds, [Kind::Command, Kind::Agent]);
        assert!(activity.has_an_agent());
        // A `claude` that began later has neither.
        let later = Some(FINISHED + 1000 * HOUR);
        assert_eq!(read_one(root.path(), later).running, []);

        // An agent whose record cannot be read counts, but is told apart.
        std::fs::write(agents.join("agent-a1.meta.json"), "{").unwrap();
        let activity = read_one(root.path(), None);
        assert_eq!((activity.running.len(), activity.unread.len()), (1, 1));
        assert!(activity.transcript.background_open);
    }

    #[test]
    fn no_transcript_is_an_error() {
        assert!(read(Vec::new(), None, None, FINISHED).is_err());
    }
}
