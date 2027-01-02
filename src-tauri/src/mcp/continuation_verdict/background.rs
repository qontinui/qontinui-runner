//! Pending background work at Stop time (plan
//! `2026-12-03-runner-stop-hook-blocks-while-the-sessions-own-subagent-is-running`).
//!
//! A session that launches an async Agent subagent, or a `run_in_background`
//! Bash task, ends its turn ON PURPOSE to wait for the completion
//! notification that will re-invoke it. Blocking that Stop with a
//! continuation prompt is a false positive: the session was blocked once per
//! wait on its own subagent (finding 5806f1bc, session 5e66e716).
//!
//! This module reads two signals, both measured 2026-12-03 on Claude Code
//! 2.1.334 and both STRUCTURED harness state rather than prose:
//!
//! - **Agent subagents.** `<transcript dir>/<session>/subagents/agent-*.meta.json`.
//!   `requestShape: "background"` with no `finished` key means the subagent
//!   is still running; `finished: true` means it is done. The same task was
//!   observed without the key while it ran and with it afterwards.
//! - **Background Bash.** A transcript record whose `toolUseResult` carries
//!   `backgroundTaskId: X` launched a task. It is done once a
//!   `queue-operation` (or `queued_command` attachment, or a plain user
//!   record) carries a `<task-notification>` naming `<task-id>X</task-id>`.
//!
//! Undocumented harness state can change shape, so a file this module does
//! not recognise is UNKNOWN — and UNKNOWN never suppresses a block. The
//! reading is per file: a task positively seen pending is [`BackgroundWork::Pending`]
//! whatever an unrelated file says; only when nothing is pending does an
//! unreadable file make the whole reading [`BackgroundWork::Unknown`].
//!
//! A task stopped before it finished still gets a completion notification
//! (status `killed` / `stopped`) and a finished meta, so it does not pend. A
//! task whose harness died first never gets one; the cap bounds that case.
//!
//! A task older than the cap is IGNORED, not counted, so a leaked task (its
//! process died with an earlier harness, and no notification will ever come)
//! can neither silence the hook nor stop a fresh, real one from suppressing.

use std::collections::{BTreeMap, BTreeSet};
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use serde_json::Value;

/// Env override for [`DEFAULT_CAP`], in whole seconds.
pub const CAP_ENV: &str = "QONTINUI_STOP_HOOK_BACKGROUND_CAP_SECS";

/// A pending task older than this is ignored (default 2 h).
pub const DEFAULT_CAP: Duration = Duration::from_secs(2 * 3600);

/// The marker a completion notification opens with.
const NOTIFICATION_OPEN: &str = "<task-notification>";

/// What the session's background work looked like at this Stop.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BackgroundWork {
    /// At least one task younger than the cap is still running.
    Pending {
        count: usize,
        oldest_secs: u64,
        /// Tasks older than the cap, by id — ignored, named in the log.
        stale: Vec<String>,
    },
    /// Nothing younger than the cap is running.
    None { stale: Vec<String> },
    /// The signals could not be read; the cause. Never suppresses.
    Unknown(String),
}

impl BackgroundWork {
    /// The one-word-ish label the verdict log and response carry.
    pub fn label(&self) -> String {
        match self {
            Self::Pending {
                count, oldest_secs, ..
            } => format!("pending:{count} oldest:{oldest_secs}s"),
            Self::None { .. } => "none".to_string(),
            Self::Unknown(why) => format!("unknown: {why}"),
        }
    }

    /// Ids of the tasks ignored as older than the cap.
    pub fn stale(&self) -> &[String] {
        match self {
            Self::Pending { stale, .. } | Self::None { stale } => stale,
            Self::Unknown(_) => &[],
        }
    }
}

/// The effective cap: [`CAP_ENV`] when it parses to a positive integer.
pub fn effective_cap() -> Duration {
    std::env::var(CAP_ENV)
        .ok()
        .and_then(|v| v.trim().parse::<u64>().ok())
        .filter(|n| *n > 0)
        .map(Duration::from_secs)
        .unwrap_or(DEFAULT_CAP)
}

/// Read the session's pending background work from the Stop payload's
/// `transcript_path`. Pure apart from the file reads; never panics.
pub fn observe(hook_input: &Value, now: SystemTime, cap: Duration) -> BackgroundWork {
    let Some(transcript) = hook_input
        .get("transcript_path")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
    else {
        return BackgroundWork::Unknown("the Stop payload carries no transcript_path".into());
    };

    // Each entry: (task id, age). Ages are measured, never defaulted.
    let mut running: Vec<(String, Duration)> = Vec::new();
    // Per-file causes of UNKNOWN; they decide the reading only when nothing
    // is positively pending.
    let mut unknown: Vec<String> = Vec::new();
    running_subagents(&transcript, now, &mut running, &mut unknown);
    running_bash(&transcript, now, &mut running, &mut unknown);

    let mut stale = Vec::new();
    let mut live: Vec<Duration> = Vec::new();
    for (id, age) in running {
        if age > cap {
            stale.push(id);
        } else {
            live.push(age);
        }
    }
    stale.sort();
    match live.iter().max() {
        Some(oldest) => BackgroundWork::Pending {
            count: live.len(),
            oldest_secs: oldest.as_secs(),
            stale,
        },
        None if !unknown.is_empty() => BackgroundWork::Unknown(unknown.join("; ")),
        None => BackgroundWork::None { stale },
    }
}

/// The sidecar directory beside the transcript: `<dir>/<stem>/subagents`.
fn subagents_dir(transcript: &Path) -> Option<PathBuf> {
    let stem = transcript.file_stem()?;
    Some(transcript.with_file_name(stem).join("subagents"))
}

/// Append every background Agent subagent with no `finished` key, with how long
/// ago it launched; a meta that cannot be read or recognised is named in
/// `unknown` and skipped.
pub(crate) fn running_subagents(
    transcript: &Path,
    now: SystemTime,
    out: &mut Vec<(String, Duration)>,
    unknown: &mut Vec<String>,
) {
    let agents = background_subagents(transcript, unknown).into_iter();
    out.extend(agents.filter(|agent| !agent.finished).map(|agent| {
        // While it runs, its meta was last written at its launch.
        let age = now.duration_since(agent.written).unwrap_or_default();
        (format!("agent:{}", agent.id), age)
    }));
}

/// A subagent the session launched in the background.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Subagent {
    pub id: String,
    pub finished: bool,
    /// When its meta was last written: at the launch, and again once it had
    /// finished, which can be much later than its last word. An account move
    /// keeps it (`session_carry::write_partial`).
    pub written: SystemTime,
    /// Its own transcript.
    pub transcript: PathBuf,
}

/// Every background Agent subagent of the session, finished or not; a meta that
/// cannot be read or recognised is named in `unknown` and skipped.
pub(crate) fn background_subagents(transcript: &Path, unknown: &mut Vec<String>) -> Vec<Subagent> {
    let mut agents = Vec::new();
    let Some(dir) = subagents_dir(transcript) else {
        unknown.push(format!(
            "transcript path {} has no file stem",
            transcript.display()
        ));
        return agents;
    };
    let entries = match std::fs::read_dir(&dir) {
        Ok(e) => e,
        // The harness creates the directory at the first subagent: a session
        // that never launched one has none, which is a measured zero.
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return agents,
        Err(e) => {
            unknown.push(format!("reading {}: {e}", dir.display()));
            return agents;
        }
    };
    for entry in entries {
        let entry = match entry {
            Ok(e) => e,
            Err(e) => {
                unknown.push(format!("reading {}: {e}", dir.display()));
                continue;
            }
        };
        let name = entry.file_name().to_string_lossy().into_owned();
        let Some(id) = name
            .strip_prefix("agent-")
            .and_then(|n| n.strip_suffix(".meta.json"))
        else {
            continue;
        };
        match background_subagent(&entry, &name, id) {
            Ok(agent) => agents.extend(agent),
            Err(why) => unknown.push(why),
        }
    }
    agents
}

/// The subagent of one meta; `None` for a foreground one.
fn background_subagent(
    entry: &std::fs::DirEntry,
    name: &str,
    id: &str,
) -> Result<Option<Subagent>, String> {
    let meta = read_meta(&entry.path(), name)?;
    let Some(shape) = meta.get("requestShape").and_then(Value::as_str) else {
        return Err(format!(
            "{name} carries no requestShape (unrecognised schema)"
        ));
    };
    // A foreground subagent holds the turn open; it never pends at Stop.
    if shape != "background" {
        return Ok(None);
    }
    let finished = match meta.get("finished") {
        None => false,
        Some(Value::Bool(finished)) => *finished,
        Some(other) => return Err(format!("{name} has a non-boolean finished: {other}")),
    };
    let written = entry
        .metadata()
        .and_then(|m| m.modified())
        .map_err(|e| format!("mtime of {name}: {e}"))?;
    Ok(Some(Subagent {
        id: id.to_string(),
        finished,
        written,
        transcript: entry.path().with_file_name(format!("agent-{id}.jsonl")),
    }))
}

/// Parse one meta, reading it a second time when the first read is torn —
/// the harness rewrites the file to stamp `finished`, and a read in that
/// window is not evidence either way.
fn read_meta(path: &Path, name: &str) -> Result<Value, String> {
    let mut last = String::new();
    for attempt in 0..2 {
        if attempt > 0 {
            std::thread::sleep(Duration::from_millis(25));
        }
        match std::fs::read_to_string(path) {
            Ok(raw) => match serde_json::from_str(&raw) {
                Ok(v) => return Ok(v),
                Err(e) => last = format!("{name} is not JSON: {e}"),
            },
            Err(e) => last = format!("reading {}: {e}", path.display()),
        }
    }
    Err(last)
}

/// Append every `run_in_background` Bash task whose completion notification
/// the transcript has not yet recorded; what cannot be read goes to `unknown`.
fn running_bash(
    transcript: &Path,
    now: SystemTime,
    out: &mut Vec<(String, Duration)>,
    unknown: &mut Vec<String>,
) {
    let file = match std::fs::File::open(transcript) {
        Ok(f) => f,
        Err(e) => {
            unknown.push(format!("opening {}: {e}", transcript.display()));
            return;
        }
    };
    let mut launched: BTreeMap<String, Option<String>> = BTreeMap::new();
    let mut notified: BTreeSet<String> = BTreeSet::new();
    for line in BufReader::new(file).lines() {
        let line = match line {
            Ok(l) => l,
            Err(e) => {
                unknown.push(format!("reading {}: {e}", transcript.display()));
                return;
            }
        };
        // Cheap pre-filter: parse only lines that can carry either signal.
        if !line.contains("backgroundTaskId") && !line.contains(NOTIFICATION_OPEN) {
            continue;
        }
        // A torn last line (the harness is mid-write) is not evidence.
        let Ok(record) = serde_json::from_str::<Value>(&line) else {
            continue;
        };
        if let Some(id) = record
            .get("toolUseResult")
            .and_then(|r| r.get("backgroundTaskId"))
            .and_then(Value::as_str)
        {
            let at = record
                .get("timestamp")
                .and_then(Value::as_str)
                .map(str::to_string);
            launched.insert(id.to_string(), at);
        }
        for text in notification_texts(&record) {
            if let Some(id) = notified_task_id(text) {
                notified.insert(id.to_string());
            }
        }
    }
    for (id, at) in launched {
        if notified.contains(&id) {
            continue;
        }
        match launch_age(&id, at.as_deref(), now) {
            Ok(age) => out.push((format!("bash:{id}"), age)),
            Err(why) => unknown.push(why),
        }
    }
}

/// How long ago a background task launched, from its record's timestamp.
fn launch_age(id: &str, at: Option<&str>, now: SystemTime) -> Result<Duration, String> {
    let at = at.ok_or_else(|| format!("background task {id} has no launch timestamp"))?;
    let launched_at = chrono::DateTime::parse_from_rfc3339(at)
        .map_err(|e| format!("background task {id} timestamp {at:?}: {e}"))?;
    let launched_at = SystemTime::from(launched_at.with_timezone(&chrono::Utc));
    Ok(now.duration_since(launched_at).unwrap_or_default())
}

/// The places a completion notification's text is recorded: a queue
/// operation's `content`, a `queued_command` attachment's `prompt`, or a user
/// message whose content is the notification itself.
fn notification_texts(record: &Value) -> Vec<&str> {
    let mut texts = Vec::new();
    if record.get("type").and_then(Value::as_str) == Some("queue-operation") {
        if let Some(c) = record.get("content").and_then(Value::as_str) {
            texts.push(c);
        }
    }
    if let Some(p) = record
        .get("attachment")
        .and_then(|a| a.get("prompt"))
        .and_then(Value::as_str)
    {
        texts.push(p);
    }
    if record.get("type").and_then(Value::as_str) == Some("user") {
        if let Some(c) = record
            .get("message")
            .and_then(|m| m.get("content"))
            .and_then(Value::as_str)
        {
            texts.push(c);
        }
    }
    texts
}

/// The `<task-id>` of a text that IS a task notification (it opens with the
/// marker), else `None` — so a notification merely quoted inside other text
/// never counts.
fn notified_task_id(text: &str) -> Option<&str> {
    let rest = text.trim_start().strip_prefix(NOTIFICATION_OPEN)?;
    let (_, after) = rest.split_once("<task-id>")?;
    let (id, _) = after.split_once("</task-id>")?;
    let id = id.trim();
    (!id.is_empty()).then_some(id)
}
