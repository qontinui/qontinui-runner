//! What a session did last, and what it left running or armed, from its
//! transcript.

use std::collections::{HashMap, HashSet};
use std::io::ErrorKind;
use std::path::PathBuf;
use std::sync::{Arc, LazyLock, Mutex, PoisonError};
use std::time::{Duration, Instant, SystemTime};

use session_lifecycle::closing::{schedule, Ms, Transcript, CLOCK_BAND};
use tokio::sync::Semaphore;

use super::ledger::{self, Call, Ledger};
use super::within::within;
use crate::agent_worktree::custody::TranscriptCopy;
use crate::mcp::continuation_verdict::background;
use crate::session::transcript_facts::{newest_copy, read_facts, TranscriptFacts, TAIL_DEEP};
use crate::session::transcript_last_turn::{FileStamp, TAIL_WIDE};
use crate::terminal::transcript::find_transcript_config_dirs;
use qontinui_runner_lib::cli_profile::claude::PROFILE as CLAUDE;

/// How long the walk over all accounts may take. It takes two or three seconds
/// here.
const WALK: Duration = Duration::from_secs(20);
/// How long the places a walk found the transcripts at are used again.
const SAME_PLACES: Duration = Duration::from_secs(60);

/// The transcripts of the sessions asked for.
#[derive(Debug, Clone, Default)]
pub(super) struct Found {
    copies: HashMap<String, Vec<TranscriptCopy>>,
    /// Why a folder could not be listed.
    unlisted: Option<String>,
    /// The sessions with a copy that is there and could not be asked for its age,
    /// and why. It may be the newest one.
    unasked: HashMap<String, String>,
}

impl Found {
    /// Nothing could be looked at.
    pub fn unread(why: String) -> Self {
        Found {
            unlisted: Some(why),
            ..Found::default()
        }
    }

    /// Every copy of the transcript of `id`; none when there is no file. An error
    /// when none was found and a folder could not be listed: it may be there. One
    /// that was found counts, so that one bad folder does not keep every tab of
    /// the computer open. But a copy of its own that could not be asked keeps this
    /// session from being judged by an older one.
    pub fn of(&self, id: &str) -> Result<Vec<TranscriptCopy>, String> {
        if let Some(why) = self.unasked.get(id) {
            return Err(why.clone());
        }
        match (self.copies.get(id), &self.unlisted) {
            (Some(copies), _) => Ok(copies.clone()),
            (None, Some(why)) => Err(why.clone()),
            (None, None) => Ok(Vec::new()),
        }
    }
}

/// Where the transcripts were found lately, by session.
#[derive(Debug, Default)]
struct Places(HashMap<String, (Instant, Vec<TranscriptCopy>)>);

impl Places {
    fn note(&mut self, found: &Found, at: Instant) {
        // What an earlier walk found does not stand in for a copy that this one
        // could not ask either.
        self.0
            .retain(|id, (at, _)| at.elapsed() < SAME_PLACES && !found.unasked.contains_key(id));
        let copies = found.copies.iter();
        let copies = copies.filter(|(id, _)| !found.unasked.contains_key(*id));
        let copies = copies.map(|(id, copies)| (id.clone(), (at, copies.clone())));
        self.0.extend(copies);
    }

    /// The files of `wanted` as they are now, when all are known and still there.
    fn again(&self, wanted: &HashSet<String>) -> Option<Found> {
        let mut again = Found::default();
        for id in wanted {
            let (_, copies) = self
                .0
                .get(id)
                .filter(|(at, _)| at.elapsed() < SAME_PLACES)?;
            let copies = copies.iter().map(|copy| {
                let meta = std::fs::metadata(&copy.path).ok()?;
                Some(TranscriptCopy {
                    stamp: Some(FileStamp::of(&meta)),
                    ..copy.clone()
                })
            });
            let copies = copies.collect::<Option<_>>()?;
            again.copies.insert(id.clone(), copies);
        }
        Some(again)
    }
}

#[derive(Debug, Clone, Default)]
pub(super) struct Activity {
    pub transcript: Transcript,
    /// What still runs in the background.
    pub running: Vec<Running>,
    /// What may still run although nobody can tell, and why.
    pub unread: Vec<String>,
    /// Agents the session waits for in its turn.
    pub agents_in_turn: Vec<Call>,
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
        !self.agents_in_turn.is_empty() || beside()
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

/// The transcripts of `wanted`, under all accounts of this computer. `soon`: for
/// one tab right after a pass has looked for all of them. Then they are asked for
/// where they were a moment ago, without another walk.
pub(super) async fn look_up(wanted: HashSet<String>, soon: bool) -> Found {
    // Two walks may hang before nobody looks any more.
    static LINE: Semaphore = Semaphore::const_new(2);
    static PLACES: LazyLock<Mutex<Places>> = LazyLock::new(Mutex::default);
    let places = || PLACES.lock().unwrap_or_else(PoisonError::into_inner);
    let found = within(WALK, &LINE, move || {
        let again = soon.then(|| places().again(&wanted)).flatten();
        again.unwrap_or_else(|| {
            let began = Instant::now();
            let found = find(&find_transcript_config_dirs(&CLAUDE), &wanted);
            places().note(&found, began);
            found
        })
    });
    let unread = |why| Found::unread(format!("the folders with the transcripts: {why}"));
    found.await.unwrap_or_else(unread)
}

/// Every copy of the transcripts of `wanted`, in one walk over all accounts: a
/// session that moved to another account has one under each, and only the
/// newest is right. Reads the disk: not on the async executor.
pub(super) fn find(accounts: &[PathBuf], wanted: &HashSet<String>) -> Found {
    let mut found = Found::default();
    for account in accounts {
        for project in found.list(&account.join("projects")) {
            for file in found.list(&project) {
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
                let meta = match std::fs::metadata(&file) {
                    Ok(meta) => meta,
                    // Gone since the folder was listed.
                    Err(e) if e.kind() == ErrorKind::NotFound => continue,
                    Err(e) => {
                        let why = format!("{} could not be read: {e}", file.display());
                        found.unasked.insert(id.to_string(), why);
                        continue;
                    }
                };
                found
                    .copies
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
    found
}

impl Found {
    fn list(&mut self, folder: &PathBuf) -> Vec<PathBuf> {
        listed(folder).unwrap_or_else(|why| {
            self.unlisted.get_or_insert(why);
            Vec::new()
        })
    }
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
    match ledger.damaged(process_started) {
        0 => {}
        1 => unread.push("a line of its transcript is damaged".into()),
        n => unread.push(format!("{n} lines of its transcript are damaged")),
    }
    Ok(Activity {
        agents_in_turn: ledger.agents_in_turn(process_started),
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
        let copies = find(&[account.into()], &wanted(&["s"])).of("s").unwrap();
        read(copies, Some(FINISHED), started, FINISHED + HOUR).unwrap()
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
        let found = find(&accounts, &wanted(&["s", "not_there"]));
        assert_eq!(found.of("s").unwrap().len(), 2);
        assert_eq!(found.of("not_there"), Ok(vec![]));
    }

    #[test]
    fn a_folder_that_cannot_be_listed_matters_only_to_those_not_found() {
        let root = tempfile::tempdir().unwrap();
        write(root.path(), "p", "s", &[PROMPT]);
        let mut found = find(&[root.path().into()], &wanted(&["s", "t"]));
        found.unlisted = Some("one could not be listed".into());
        assert_eq!(found.of("s").unwrap().len(), 1);
        assert_eq!(found.of("t"), Err("one could not be listed".into()));
        assert!(Found::unread("too slow".into()).of("s").is_err());
    }

    /// A session that moved to another account has its later turns in the copy
    /// there. When that copy cannot be asked, the older one proves nothing.
    #[cfg(unix)]
    #[test]
    fn an_older_copy_does_not_stand_in_for_one_that_could_not_be_asked() {
        let root = tempfile::tempdir().unwrap();
        let (one, two) = (root.path().join("one"), root.path().join("two"));
        write(&one, "p", "s", &[PROMPT, ANSWER, ENDED]);
        write(&one, "p", "other", &[PROMPT]);
        let accounts = [one, two.clone()];
        let mut places = Places::default();
        let before = find(&accounts, &wanted(&["s", "other"]));
        places.note(&before, Instant::now());
        assert!(places.again(&wanted(&["s"])).is_some());

        let copy = write(&two, "p", "s", &[PROMPT]);
        std::fs::remove_file(&copy).unwrap();
        // A link to itself: the folder names it, and asking it fails.
        std::os::unix::fs::symlink(&copy, &copy).unwrap();
        let found = find(&accounts, &wanted(&["s", "other"]));
        assert!(found.of("s").unwrap_err().contains("could not be read"));
        assert_eq!(found.of("other").unwrap().len(), 1);
        // Nor is the older one remembered as the place to look at.
        places.note(&found, Instant::now());
        assert!(places.again(&wanted(&["s"])).is_none());
    }

    #[test]
    fn a_file_is_asked_again_where_it_was() {
        let root = tempfile::tempdir().unwrap();
        let path = write(root.path(), "p", "s", &[PROMPT]);
        let found = find(&[root.path().into()], &wanted(&["s"]));
        write(root.path(), "p", "s", &[PROMPT, ANSWER]);
        let mut places = Places::default();
        places.note(&found, Instant::now());
        let again = places.again(&wanted(&["s"])).unwrap();
        // As it is now, not as it was.
        assert_eq!(
            again.of("s"),
            find(&[root.path().into()], &wanted(&["s"])).of("s")
        );
        assert_ne!(again.of("s"), found.of("s"));
        // One nobody looked for, and one that has gone, need a walk.
        assert!(places.again(&wanted(&["s", "t"])).is_none());
        std::fs::remove_file(path).unwrap();
        assert!(places.again(&wanted(&["s"])).is_none());
    }

    /// A session that is compacted, or opened again, says nothing new by that: its
    /// finish stands.
    #[test]
    fn a_compacted_or_restored_session_keeps_its_finish() {
        const SUMMARY: &str = r#"{"type":"user","timestamp":"2026-12-24T10:30:00.000Z","isCompactSummary":true,"message":{"role":"user","content":"This session is being continued from a previous conversation."}}"#;
        const BOUNDARY: &str = r#"{"type":"system","subtype":"compact_boundary","timestamp":"2026-12-24T10:30:00.000Z"}"#;
        const CARRIED: &str = r#"{"type":"attachment","timestamp":"2026-12-24T10:30:00.000Z","attachment":{"type":"session_cron_carry","tasks":[],"wakeup":null}}"#;
        const GO_ON: &str = r#"{"type":"user","timestamp":"2026-12-24T10:30:00.000Z","message":{"role":"user","content":"go on"}}"#;
        for (later, stands) in [
            (&[BOUNDARY, SUMMARY][..], true),
            (&[CARRIED], true),
            (&[GO_ON], false),
        ] {
            let root = tempfile::tempdir().unwrap();
            let lines = [&[PROMPT, ANSWER, ENDED], later].concat();
            write(root.path(), "p", "s", &lines);
            let read = read_one(root.path(), None).transcript;
            let turn_after = read.last_turn_opened.unwrap() > FINISHED;
            assert_eq!(!turn_after, stands, "{later:?}");
            assert_eq!(read.turn_ended, stands, "{later:?}");
            assert!(read.last_work.unwrap() < FINISHED);
        }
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
        assert_eq!(words(&activity), ["npm", "agent:a1"]);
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

    /// A session with an unfinished background agent, whose meta is an hour old,
    /// moved to another account by the migration's own carry. Returns the moved
    /// transcript and the agent's meta beside it.
    fn moved_with_an_unfinished_agent(root: &std::path::Path) -> (PathBuf, PathBuf) {
        const WD: &str = "/home/u/proj";
        const SID: &str = "4b106ec9-00d5-4b4a-842f-f180183fc288";
        let (from, to) = (root.join("from"), root.join("to"));
        let path = crate::terminal::transcript::session_transcript_path(&from, WD, SID);
        let project = path.parent().unwrap().file_name().unwrap();
        write(
            &from,
            project.to_str().unwrap(),
            SID,
            &[PROMPT, ANSWER, ENDED],
        );
        let agents = path.with_file_name(SID).join("subagents");
        std::fs::create_dir_all(&agents).unwrap();
        std::fs::write(agents.join("agent-a1.jsonl"), "{}\n").unwrap();
        let meta = agents.join("agent-a1.meta.json");
        std::fs::write(&meta, r#"{"requestShape":"background"}"#).unwrap();
        let launched = SystemTime::now() - Duration::from_secs(3600);
        filetime::set_file_mtime(&meta, launched.into()).unwrap();

        let (from, to) = (from.to_str().unwrap(), to.to_str().unwrap());
        let carried =
            crate::terminal::session_carry::copy_transcript_for_test(from, to, WD, SID).unwrap();
        let meta = carried.dst_session_dir.join("subagents/agent-a1.meta.json");
        assert!(meta.is_file());
        (carried.path, meta)
    }

    /// Reads the moved session as the `claude` that began a minute ago left it.
    /// The minute is a margin: an agent's age is measured after `now`, so its
    /// launch comes out earlier by the time the reading takes.
    fn read_a_minute_after_the_start(path: PathBuf) -> Activity {
        let now = SystemTime::now().duration_since(SystemTime::UNIX_EPOCH);
        let now = Ms::try_from(now.unwrap().as_millis()).unwrap();
        let stamp = Some(FileStamp::of(&std::fs::metadata(&path).unwrap()));
        let config_dir = path.ancestors().nth(3).unwrap().to_path_buf();
        let copy = TranscriptCopy {
            config_dir,
            path,
            stamp,
        };
        read(vec![copy], None, Some(now - 60_000), now).unwrap()
    }

    /// An agent that was stopped before its session moved to another account does
    /// not run in the `claude` that was started there, so it does not hold the
    /// session's finish.
    #[test]
    fn a_subagent_stopped_before_an_account_move_does_not_run_after_it() {
        let root = tempfile::tempdir().unwrap();
        let (path, _) = moved_with_an_unfinished_agent(root.path());
        let activity = read_a_minute_after_the_start(path);
        assert_eq!(activity.running, []);
        assert_eq!(activity.unread, Vec::<String>::new());
        assert!(!activity.transcript.background_open);
    }

    /// One that the new `claude` launched does: its meta was written since.
    #[test]
    fn a_subagent_launched_after_an_account_move_runs() {
        let root = tempfile::tempdir().unwrap();
        let (path, meta) = moved_with_an_unfinished_agent(root.path());
        std::fs::write(meta, r#"{"requestShape":"background"}"#).unwrap();
        let activity = read_a_minute_after_the_start(path);
        assert_eq!(words(&activity), ["agent:a1"]);
        assert!(activity.transcript.background_open);
    }

    /// Only the end of a long transcript is read. When that begins after the
    /// finish and shows no turn, there may be one before it that nobody read.
    #[test]
    fn a_window_that_begins_after_the_finish_is_an_error_unless_it_shows_a_turn() {
        let long = format!(
            r#"{{"type":"progress","timestamp":"2026-12-24T11:00:00.000Z","data":"{}"}}"#,
            "x".repeat(1024 * 1024)
        );
        let later = r#"{"type":"user","timestamp":"2026-12-24T12:00:00.000Z","message":{"role":"user","content":"more"}}"#;
        let deep = usize::try_from(TAIL_DEEP / (1024 * 1024)).unwrap();
        let read_with = |last: &[&str]| {
            let root = tempfile::tempdir().unwrap();
            let mut lines = vec![PROMPT, ANSWER, ENDED];
            lines.extend(std::iter::repeat_n(long.as_str(), deep + 1));
            lines.extend(last);
            write(root.path(), "p", "s", &lines);
            let copies = find(&[root.path().into()], &wanted(&["s"])).of("s");
            read(copies.unwrap(), Some(FINISHED), None, FINISHED + HOUR)
        };
        let why = read_with(&[]).unwrap_err();
        assert!(why.contains("does not reach back to the finish"), "{why}");
        let opened = read_with(&[later]).unwrap().transcript.last_turn_opened;
        assert!(opened.is_some_and(|at| at > FINISHED));
    }

    #[test]
    fn no_transcript_is_an_error() {
        assert!(read(Vec::new(), None, None, FINISHED).is_err());
    }
}
