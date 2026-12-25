//! What a Claude Code transcript says happened AFTER a finish — the newest real
//! prompt, the newest record that opened a turn, and the newest assistant
//! line — read from the tail of the NEWEST copy of the session's transcript.
//!
//! Plan
//! `2026-11-16-finished-close-mints-its-close-authority-from-the-served-close-conditions`,
//! D6 and Phase 1. The close guard's revival arm
//! ([`super::finished_close_guard`]) judges these against coord's finish stamp,
//! by the one rule `finish_state` already applies in
//! `scripts/close-finished-sessions.py` (served `finished-criteria` condition
//! 4: a turn newer than the finish keeps the session open).
//!
//! ## Why not [`super::transcript_last_turn::last_turn_ms`]
//!
//! It returns the time of the last real `user`/`assistant` line. Against that
//! time the finish turn's own trailing reply reads as a revival, and a turn
//! opener that is not a prompt (a Session Bus delivery, a `/loop` or
//! ScheduleWakeup wake, a queued message) is missed. This reader keeps the
//! three times apart, mirroring `transcript_facts` / `turn_open` /
//! `opener_class` in that script.
//!
//! ## What counts
//!
//! * **A prompt** (`last_prompt_ms`): a `user` line that is not `isMeta`, not
//!   `isCompactSummary`, whose content carries no `tool_result`, whose text is
//!   not empty, and does not start with one of [`NON_PROMPT`]. A built-in
//!   command Claude Code answers itself (`<command-name>/model` followed by a
//!   `<local-command-stdout>` record) is taken back off.
//! * **A turn opener** (`last_turn_open_ms`): any `user` line that opens a turn
//!   outside a running one — a prompt, a Session Bus delivery (a non-meta
//!   `<system-reminder>Session Bus …` line), a peer message, a
//!   `<task-notification>`, a `/loop` or ScheduleWakeup wake (a META line) —
//!   and a `queue-operation` `enqueue` record, which is input queued for the
//!   session. A `tool_result`, a compaction summary, a line inside a running
//!   turn, and [`NOT_A_TURN`] lines (a meta `<system-reminder>`, a local
//!   command's caveat or output, an interrupt) open none. Counting the queue
//!   record is the conservative direction: it can only hold a close.
//! * **Assistant work** (`last_asst_ms`): the newest `assistant` line.
//! * **The end of the turn** (`turn_ended`): no reply is being written and no
//!   tool result is still to come. A Stop hook that lets a turn go on continues
//!   that turn; its text opens none.
//!
//! A compaction summary is none of the three: Claude Code compacts an IDLE
//! session on its own, writing an `isCompactSummary` user line with no turn
//! around it (finding `2913808f`: one at +3284 s past a finish).
//!
//! ## Which copy, and how much of it
//!
//! An account migration copies a transcript into another account root and
//! resumes the same id there, so one id can have several copies — Phase 0
//! measured one with four, whose oldest ended 34 h before the finish stamp.
//! Reading a stale copy would miss the revival entirely, so every root is
//! searched FRESH (no index TTL) and the copies are ordered by
//! [`crate::agent_worktree::custody::order_by_newest_turn`], the one ordering
//! `--resume` itself relies on; the first is read.
//!
//! Only the tail is read: [`TAIL_WIDE`] first, and [`TAIL_DEEP`] once when that
//! window does not reach back to the finish stamp. Each window's answer is
//! cached per path on the file's [`FileStamp`] — the same `(len, mtime)` key
//! [`super::transcript_last_turn`] uses — so an unchanged file is never re-read.
//! [`TranscriptFacts::window_floor_ms`] says how far back a window reached; a
//! window that reached neither the start of the file nor the stamp cannot rule
//! a revival out, and the guard reads that as UNKNOWN.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};

use super::transcript_last_turn::{last_turn_ms, FileStamp, ReadBudget, TurnRead, TAIL_WIDE};
use crate::agent_worktree::custody::{order_by_newest_turn, TranscriptCopy};
use qontinui_runner_lib::file_tail::{read_tail_lossy, read_tail_lossy_before};

/// The second, deeper window, read once when [`TAIL_WIDE`] did not reach back
/// to the finish stamp.
pub const TAIL_DEEP: u64 = 16 * 1024 * 1024;

/// User lines that are not a new instruction (`NON_PROMPT` in the script).
pub const NON_PROMPT: [&str; 6] = [
    "<task-notification>",
    "This session is being continued",
    "<local-command",
    "Caveat:",
    "<system-reminder>",
    "[Request interrupted",
];

/// User lines that open no turn even outside one (`NOT_A_TURN` in the script);
/// a `<system-reminder>` one only when it is META — a non-meta one is a Session
/// Bus delivery, which does open a turn.
pub const NOT_A_TURN: [&str; 4] = [
    "<local-command",
    "Caveat:",
    "<system-reminder>",
    "[Request interrupted",
];

/// How a Stop hook's reason stands in the transcript.
const STOP_HOOK_FEEDBACK: &str = "Stop hook feedback:";

/// The record Claude Code writes after a built-in command it answered itself.
const LOCAL_OUTPUT: [&str; 2] = ["<local-command-stdout", "<local-command-stderr"];

/// The command that ends Claude Code: no prompt, and no turn, also when nothing
/// could be written after it any more.
const EXIT: &str = "<command-name>/exit</command-name>";

/// What one tail window of one transcript established. Every time is unix ms.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct TranscriptFacts {
    /// The newest real prompt.
    pub last_prompt_ms: Option<i64>,
    /// The newest record that opened a turn, of any kind.
    pub last_turn_open_ms: Option<i64>,
    /// The newest assistant line.
    pub last_asst_ms: Option<i64>,
    /// The newest turn has ended: its last reply says so, or the record Claude
    /// Code writes at the end of a turn does, or it was interrupted.
    pub turn_ended: bool,
    /// The oldest timestamp the window held — how far back it reached.
    pub window_floor_ms: Option<i64>,
    /// The window held the whole file, so nothing older exists.
    pub whole_file: bool,
}

impl TranscriptFacts {
    /// Did this window reach back to `stamp_ms - band_ms`? Only then can it
    /// rule a turn after the stamp in or out.
    pub fn reaches(&self, stamp_ms: i64, band_ms: i64) -> bool {
        self.whole_file
            || self
                .window_floor_ms
                .is_some_and(|floor| floor <= stamp_ms.saturating_sub(band_ms))
    }
}

fn starts_with_any(text: &str, prefixes: &[&str]) -> bool {
    prefixes.iter().any(|p| text.starts_with(p))
}

/// Strip one leading `<pasted_content …>` wrapper (`PASTED_RE` in the script).
fn unwrap_pasted(text: &str) -> &str {
    if let Some(rest) = text.strip_prefix("<pasted_content") {
        if let Some((_, after)) = rest.split_once('>') {
            return after.trim_start();
        }
    }
    text
}

/// Fold a transcript tail into [`TranscriptFacts`]. Pure. `whole_file` says
/// the tail is the entire file. Lines that are not JSON (a window's partial
/// first line) or carry no parseable `timestamp` are skipped.
pub fn facts_from_tail(tail: &str, whole_file: bool) -> TranscriptFacts {
    use serde_json::Value;
    let mut f = TranscriptFacts {
        whole_file,
        ..TranscriptFacts::default()
    };
    // A turn is running: records inside it (a tool result, a skill body
    // injected after a Skill call) open none.
    let mut turn_in = false;
    // What the newest opener / prompt replaced, so a `<command-name>` answered
    // locally can be taken back off.
    let mut turn_before: Option<(Option<i64>, String, bool)> = None;
    let mut turn_text = String::new();
    let mut prompt_before: Option<(Option<i64>, String)> = None;
    let mut prompt_text = String::new();
    // Whether the newest turn is still running, and the prompt that opened it
    // as long as its end has not been written down.
    let mut running = false;
    let mut opened_by: Option<String> = None;
    // The prompt of the newest `user` record. Every record of a turn names the
    // same one, tool results included.
    let mut belongs_to: Option<String> = None;
    for line in tail.lines() {
        let Ok(e) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        let Some(at) = e
            .get("timestamp")
            .and_then(Value::as_str)
            .and_then(|ts| chrono::DateTime::parse_from_rfc3339(ts).ok())
            .map(|dt| dt.timestamp_millis())
        else {
            continue;
        };
        f.window_floor_ms = Some(f.window_floor_ms.map_or(at, |floor| floor.min(at)));
        let kind = e.get("type").and_then(Value::as_str).unwrap_or("");
        if kind == "queue-operation" {
            if e.get("operation").and_then(Value::as_str) == Some("enqueue") {
                f.last_turn_open_ms = Some(f.last_turn_open_ms.map_or(at, |t| t.max(at)));
                running = true;
            }
            continue;
        }
        if kind == "system" && e.get("subtype").and_then(Value::as_str) == Some("turn_duration") {
            running = false;
            opened_by = None;
            continue;
        }
        let Some(message) = e.get("message").filter(|m| m.is_object()) else {
            continue;
        };
        let content = message.get("content");
        let flag = |key: &str| e.get(key).and_then(Value::as_bool) == Some(true);
        match kind {
            "assistant" => {
                prompt_before = None;
                let stop_reason = message.get("stop_reason").and_then(Value::as_str);
                turn_in = stop_reason == Some("tool_use");
                // No reason yet: a reply that is still being written.
                running = matches!(stop_reason, None | Some("tool_use" | "pause_turn"))
                    && !flag("isApiErrorMessage");
                turn_before = None;
                f.last_asst_ms = Some(at);
            }
            "user" => {
                let has_tool_result = content.and_then(Value::as_array).is_some_and(|blocks| {
                    blocks
                        .iter()
                        .any(|b| b.get("type").and_then(Value::as_str) == Some("tool_result"))
                });
                // An attachment the user sent with no text (an image-only
                // paste, a document) is still the user speaking: it opens a
                // turn and is a prompt, even though it carries no text block
                // (review A3; the served script misses it too, so a revival
                // made that way would otherwise read as no revival).
                let has_attachment = content.and_then(Value::as_array).is_some_and(|blocks| {
                    blocks.iter().any(|b| {
                        !matches!(
                            b.get("type").and_then(Value::as_str),
                            Some("text") | Some("tool_result") | None
                        )
                    })
                });
                let text: String = match content {
                    Some(Value::String(s)) => s.clone(),
                    Some(Value::Array(blocks)) => blocks
                        .iter()
                        .filter(|b| b.get("type").and_then(Value::as_str) == Some("text"))
                        .filter_map(|b| b.get("text").and_then(Value::as_str))
                        .collect::<Vec<_>>()
                        .join(" "),
                    _ => String::new(),
                };
                let t = text.trim_start();
                let meta = flag("isMeta");
                let compact = flag("isCompactSummary");
                let prompt_id = e.get("promptId").and_then(Value::as_str);
                // A Stop hook that lets the turn go on: the rest of that turn,
                // not a new one.
                let goes_on = meta
                    && t.starts_with(STOP_HOOK_FEEDBACK)
                    && prompt_id.is_some()
                    && prompt_id == opened_by.as_deref();

                // A tool call that was killed leaves its turn open for ever. What
                // is typed after it belongs to another prompt, so to another turn.
                let another = |id: &str| belongs_to.as_deref().is_some_and(|before| before != id);
                if !meta && !has_tool_result && prompt_id.is_some_and(another) {
                    turn_in = false;
                }
                belongs_to = prompt_id.map(str::to_string).or(belongs_to);

                // Turn openers (`turn_open` in the script).
                if starts_with_any(t, &LOCAL_OUTPUT) {
                    if let Some((at_before, text_before, was_running)) = turn_before.take() {
                        if turn_text.starts_with("<command-name>") {
                            f.last_turn_open_ms = at_before;
                            turn_text = text_before;
                            running = was_running;
                        }
                    }
                } else if t.starts_with("[Request interrupted") {
                    turn_in = false;
                    running = false;
                } else if goes_on || has_tool_result {
                    running = true;
                } else {
                    let not_a_turn = t.starts_with(EXIT)
                        || starts_with_any(t, &NOT_A_TURN)
                            && (meta || !t.starts_with("<system-reminder>"));
                    let empty = t.is_empty() && !has_attachment;
                    if !(turn_in || empty || compact || not_a_turn) {
                        turn_before = Some((f.last_turn_open_ms, turn_text.clone(), running));
                        f.last_turn_open_ms = Some(at);
                        turn_text = unwrap_pasted(t).to_string();
                        opened_by = prompt_id.map(str::to_string);
                        running = true;
                    }
                }

                // Prompts (`last_prompt` in the script, minus tool results).
                if meta || compact || has_tool_result || t.starts_with(EXIT) {
                    continue;
                }
                if starts_with_any(t, &LOCAL_OUTPUT) {
                    if let Some((at_before, text_before)) = prompt_before.take() {
                        if prompt_text.starts_with("<command-name>") {
                            f.last_prompt_ms = at_before;
                            prompt_text = text_before;
                        }
                    }
                } else if (!text.trim().is_empty() || has_attachment)
                    && !starts_with_any(t, &NON_PROMPT)
                {
                    prompt_before = Some((f.last_prompt_ms, prompt_text.clone()));
                    f.last_prompt_ms = Some(at);
                    prompt_text = text.trim().to_string();
                }
            }
            _ => {}
        }
    }
    f.turn_ended = !running;
    f
}

/// How many lines of a transcript tail could not be read as dated records: a
/// line that is not JSON, and a `user`, `assistant` or `queue-operation`
/// record with no parseable `timestamp`. [`facts_from_tail`] skips both, so a
/// tail holding one says less than it seems to: a prompt written on such a
/// line would read as no prompt at all. A window that is not the whole file
/// starts mid-line, so its first line is not counted. Blank lines are not
/// counted, and a record of any other type needs no timestamp.
pub fn unread_lines(tail: &str, whole_file: bool) -> usize {
    use serde_json::Value;
    tail.lines()
        .enumerate()
        .filter(|&(index, line)| {
            if line.trim().is_empty() || (index == 0 && !whole_file) {
                return false;
            }
            let Ok(e) = serde_json::from_str::<Value>(line) else {
                return true;
            };
            let dated = e
                .get("timestamp")
                .and_then(Value::as_str)
                .is_some_and(|ts| chrono::DateTime::parse_from_rfc3339(ts).is_ok());
            !dated
                && matches!(
                    e.get("type").and_then(Value::as_str),
                    Some("user" | "assistant" | "queue-operation")
                )
        })
        .count()
}

type Cache = HashMap<(PathBuf, u64), (FileStamp, TranscriptFacts)>;

fn cache() -> &'static Mutex<Cache> {
    static CELL: OnceLock<Mutex<Cache>> = OnceLock::new();
    CELL.get_or_init(|| Mutex::new(HashMap::new()))
}

/// Hard ceiling on cached windows; past it the cache is cleared.
const CACHE_CAP: usize = 4096;

/// The facts of the last `window` bytes of `path`, from the cache when the
/// file's `(len, mtime)` still matches `stamp`. `None` when the file could not
/// be read, when a line of the window is not a dated record
/// ([`unread_lines`]), or when the whole file holds no dated record: none of
/// those may read as "nothing happened after the finish". An unstamped file is
/// read and never cached.
pub fn read_facts(path: &Path, stamp: Option<FileStamp>, window: u64) -> Option<TranscriptFacts> {
    let key = (path.to_path_buf(), window);
    if let Some(stamp) = stamp {
        if let Ok(guard) = cache().lock() {
            if let Some((cached, facts)) = guard.get(&key) {
                if *cached == stamp {
                    return Some(*facts);
                }
            }
        }
    }
    let len = std::fs::metadata(path).ok()?.len();
    let tail = read_tail_lossy(path, window)?;
    // Stat again AFTER the read: a file that grew past the window between the
    // two calls was not read whole, whatever the first length said (review A5).
    let len_after = std::fs::metadata(path).ok()?.len();
    let facts = facts_of_window(&tail, len.max(len_after) <= window)?;
    if let Some(stamp) = stamp {
        if let Ok(mut guard) = cache().lock() {
            if guard.len() >= CACHE_CAP {
                guard.clear();
            }
            guard.insert(key, (stamp, facts));
        }
    }
    Some(facts)
}

/// `None` when a line of the window is not a dated record, or when a whole file
/// holds none.
fn facts_of_window(tail: &str, whole_file: bool) -> Option<TranscriptFacts> {
    if unread_lines(tail, whole_file) > 0 {
        return None;
    }
    let facts = facts_from_tail(tail, whole_file);
    (!whole_file || facts.window_floor_ms.is_some()).then_some(facts)
}

/// The facts of a transcript as it was when it was `len` bytes long, all of them
/// whole lines. `None` as for [`read_facts`], and when not even the deep window
/// shows a turn.
pub fn facts_before(path: &Path, len: u64) -> Option<TranscriptFacts> {
    [TAIL_WIDE, TAIL_DEEP].into_iter().find_map(|window| {
        let tail = read_tail_lossy_before(path, len, window)?;
        facts_of_window(&tail, len <= window)
            .filter(|facts| facts.last_turn_open_ms.is_some() || facts.last_asst_ms.is_some())
    })
}

/// Every copy of `session_id`'s transcript under `roots`
/// (`<root>/projects/<encoded cwd>/<id>.jsonl`), stamped now. `Err` when a
/// root's `projects` dir exists but could not be listed: a copy could be hiding
/// there, so the set is not known. A root with no `projects` dir holds none.
pub fn find_copies(roots: &[PathBuf], session_id: &str) -> Result<Vec<TranscriptCopy>, String> {
    let file = format!("{}.jsonl", session_id.trim().to_ascii_lowercase());
    let mut copies = Vec::new();
    for root in roots {
        let projects = root.join("projects");
        let dirs = match std::fs::read_dir(&projects) {
            Ok(dirs) => dirs,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(e) => return Err(format!("{} could not be listed: {e}", projects.display())),
        };
        for dir in dirs {
            let dir = dir.map_err(|e| format!("{} listing broke off: {e}", projects.display()))?;
            let path = dir.path().join(&file);
            if let Ok(meta) = std::fs::metadata(&path) {
                if meta.is_file() {
                    copies.push(TranscriptCopy {
                        config_dir: root.clone(),
                        path,
                        stamp: Some(FileStamp::of(&meta)),
                    });
                }
            }
        }
    }
    Ok(copies)
}

/// The copy holding the NEWEST turn, by the ordering `--resume` relies on.
///
/// `Err` when there are several copies and one of them cannot be ranked: its
/// tail was unreadable, or held no turn. That ordering puts such a copy last,
/// so an unreadable LIVE copy would hand the read to a stale one, whose turns
/// all predate the finish, and the revival arm would answer ok. One copy needs
/// no ranking.
pub fn newest_copy(mut copies: Vec<TranscriptCopy>) -> Result<Option<TranscriptCopy>, String> {
    let mut budget = ReadBudget::Unbounded;
    if copies.len() > 1 {
        for copy in &copies {
            let read = last_turn_ms(&copy.path, copy.stamp, &mut budget);
            if !matches!(read, TurnRead::Read(Some(_))) {
                return Err(format!(
                    "{} is one of {} transcript copies and its newest turn could not be read, so \
                     the newest copy is not known",
                    copy.path.display(),
                    copies.len()
                ));
            }
        }
    }
    order_by_newest_turn(&mut copies, &mut |c| {
        last_turn_ms(&c.path, c.stamp, &mut budget)
    });
    Ok(copies.into_iter().next())
}

/// The facts of `session_id`'s newest transcript copy under `roots`, from a
/// window deep enough to reach `stamp_ms` when the file allows it. `Err` names
/// why no facts could be read: no copy at all, a root that could not be
/// listed, several copies of which one could not be ranked, or a newest copy
/// that could not be read as dated records.
pub fn facts_for_session_in(
    roots: &[PathBuf],
    session_id: &str,
    stamp_ms: Option<i64>,
    band_ms: i64,
) -> Result<TranscriptFacts, String> {
    let copies = find_copies(roots, session_id)?;
    let count = copies.len();
    let Some(copy) = newest_copy(copies)? else {
        return Err(format!(
            "no transcript for session {session_id} under any of {} account root(s)",
            roots.len()
        ));
    };
    let unreadable = || {
        format!(
            "the newest of {count} transcript cop(ies), {}, could not be read as dated records",
            copy.path.display()
        )
    };
    let facts = read_facts(&copy.path, copy.stamp, TAIL_WIDE).ok_or_else(unreadable)?;
    match stamp_ms {
        Some(stamp) if !facts.reaches(stamp, band_ms) => {
            read_facts(&copy.path, copy.stamp, TAIL_DEEP).ok_or_else(unreadable)
        }
        _ => Ok(facts),
    }
}

/// [`facts_for_session_in`] over every Claude config root this machine has.
pub fn facts_for_session(
    session_id: &str,
    stamp_ms: Option<i64>,
    band_ms: i64,
) -> Result<TranscriptFacts, String> {
    facts_for_session_in(
        &crate::terminal::transcript::find_claude_config_dirs(),
        session_id,
        stamp_ms,
        band_ms,
    )
}

// ---------------------------------------------------------------------------
// The unbalanced enqueue (lifecycle plan Phase 81)
// ---------------------------------------------------------------------------

/// Is input QUEUED for the session and not yet taken? Plan
/// `2026-10-28-one-session-lifecycle-authority` Phase 81, the paste gate's
/// "queued notice" conjunct: Claude Code holds queued input to submit itself
/// on the next turn boundary, so a paste on top of it is a second, racing
/// prompt.
///
/// **A stricter, unbalanced subset of the lifecycle kernel's rule**, kept
/// separate until the kernel's transcript distiller lands:
/// `session_lifecycle::evaluate::transcript` (`RecordKind::Queue { id,
/// dequeue }`) reads a queued notice as an `enqueue` at or after the live
/// process's start that no dequeue OF THE SAME ID has balanced. This reader
/// sees no id on the raw line and balances nothing: an enqueue since the start
/// is a queued notice, and any other queue operation is UNKNOWN. The kernel
/// takes distilled records and has no reader of the raw transcript line, which
/// is why this one exists.
///
/// **Accepted liveness cost.** Nothing returns this to `Ok(false)` within the
/// process's life: once anything is enqueued after the start, the answer is
/// `Ok(true)` (the CLI wrote nothing when it took the input) or `Err` (it
/// wrote some other operation), so a single queued prompt shuts the paste arm
/// for that pane until `claude` restarts. That is the fail-closed direction —
/// the message stays pending and surfaced — and it lasts only until a fixture
/// measures the balancing operation.
///
/// **What is measured, and what is not.** The only `queue-operation` shape in
/// any fixture in this repo is `{"type":"queue-operation","operation":
/// "enqueue","timestamp":…,"sessionId":…,"content":…}` (the limit-stop
/// fixtures under `terminal/fixtures/limit_stop/`). It carries no id. So:
/// - an `enqueue` at or after `since_ms` with no other queue record after the
///   start is a queued notice — `Ok(true)`;
/// - ANY other queue operation at or after `since_ms` (a dequeue, or whatever
///   the CLI writes to take input off the queue) is unmeasured: how it
///   balances an id-less enqueue is not known, so it is UNKNOWN — `Err`;
/// - no queue record at or after `since_ms` is `Ok(false)`. A record older
///   than the start belongs to an earlier process (the kernel's rule too).
///
/// `Err` is UNKNOWN, and the caller must refuse on it — also when a line of
/// the tail is not a dated record ([`unread_lines`]), so a queue record
/// written there would be invisible, and when the window is not the whole
/// file and does not reach back to `since_ms`, so an older enqueue of this
/// process may sit above it.
///
/// Pure.
pub fn queued_input_outstanding(
    tail: &str,
    whole_file: bool,
    since_ms: i64,
) -> Result<bool, String> {
    use serde_json::Value;
    let unread = unread_lines(tail, whole_file);
    if unread > 0 {
        return Err(format!(
            "{unread} line(s) of the transcript tail are not dated records"
        ));
    }
    let mut floor: Option<i64> = None;
    let mut enqueued = false;
    for line in tail.lines() {
        // Only a blank line or a window's partial first line fails to parse
        // here: `unread_lines` refused every other one.
        let Ok(e) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        let Some(at) = e
            .get("timestamp")
            .and_then(Value::as_str)
            .and_then(|ts| chrono::DateTime::parse_from_rfc3339(ts).ok())
            .map(|dt| dt.timestamp_millis())
        else {
            continue;
        };
        floor = Some(floor.map_or(at, |f| f.min(at)));
        if e.get("type").and_then(Value::as_str) != Some("queue-operation") || at < since_ms {
            continue;
        }
        match e.get("operation").and_then(Value::as_str) {
            Some("enqueue") => enqueued = true,
            other => {
                return Err(format!(
                    "a queue-operation record since the process start carries an operation no \
                     fixture measures ({other:?}), so whether input is still queued is unknown"
                ))
            }
        }
    }
    if !whole_file && floor.is_none_or(|f| f > since_ms) {
        return Err(
            "the transcript window does not reach back to the process start, so an older \
             enqueue may sit above it"
                .to_string(),
        );
    }
    Ok(enqueued)
}

/// [`queued_input_outstanding`] over the transcript at `path`: the last
/// [`TAIL_WIDE`] bytes, and the last [`TAIL_DEEP`] once when that window does
/// not reach back to `since_ms`. `Err` (UNKNOWN) when the file cannot be read,
/// or when neither window can answer.
pub fn queued_input_outstanding_in(path: &Path, since_ms: i64) -> Result<bool, String> {
    let mut last = String::new();
    for window in [TAIL_WIDE, TAIL_DEEP] {
        let len = std::fs::metadata(path)
            .map_err(|e| format!("cannot stat {}: {e}", path.display()))?
            .len();
        let tail = read_tail_lossy(path, window)
            .ok_or_else(|| format!("cannot read {}", path.display()))?;
        // Stat again AFTER the read, as `read_facts` does: a file that grew
        // past the window between the two calls was not read whole.
        let len_after = std::fs::metadata(path)
            .map_err(|e| format!("cannot stat {}: {e}", path.display()))?
            .len();
        match queued_input_outstanding(&tail, len.max(len_after) <= window, since_ms) {
            Ok(outstanding) => return Ok(outstanding),
            Err(why) => last = why,
        }
    }
    Err(last)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    const T0: &str = "2026-11-15T10:00:00.000Z";

    fn ms(rfc: &str) -> i64 {
        chrono::DateTime::parse_from_rfc3339(rfc)
            .unwrap()
            .timestamp_millis()
    }

    /// `T0` plus `sec` seconds, as an RFC 3339 string.
    fn at(sec: i64) -> String {
        (chrono::DateTime::parse_from_rfc3339(T0).unwrap() + chrono::Duration::seconds(sec))
            .to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
    }

    fn t(sec: i64) -> i64 {
        ms(&at(sec))
    }

    /// A `user` record (`rec` in the script's selftest), with optional flags.
    fn user(sec: i64, content: serde_json::Value, flags: &[&str]) -> String {
        let mut e = serde_json::json!({
            "type": "user", "timestamp": at(sec), "message": {"role": "user", "content": content},
        });
        for flag in flags {
            e[*flag] = serde_json::json!(true);
        }
        e.to_string()
    }

    fn said(sec: i64, stop: &str) -> String {
        serde_json::json!({
            "type": "assistant", "timestamp": at(sec),
            "message": {"role": "assistant", "stop_reason": stop,
                        "content": [{"type": "text", "text": "ok"}]},
        })
        .to_string()
    }

    fn tool_call(sec: i64) -> String {
        serde_json::json!({
            "type": "assistant", "timestamp": at(sec),
            "message": {"role": "assistant", "stop_reason": "tool_use",
                        "content": [{"type": "tool_use", "id": "u1", "name": "Bash", "input": {}}]},
        })
        .to_string()
    }

    fn tool_result(sec: i64) -> String {
        user(
            sec,
            serde_json::json!([{"type": "tool_result", "tool_use_id": "u1", "content": "x"}]),
            &[],
        )
    }

    fn facts(lines: &[String]) -> TranscriptFacts {
        facts_from_tail(&lines.join("\n"), true)
    }

    /// Review A3: a user line carrying only an attachment (no text block) is
    /// the user speaking, so it opens a turn and is the newest prompt.
    #[test]
    fn an_attachment_only_user_line_is_a_prompt_and_opens_a_turn() {
        let f = facts(&[
            user(0, serde_json::json!("fix the bug"), &[]),
            said(5, "end_turn"),
            user(
                60,
                serde_json::json!([{"type": "image", "source": {"type": "base64", "media_type": "image/png", "data": "AA=="}}]),
                &[],
            ),
            said(65, "end_turn"),
        ]);
        assert_eq!(f.last_prompt_ms, Some(t(60)));
        assert_eq!(f.last_turn_open_ms, Some(t(60)));

        // A tool result is still not one.
        let g = facts(&[
            user(0, serde_json::json!("fix the bug"), &[]),
            tool_call(5),
            tool_result(6),
            said(7, "end_turn"),
        ]);
        assert_eq!(g.last_prompt_ms, Some(t(0)));
        assert_eq!(g.last_turn_open_ms, Some(t(0)));
    }

    #[test]
    fn a_turn_ends_with_its_last_reply() {
        let asked = user(0, serde_json::json!("fix the bug"), &[]);
        let ended = |rest: &[String]| {
            let mut lines = vec![asked.clone()];
            lines.extend_from_slice(rest);
            facts(&lines).turn_ended
        };
        assert!(facts(&[]).turn_ended);
        assert!(!ended(&[]), "no reply yet");
        assert!(ended(&[said(5, "end_turn")]));
        assert!(!ended(&[tool_call(5)]));
        assert!(!ended(&[tool_call(5), tool_result(6)]));
        assert!(ended(&[tool_call(5), tool_result(6), said(7, "end_turn")]));

        let record = |sec: i64, kind: &str, more: serde_json::Value| {
            let mut e = serde_json::json!({"type": kind, "timestamp": at(sec)});
            e.as_object_mut()
                .unwrap()
                .extend(more.as_object().unwrap().clone());
            e.to_string()
        };
        // Claude Code writes each block of a reply as it comes, the reason with
        // the last one.
        let half = record(
            5,
            "assistant",
            serde_json::json!({"message": {"role": "assistant", "stop_reason": null, "content": []}}),
        );
        assert!(!ended(&[half]));
        let limit = record(
            5,
            "assistant",
            serde_json::json!({"isApiErrorMessage": true,
                "message": {"role": "assistant", "stop_reason": null, "content": []}}),
        );
        assert!(ended(&[limit]));
        let over = record(7, "system", serde_json::json!({"subtype": "turn_duration"}));
        assert!(ended(&[tool_call(5), over]));
        let interrupted = user(6, serde_json::json!("[Request interrupted by user]"), &[]);
        assert!(ended(&[tool_call(5), interrupted]));
        let queued = record(
            6,
            "queue-operation",
            serde_json::json!({"operation": "enqueue"}),
        );
        assert!(!ended(&[said(5, "end_turn"), queued]));

        // A command Claude Code answers itself leaves things as they were.
        let command = user(
            8,
            serde_json::json!("<command-name>/model</command-name>"),
            &[],
        );
        let answer = user(9, serde_json::json!("<local-command-stdout>ok"), &[]);
        assert!(ended(&[
            said(5, "end_turn"),
            command.clone(),
            answer.clone()
        ]));
        assert!(!ended(&[command, answer]));
    }

    #[test]
    fn a_stop_hook_that_lets_a_turn_go_on_opens_none() {
        let of = |sec: i64, prompt_id: &str, text: &str, meta: bool| {
            serde_json::json!({
                "type": "user", "timestamp": at(sec), "promptId": prompt_id, "isMeta": meta,
                "message": {"role": "user", "content": text},
            })
            .to_string()
        };
        let turn = |feedback_of: &str| {
            facts(&[
                of(0, "p1", "fix the bug", false),
                said(5, "end_turn"),
                of(6, feedback_of, "Stop hook feedback:\nreport it first", true),
            ])
        };
        let same = turn("p1");
        assert_eq!(
            (same.last_turn_open_ms, same.turn_ended),
            (Some(t(0)), false)
        );
        let another = turn("p2");
        assert_eq!(
            (another.last_turn_open_ms, another.turn_ended),
            (Some(t(6)), false)
        );
    }

    /// Its `claude` was killed during the call, so no result was ever written.
    #[test]
    fn a_prompt_after_a_killed_tool_call_opens_a_turn() {
        let of = |sec: i64, prompt_id: Option<&str>, meta: bool, content: serde_json::Value| {
            serde_json::json!({
                "type": "user", "timestamp": at(sec), "promptId": prompt_id, "isMeta": meta,
                "message": {"role": "user", "content": content},
            })
            .to_string()
        };
        let result = serde_json::json!([{"type": "tool_result", "content": "ok"}]);
        let opened = |later: String| {
            let records = [
                of(0, Some("p1"), false, serde_json::json!("fix the bug")),
                said(5, "tool_use"),
                of(6, Some("p1"), false, result.clone()),
                said(7, "tool_use"),
                later,
            ];
            // The window may begin after the prompt that opened the turn.
            let whole = facts(&records).last_turn_open_ms;
            (whole, facts(&records[1..]).last_turn_open_ms)
        };
        let typed = |id, meta| of(60, id, meta, serde_json::json!("go on"));
        let new = (Some(t(60)), Some(t(60)));
        let same = (Some(t(0)), None);
        assert_eq!(opened(typed(Some("p2"), false)), new);
        assert_eq!(opened(typed(Some("p1"), false)), same);
        assert_eq!(opened(typed(Some("p2"), true)), same);
        assert_eq!(opened(typed(None, false)), same);
    }

    const WAKE: &str = "<task-notification>scheduled wake-up</task-notification>";
    const SCHEDULED_WAKE: &str = "Scheduled wake-up: re-run the deploy check.";

    /// The script's `turn_cases`, translated: which record opened the newest
    /// turn, and which is the newest prompt.
    #[test]
    fn turn_openers_and_prompts_match_the_scripts_turn_cases() {
        // A wake, a peer message (meta), then a turn that injects a skill body
        // mid-turn: the peer message opened the newest turn.
        let f = facts(&[
            user(0, serde_json::json!("fix the bug"), &[]),
            said(5, "end_turn"),
            user(60, serde_json::json!(WAKE), &[]),
            said(65, "end_turn"),
            user(
                120,
                serde_json::json!(
                    "<system-reminder>The user named this session x</system-reminder>"
                ),
                &["isMeta"],
            ),
            user(
                300,
                serde_json::json!("Another Claude session sent a message: hi"),
                &["isMeta"],
            ),
            tool_call(301),
            tool_result(302),
            user(
                303,
                serde_json::json!("Base directory for this skill: /x"),
                &["isMeta"],
            ),
            said(304, "end_turn"),
        ]);
        assert_eq!(f.last_turn_open_ms, Some(t(300)));
        assert_eq!(f.last_prompt_ms, Some(t(0)));
        assert_eq!(f.last_asst_ms, Some(t(304)));

        // Nothing after the prompt opens a turn: a meta reminder, a caveat, a
        // /model answered locally, a tool result, and a compaction summary.
        let f = facts(&[
            user(0, serde_json::json!("fix the bug"), &[]),
            tool_call(10),
            tool_result(11),
            said(12, "end_turn"),
            user(
                100,
                serde_json::json!("<system-reminder>The user named this session x</system-reminder>"),
                &["isMeta"],
            ),
            user(
                125,
                serde_json::json!("Caveat: The messages below were generated by the user while running local commands."),
                &[],
            ),
            user(130, serde_json::json!("<command-name>/model</command-name>"), &[]),
            user(131, serde_json::json!("<local-command-stdout>ok"), &[]),
            user(
                200,
                serde_json::json!("Summary of the earlier conversation"),
                &["isCompactSummary"],
            ),
        ]);
        assert_eq!(f.last_turn_open_ms, Some(t(0)));
        assert_eq!(f.last_prompt_ms, Some(t(0)));

        // An interrupted turn ends there, so the wake after it opens one.
        let f = facts(&[
            user(0, serde_json::json!("fix the bug"), &[]),
            tool_call(5),
            user(
                6,
                serde_json::json!("[Request interrupted by user for tool use]"),
                &[],
            ),
            user(50, serde_json::json!(WAKE), &[]),
        ]);
        assert_eq!(f.last_turn_open_ms, Some(t(50)));
        assert_eq!(f.last_prompt_ms, Some(t(0)), "a wake is never a prompt");

        // coord's Session Bus delivery is a NON-meta system reminder, and it
        // opens a turn; it is not a prompt.
        let f = facts(&[
            user(0, serde_json::json!("fix the bug"), &[]),
            said(5, "end_turn"),
            user(
                20,
                serde_json::json!("<system-reminder>The user named this session x</system-reminder>"),
                &["isMeta"],
            ),
            user(
                60,
                serde_json::json!("<system-reminder>Session Bus ci_rework message (blocking priority). Message: check #3 went red</system-reminder>"),
                &[],
            ),
            said(65, "end_turn"),
        ]);
        assert_eq!(f.last_turn_open_ms, Some(t(60)));
        assert_eq!(f.last_prompt_ms, Some(t(0)));

        // A session's own scheduled wake is a META record: it opens a turn,
        // and is never a prompt.
        let f = facts(&[
            user(0, serde_json::json!("fix the bug"), &[]),
            said(5, "end_turn"),
            user(60, serde_json::json!(SCHEDULED_WAKE), &["isMeta"]),
            said(65, "end_turn"),
        ]);
        assert_eq!(f.last_turn_open_ms, Some(t(60)));
        assert_eq!(f.last_prompt_ms, Some(t(0)));
    }

    #[test]
    fn the_command_that_ends_claude_code_opens_no_turn() {
        let exit = "<command-name>/exit</command-name>\n            <command-message>exit</command-message>";
        let said_goodbye = "<local-command-stdout>See ya!</local-command-stdout>";
        let mut lines = vec![
            user(0, serde_json::json!("go"), &[]),
            said(5, "end_turn"),
            user(60, serde_json::json!(exit), &[]),
        ];
        for _ in 0..2 {
            let f = facts(&lines);
            assert_eq!((f.last_turn_open_ms, f.turn_ended), (Some(t(0)), true));
            assert_eq!(f.last_prompt_ms, Some(t(0)));
            lines.push(user(61, serde_json::json!(said_goodbye), &[]));
        }
        // Nor does it end one.
        let f = facts(&[
            user(0, serde_json::json!("go"), &[]),
            user(60, serde_json::json!(exit), &[]),
        ]);
        assert!(!f.turn_ended);
    }

    #[test]
    fn a_transcript_is_read_as_it_was_before_it_went_on() {
        let tmp = tempfile::tempdir().unwrap();
        let p = tmp.path().join("t.jsonl");
        let first = [user(0, serde_json::json!("go"), &[]), said(5, "end_turn")];
        write(&p, &first);
        let len = std::fs::metadata(&p).unwrap().len();
        let mut all = first.to_vec();
        all.push(user(500, serde_json::json!("and again"), &[]));
        write(&p, &all);
        assert!(!read_facts(&p, None, TAIL_WIDE).unwrap().turn_ended);
        let f = facts_before(&p, len).unwrap();
        assert_eq!((f.last_turn_open_ms, f.turn_ended), (Some(t(0)), true));

        // One line longer than the first window: the turn is behind it.
        let long = serde_json::json!({
            "type": "attachment", "timestamp": at(6), "x": "x".repeat(TAIL_WIDE as usize),
        });
        all.insert(2, long.to_string());
        write(&p, &all);
        let len = std::fs::metadata(&p).unwrap().len() - all[3].len() as u64 - 1;
        assert_eq!(facts_before(&p, len).unwrap().last_asst_ms, Some(t(5)));
        // Nothing at all, or a line that cannot be read, is no answer.
        assert_eq!(facts_before(&p, 0), None);
        write(&p, &["{cut off".to_string()]);
        assert_eq!(facts_before(&p, 9), None);
    }

    /// Phase 0 (finding `2913808f`): a compaction summary written while the
    /// session sat idle — 3284 s after its finish — is neither a prompt nor a
    /// turn opener nor assistant work.
    #[test]
    fn an_idle_compaction_summary_is_not_activity() {
        let f = facts(&[
            user(0, serde_json::json!("finish up"), &[]),
            said(30, "end_turn"),
            user(
                3284,
                serde_json::json!("This session is being continued from a previous conversation."),
                &["isCompactSummary"],
            ),
        ]);
        assert_eq!(f.last_prompt_ms, Some(t(0)));
        assert_eq!(f.last_turn_open_ms, Some(t(0)));
        assert_eq!(f.last_asst_ms, Some(t(30)));
    }

    /// A queued message is input for the session: its `enqueue` record counts
    /// as a turn opener (the conservative direction); other queue records and
    /// bookkeeping lines do not.
    #[test]
    fn a_queue_enqueue_opens_a_turn_and_bookkeeping_does_not() {
        let rec = |kind: &str, op: Option<&str>, sec: i64| {
            let mut e = serde_json::json!({"type": kind, "timestamp": at(sec)});
            if let Some(op) = op {
                e["operation"] = serde_json::json!(op);
            }
            e.to_string()
        };
        let f = facts(&[
            user(0, serde_json::json!("go"), &[]),
            said(5, "end_turn"),
            rec("last-prompt", None, 50),
            rec("queue-operation", Some("dequeue"), 60),
            rec("permission-mode", None, 70),
        ]);
        assert_eq!(f.last_turn_open_ms, Some(t(0)));
        let f = facts(&[
            user(0, serde_json::json!("go"), &[]),
            said(5, "end_turn"),
            rec("queue-operation", Some("enqueue"), 90),
        ]);
        assert_eq!(f.last_turn_open_ms, Some(t(90)));
        assert_eq!(f.last_prompt_ms, Some(t(0)));
    }

    #[test]
    fn a_partial_first_line_is_skipped_and_the_floor_is_the_oldest_time() {
        let tail = format!(
            "{}\n{}\n{}",
            "ial line with no start\"}",
            said(100, "end_turn"),
            user(200, serde_json::json!("again"), &[])
        );
        let f = facts_from_tail(&tail, false);
        assert_eq!(f.window_floor_ms, Some(t(100)));
        assert!(!f.whole_file);
        assert!(f.reaches(t(100) + 1000, 1000));
        assert!(!f.reaches(t(100) + 999, 1000));
        assert!(
            facts_from_tail("", true).reaches(0, 1000),
            "a whole file reaches everything"
        );
    }

    fn write(path: &Path, lines: &[String]) {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let mut f = std::fs::File::create(path).unwrap();
        for l in lines {
            writeln!(f, "{l}").unwrap();
        }
    }

    /// Phase 0: a migrated session with several copies is read from the copy
    /// holding the NEWEST turn — even when an older copy was written later
    /// (a migration's fresh mtime) — so a revival in the live copy is seen.
    #[test]
    fn the_newest_transcript_copy_is_the_one_read() {
        let tmp = tempfile::tempdir().unwrap();
        let sid = "d30f7c5f-0000-4000-8000-000000000001";
        let live_root = tmp.path().join(".claude-a");
        let stale_root = tmp.path().join(".claude-b");
        // The live copy: finished at 600 s, then prompted again at 4000 s.
        write(
            &live_root
                .join("projects")
                .join("p1")
                .join(format!("{sid}.jsonl")),
            &[
                user(0, serde_json::json!("work"), &[]),
                said(600, "end_turn"),
                user(4000, serde_json::json!("one more thing"), &[]),
                said(4010, "end_turn"),
            ],
        );
        // The stale copy holds only old turns, ended 34 h before the finish,
        // but is written LAST (a fresh mtime).
        write(
            &stale_root
                .join("projects")
                .join("p9")
                .join(format!("{sid}.jsonl")),
            &[
                user(-130_000, serde_json::json!("work"), &[]),
                said(-122_400, "end_turn"),
            ],
        );
        let roots = vec![stale_root.clone(), live_root.clone()];
        let copies = find_copies(&roots, sid).unwrap();
        assert_eq!(copies.len(), 2);
        let newest = newest_copy(copies).unwrap().unwrap();
        assert_eq!(newest.config_dir, live_root);
        let f = facts_for_session_in(&roots, sid, Some(t(600)), 1000).unwrap();
        assert_eq!(f.last_prompt_ms, Some(t(4000)));

        // No copy anywhere is an error, never empty facts.
        assert!(facts_for_session_in(&roots, "no-such-session", Some(0), 1000).is_err());
        // A root with no `projects` dir holds none — not an error.
        let bare = tmp.path().join(".claude-empty");
        std::fs::create_dir_all(&bare).unwrap();
        assert!(find_copies(&[bare], sid).unwrap().is_empty());
    }

    #[test]
    fn an_unchanged_file_is_served_from_the_cache_and_a_changed_one_is_reread() {
        let tmp = tempfile::tempdir().unwrap();
        let p = tmp.path().join("c.jsonl");
        write(&p, &[user(0, serde_json::json!("go"), &[])]);
        let stamp = std::fs::metadata(&p).ok().map(|m| FileStamp::of(&m));
        let first = read_facts(&p, stamp, TAIL_WIDE).unwrap();
        assert_eq!(first.last_prompt_ms, Some(t(0)));
        // Same stamp: the cached answer, even if the bytes were swapped under
        // an identical (len, mtime) — which is the cache's stated contract.
        assert_eq!(read_facts(&p, stamp, TAIL_WIDE), Some(first));
        write(
            &p,
            &[
                user(0, serde_json::json!("go"), &[]),
                user(500, serde_json::json!("and again"), &[]),
            ],
        );
        let restamped = std::fs::metadata(&p).ok().map(|m| FileStamp::of(&m));
        assert_eq!(
            read_facts(&p, restamped, TAIL_WIDE).unwrap().last_prompt_ms,
            Some(t(500))
        );
        assert!(read_facts(&tmp.path().join("gone.jsonl"), None, TAIL_WIDE).is_none());
    }

    /// A line that is not a dated record is counted, never skipped in silence:
    /// a prompt written on it would otherwise read as no prompt.
    #[test]
    fn lines_that_are_not_dated_records_are_counted() {
        let good = user(0, serde_json::json!("work"), &[]);
        let undated = serde_json::json!({
            "type": "user", "timestamp": "not a time",
            "message": {"role": "user", "content": "one more thing"},
        })
        .to_string();
        let meta = serde_json::json!({"type": "summary", "summary": "s"}).to_string();
        let tail = |lines: &[&str]| lines.join("\n");
        assert_eq!(unread_lines(&tail(&[good.as_str(), "{cut off"]), true), 1);
        assert_eq!(
            unread_lines(&tail(&[good.as_str(), undated.as_str()]), true),
            1
        );
        // A record of another type needs no timestamp; a blank line is no record.
        assert_eq!(
            unread_lines(&tail(&[good.as_str(), meta.as_str(), ""]), true),
            0
        );
        // A window that is not the whole file starts mid-line.
        assert_eq!(
            unread_lines(&tail(&["end of a cut line", good.as_str()]), false),
            0
        );
        assert_eq!(
            unread_lines(&tail(&["end of a cut line", good.as_str()]), true),
            1
        );
    }

    /// A file with a line that is not a dated record, or with no dated record
    /// at all, yields no facts: it must not answer "nothing after the finish".
    #[test]
    fn a_file_with_an_unread_line_or_no_record_yields_no_facts() {
        let tmp = tempfile::tempdir().unwrap();
        let p = tmp.path().join("u.jsonl");
        write(
            &p,
            &[
                user(0, serde_json::json!("go"), &[]),
                "{cut off".to_string(),
            ],
        );
        assert!(read_facts(&p, None, TAIL_WIDE).is_none());
        write(&p, &[]);
        assert!(read_facts(&p, None, TAIL_WIDE).is_none());
        write(&p, &[user(0, serde_json::json!("go"), &[])]);
        assert!(read_facts(&p, None, TAIL_WIDE).is_some());
    }

    /// With several copies, one that cannot be ranked makes the newest copy
    /// UNKNOWN: the ordering puts such a copy last, so an unreadable live copy
    /// would otherwise hand the read to a stale one.
    #[test]
    fn several_copies_with_one_that_cannot_be_ranked_is_an_error() {
        let tmp = tempfile::tempdir().unwrap();
        let sid = "5472e347-0000-4000-8000-000000000002";
        let a = tmp.path().join(".claude-a");
        let b = tmp.path().join(".claude-b");
        write(
            &a.join("projects").join("p1").join(format!("{sid}.jsonl")),
            &[
                user(0, serde_json::json!("work"), &[]),
                said(600, "end_turn"),
            ],
        );
        // A second copy that holds no turn at all.
        write(
            &b.join("projects").join("p2").join(format!("{sid}.jsonl")),
            &[],
        );
        let roots = vec![a.clone(), b];
        let copies = find_copies(&roots, sid).unwrap();
        assert_eq!(copies.len(), 2);
        assert!(newest_copy(copies).is_err());
        assert!(facts_for_session_in(&roots, sid, Some(t(600)), 1000).is_err());
        // One copy needs no ranking.
        let only = find_copies(&[a], sid).unwrap();
        assert_eq!(only.len(), 1);
        assert!(newest_copy(only).unwrap().is_some());
    }

    // ---- the unbalanced enqueue (Phase 81) ----------------------------------

    fn queue_op(op: &str, sec: i64) -> String {
        serde_json::json!({"type": "queue-operation", "operation": op, "timestamp": at(sec)})
            .to_string()
    }

    /// An enqueue at or after the process start is a queued notice; the same
    /// transcript with the enqueue before the start is not — the mutation
    /// partner: only the clock of one record moved.
    #[test]
    fn an_enqueue_since_the_start_is_a_queued_notice() {
        let open = [said(5, "end_turn"), queue_op("enqueue", 20)];
        assert_eq!(
            queued_input_outstanding(&open.join("\n"), true, t(10)),
            Ok(true)
        );
        assert_eq!(
            queued_input_outstanding(&open.join("\n"), true, t(20)),
            Ok(true)
        );
        assert_eq!(
            queued_input_outstanding(&open.join("\n"), true, t(21)),
            Ok(false)
        );
        let none = [said(5, "end_turn")];
        assert_eq!(
            queued_input_outstanding(&none.join("\n"), true, t(1)),
            Ok(false)
        );
    }

    /// No fixture measures how input leaves the queue, so any other queue
    /// operation since the start is UNKNOWN — never read as balancing.
    #[test]
    fn an_unmeasured_queue_operation_since_the_start_is_unknown() {
        for op in ["dequeue", "remove", "popAll", "splice"] {
            let lines = [queue_op("enqueue", 20), queue_op(op, 30)];
            assert!(
                queued_input_outstanding(&lines.join("\n"), true, t(10)).is_err(),
                "{op}"
            );
            // Before the start it belongs to an earlier process.
            assert_eq!(
                queued_input_outstanding(&lines.join("\n"), true, t(100)),
                Ok(false),
                "{op}"
            );
        }
    }

    /// Every way the reader cannot see the whole queue is UNKNOWN.
    #[test]
    fn an_unreadable_queue_is_unknown() {
        let start = t(10);
        let undated = serde_json::json!({"type": "queue-operation", "operation": "enqueue"});
        assert!(queued_input_outstanding(&undated.to_string(), true, start).is_err());
        // A window that does not reach back to the process start.
        let window = format!("partial\"}}\n{}", queue_op("enqueue", 30));
        assert!(queued_input_outstanding(&window, false, start).is_err());
        // The same window reaching back to it answers.
        let window = format!(
            "partial\"}}\n{}\n{}",
            said(5, "end_turn"),
            queue_op("enqueue", 30)
        );
        assert_eq!(queued_input_outstanding(&window, false, start), Ok(true));
    }

    #[test]
    fn the_file_reader_answers_and_a_missing_file_is_unknown() {
        let mut f = tempfile::NamedTempFile::new().unwrap();
        writeln!(f, "{}", said(5, "end_turn")).unwrap();
        writeln!(f, "{}", queue_op("enqueue", 20)).unwrap();
        f.flush().unwrap();
        assert_eq!(queued_input_outstanding_in(f.path(), t(10)), Ok(true));
        assert!(queued_input_outstanding_in(Path::new("/no/such/t.jsonl"), t(10)).is_err());
    }
}
