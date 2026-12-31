//! Did a session stop at a usage limit? Read from its transcript, not its screen.
//!
//! The screen-pattern scan (`usage_limit.rs`) is a proxy for this state, and it
//! has failed twice (plan
//! `2026-11-05-runner-terminal-pages-collide-crowd-and-overfill-and-limit-stalled-sessions-never-resume`,
//! §Why "Root cause of fix 5"): a branch build lacked the `hit your weekly limit`
//! pattern, and 43 of 103 restored parked panes never matched any pattern at
//! all. The Claude CLI records the stop itself as a structured transcript
//! entry — an assistant API-error entry carrying `isApiErrorMessage: true`,
//! `apiError: "usage_limit_reached"` and `quotaLimits.resetsAt` (seconds) —
//! followed only by non-conversational bookkeeping lines (`system`
//! `turn_duration`, `mode`, `permission-mode`, `last-prompt`, `cost-state`,
//! `tools-used`, …) and, when the CLI opens its `/rate-limit-options` menu,
//! by that local command's `user` entries, which never reach the model. That
//! entry is the state, so this module reads it.
//!
//! The read is bounded: the last [`TAIL_BYTES`] of the file, widened through
//! [`TAIL_WINDOWS`] while the window holds no conversational entry, and the
//! whole file only after that. A transcript that cannot
//! be read or parsed where the decision is made is [`LimitStopRead::Unreadable`]
//! — UNKNOWN — and never [`LimitStopRead::NotStopped`].
//!
//! A limit hit by a BACKGROUND subagent is a conversation turn only in that
//! subagent's own transcript, `<sid>/subagents/agent-*.jsonl`; the session's
//! transcript does not record it as a turn until the `/rate-limit-options`
//! menu is dismissed. So when the session's own thread did not stop, its
//! subagents' transcripts written since its last turn are read too (plan
//! Phase 3, coord finding `1776d1cf`).
//!
//! Interim arm: plan `2026-10-28-one-session-lifecycle-authority` Phase 99 (the
//! Migrator) is to carry this classifier into its `decide()`.

use std::collections::HashMap;
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;
use std::sync::Mutex;

use serde_json::Value;

/// How much of the transcript's end is read first (the plan's bound).
pub(crate) const TAIL_BYTES: u64 = 256 * 1024;

/// The tail windows tried in order before the whole file. The bookkeeping that
/// follows the deciding entry is not always short: `api-request-blob`,
/// `attachment` and `api-request-shape` lines run to hundreds of KiB, and on
/// nilan in 2026-11 about one in ten transcripts over 256 KiB had more than
/// 256 KiB after their last conversational entry (two counts: 28 of 224 and
/// 25 of 266), every one under 1 MiB. Widening in steps
/// keeps those reads bounded instead of jumping to a 5–15 MB whole-file read.
const TAIL_WINDOWS: [u64; 3] = [TAIL_BYTES, 1024 * 1024, 4 * 1024 * 1024];

/// The `apiError` value the CLI writes when an account's quota is exhausted.
const USAGE_LIMIT_API_ERROR: &str = "usage_limit_reached";

/// A session whose last conversational entry is a usage-limit stop.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct LimitStop {
    /// The error entry's `uuid`. One stop is one entry, so this is the key a
    /// caller dedups a continue on.
    pub entry_uuid: String,
    /// `quotaLimits.resetsAt`, else the same field in
    /// `apiErrorParams.rate_limit_info`, converted from seconds to milliseconds
    /// since the epoch. `None` when the entry carries no usable reset time.
    pub resets_at_ms: Option<i64>,
    /// `quotaLimits.rateLimitType` (`seven_day`, `five_hour`, …), as written,
    /// else the same field in `apiErrorParams.rate_limit_info`.
    pub rate_limit_type: Option<String>,
    /// The error entry's own `timestamp` (RFC 3339), in milliseconds since
    /// the epoch: when the session stopped. `None` when absent or unparseable.
    /// A caller compares it with a later account migration, whose carried
    /// transcript still ends at this stop.
    pub stopped_at_ms: Option<i64>,
}

/// What the transcript says about a usage-limit stop.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum LimitStopRead {
    /// The last conversational entry is a usage-limit API error.
    Stopped(LimitStop),
    /// The last conversational entry is anything else, or the transcript holds
    /// no conversational entry at all.
    NotStopped,
    /// The transcript could not be read or parsed where the decision is made.
    /// UNKNOWN: a caller must not read it as either answer.
    Unreadable(String),
}

/// Which span of the file the decision was made on. Test-visible so the
/// bounded-read property is asserted structurally, not by wall-clock alone.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ReadSpan {
    /// The last N bytes, N one of [`TAIL_WINDOWS`].
    Tail(u64),
    Whole,
}

/// Classify the session transcript at `path`, and, when the session's own
/// thread did not stop, its background subagents' transcripts beside it
/// ([`subagent_limit_stop`]). See the module docs.
pub(crate) fn transcript_limit_stop(path: &Path) -> LimitStopRead {
    let main = read_thread(path, Thread::Main);
    if !matches!(main.read, LimitStopRead::NotStopped) {
        return main.read;
    }
    // No main-thread turn, or one with no time: nothing to order a subagent
    // stop against, so the session's own read stands.
    let Some(after_ms) = main.last_turn_ms else {
        return main.read;
    };
    subagent_limit_stop(&subagents_dir(path), after_ms)
}

/// Is a "continuing automatically" usage-limit countdown ARMED on the session
/// whose transcript is at `path`? Plan `2026-10-28-one-session-lifecycle-authority`
/// Phase 81, by E-LM1's rule (Phase 8): the session is parked on a countdown
/// when its last conversational entry is a usage-limit stop
/// ([`LimitStopRead::Stopped`]), AND when a `<local-command-stdout>` notice
/// saying Claude Code "will continue automatically" sits below the last
/// conversational entry even though that entry is not a main-chain error — a
/// countdown notice with no main-chain error is a park too (finding
/// `adae09b3`'s class).
///
/// A stop is armed only until its own reset: once `now_ms` is past the stop's
/// `quotaLimits.resetsAt` plus [`super::limit_reset::LIMIT_RESET_MARGIN_MS`]
/// (the CLI's clock and ours need not agree to the second) the countdown has
/// fired or was abandoned, and the stop alone no longer arms anything. A stop
/// that records no reset time cannot be timed, so it is UNKNOWN (`Err`), and
/// a notice with no stop above it is armed (its reset is prose in the notice,
/// "at Nov 3, 9pm", not a time this reads).
///
/// **Accepted liveness cost.** The operator can cancel the countdown with Esc,
/// which writes nothing to the transcript. A pane cancelled that way still
/// reads armed here until the stop's reset passes (or, for a notice with no
/// stop, until the next conversational entry). Refusing a paste into it for
/// that long is the fail-closed direction: deferring a message is
/// recoverable, pasting into a countdown that then fires is a second prompt.
///
/// `Err` is UNKNOWN: the transcript could not be read or parsed where the
/// decision is made, or a stop carries no reset time. A caller that pastes
/// into the pane must refuse on it. Same bounded read as
/// [`transcript_limit_stop`], over the session's own transcript only: a
/// background subagent's stop is not a countdown on the pane.
pub(crate) fn transcript_countdown_armed(path: &Path, now_ms: i64) -> Result<bool, String> {
    let main = read_thread(path, Thread::Main);
    countdown_from(main.read, main.countdown_notice, now_ms)
}

/// [`transcript_countdown_armed`]'s decision over one read. Pure.
fn countdown_from(
    read: LimitStopRead,
    countdown_notice: bool,
    now_ms: i64,
) -> Result<bool, String> {
    match read {
        LimitStopRead::Stopped(stop) => match stop.resets_at_ms {
            Some(resets_at) => {
                Ok(now_ms <= resets_at.saturating_add(super::limit_reset::LIMIT_RESET_MARGIN_MS))
            }
            None => Err(format!(
                "usage-limit stop {} records no reset time, so whether its countdown is still \
                 armed is unknown",
                stop.entry_uuid
            )),
        },
        LimitStopRead::NotStopped => Ok(countdown_notice),
        LimitStopRead::Unreadable(why) => Err(why),
    }
}

/// Which thread a transcript file records. The session's own transcript
/// (`<sid>.jsonl`) is the main thread, where a subagent's entries
/// (`isSidechain: true`) are not the session's conversation. A background
/// subagent's own file (`<sid>/subagents/agent-*.jsonl`) holds nothing but
/// sidechain entries, and those ARE its conversation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Thread {
    Main,
    Subagent,
}

/// One transcript file's read: the classification, the span it was decided
/// on, the deciding entry's `timestamp` in milliseconds (`None` when no
/// entry decided, or it carries no parseable timestamp), and whether a
/// countdown notice ([`is_countdown_notice`]) sat below the deciding entry.
struct ThreadRead {
    read: LimitStopRead,
    span: ReadSpan,
    last_turn_ms: Option<i64>,
    countdown_notice: bool,
}

#[cfg(test)]
fn read_limit_stop(path: &Path) -> (LimitStopRead, ReadSpan) {
    let t = read_thread(path, Thread::Main);
    (t.read, t.span)
}

fn read_thread(path: &Path, thread: Thread) -> ThreadRead {
    let unreadable = |why: String, span: ReadSpan| ThreadRead {
        read: LimitStopRead::Unreadable(why),
        span,
        last_turn_ms: None,
        countdown_notice: false,
    };
    let mut file = match File::open(path) {
        Ok(f) => f,
        Err(e) => return unreadable(format!("cannot open transcript: {e}"), ReadSpan::Whole),
    };
    let len = match file.metadata() {
        Ok(m) => m.len(),
        Err(e) => return unreadable(format!("cannot stat transcript: {e}"), ReadSpan::Whole),
    };

    for window in TAIL_WINDOWS.into_iter().take_while(|&w| w < len) {
        // Read one byte before the tail too, to tell whether the tail starts
        // on a line boundary.
        match read_span(&mut file, len - window - 1, len) {
            Ok(bytes) => {
                // Skip through the first newline: when the byte before the
                // tail is `\n` that drops only that byte; otherwise it drops
                // the partial first line, which cannot be parsed.
                let start = bytes
                    .iter()
                    .position(|&b| b == b'\n')
                    .map_or(bytes.len(), |i| i + 1);
                match decide(&bytes[start..], thread) {
                    Decision::Decided(read, last_turn_ms, countdown_notice) => {
                        return ThreadRead {
                            read,
                            span: ReadSpan::Tail(window),
                            last_turn_ms,
                            countdown_notice,
                        }
                    }
                    // No conversational entry in this window: widen it.
                    Decision::NoConversation(_) => {}
                }
            }
            Err(e) => {
                return unreadable(
                    format!("cannot read transcript tail: {e}"),
                    ReadSpan::Tail(window),
                )
            }
        }
    }

    let bytes = match read_span(&mut file, 0, len) {
        Ok(b) => b,
        Err(e) => return unreadable(format!("cannot read transcript: {e}"), ReadSpan::Whole),
    };
    if bytes.iter().all(u8::is_ascii_whitespace) {
        return unreadable("transcript is empty".to_string(), ReadSpan::Whole);
    }
    let (read, last_turn_ms, countdown_notice) = match decide(&bytes, thread) {
        Decision::Decided(read, last_turn_ms, notice) => (read, last_turn_ms, notice),
        // Every line parsed and none is a conversational entry: the session
        // never exchanged a turn, so it did not stop at a limit.
        Decision::NoConversation(notice) => (LimitStopRead::NotStopped, None, notice),
    };
    ThreadRead {
        read,
        span: ReadSpan::Whole,
        last_turn_ms,
        countdown_notice,
    }
}

// ── Background subagents' transcripts (plan 2026-11-05 Phase 3) ─────────────

/// `<dir>/<sid>.jsonl` → `<dir>/<sid>/subagents`.
fn subagents_dir(transcript: &Path) -> std::path::PathBuf {
    transcript.with_extension("").join("subagents")
}

/// The session's background subagents' stop, read when its own thread reads
/// [`LimitStopRead::NotStopped`] (coord finding `1776d1cf`).
///
/// A limit hit by a background subagent is a conversation turn only in that
/// subagent's `<sid>/subagents/agent-*.jsonl`. The session's own transcript
/// records it only as a `queue-operation` line until its `/rate-limit-options`
/// menu is dismissed (coord finding `1776d1cf`, merytshost 2026-11-12,
/// session `fbb6a935`; the same shape read on nilan for this change on
/// 2026-11-17, session `82ef8b01` under `~/.claude-ben`: its last main-thread
/// turn 04:48:19Z, a subagent's stop 05:02:38Z, recorded in the fixtures). A subagent stop decides here only when it is
/// LATER than the session's last main-thread turn: a stop the session has
/// already answered, or that came before its latest turn, is history.
///
/// A subagent file whose mtime is not past that turn cannot hold a later entry
/// and is not opened, so the read stays bounded by the files written since.
/// A main-thread read that is [`LimitStopRead::Unreadable`] stays UNKNOWN, and
/// so does a subagent file written since that cannot be read, unless another
/// subagent's later stop decides. `after_ms` is the session's last
/// main-thread turn.
fn subagent_limit_stop(dir: &Path, after_ms: i64) -> LimitStopRead {
    let entries = match std::fs::read_dir(dir) {
        Ok(e) => e,
        // No background subagent ever ran: there is no `<sid>/subagents`
        // directory. ENOTDIR says the same thing one level up: `<sid>` is not
        // a directory (a transcript with no `.jsonl` extension, or a stray
        // file of that name), so nothing can be listed under it either.
        Err(e)
            if matches!(
                e.kind(),
                std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
            ) =>
        {
            return LimitStopRead::NotStopped
        }
        Err(e) => {
            return LimitStopRead::Unreadable(format!("cannot list subagent transcripts: {e}"))
        }
    };
    let mut latest: Option<LimitStop> = None;
    let mut unreadable: Option<String> = None;
    for entry in entries.flatten() {
        let path = entry.path();
        let is_agent_transcript = path
            .file_name()
            .and_then(|n| n.to_str())
            .is_some_and(|n| n.starts_with("agent-") && n.ends_with(".jsonl"));
        if !is_agent_transcript {
            continue;
        }
        let modified_ms = entry
            .metadata()
            .and_then(|m| m.modified())
            .ok()
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .and_then(|d| i64::try_from(d.as_millis()).ok());
        if modified_ms.is_some_and(|m| m <= after_ms) {
            continue;
        }
        match read_thread(&path, Thread::Subagent).read {
            LimitStopRead::Stopped(stop) => {
                let later = stop.stopped_at_ms.is_some_and(|t| t > after_ms);
                let latest_ms = latest.as_ref().and_then(|l| l.stopped_at_ms);
                if later && stop.stopped_at_ms > latest_ms {
                    latest = Some(stop);
                }
            }
            LimitStopRead::NotStopped => {}
            LimitStopRead::Unreadable(why) => {
                unreadable.get_or_insert_with(|| {
                    format!("subagent transcript {}: {why}", path.display())
                });
            }
        }
    }
    match (latest, unreadable) {
        (Some(stop), _) => LimitStopRead::Stopped(stop),
        (None, Some(why)) => LimitStopRead::Unreadable(why),
        (None, None) => LimitStopRead::NotStopped,
    }
}

/// Bytes `offset..end` of `file`. Bounded at the `end` measured once, so a
/// transcript the CLI is still appending to is read as one snapshot: the
/// window stays its nominal size, and only a line already partial at that
/// moment can read as `Unreadable`.
fn read_span(file: &mut File, offset: u64, end: u64) -> std::io::Result<Vec<u8>> {
    file.seek(SeekFrom::Start(offset))?;
    let mut buf = Vec::new();
    file.take(end - offset).read_to_end(&mut buf)?;
    Ok(buf)
}

enum Decision {
    /// The read, the deciding entry's timestamp (milliseconds), and whether a
    /// countdown notice ([`is_countdown_notice`]) sat below that entry.
    Decided(LimitStopRead, Option<i64>, bool),
    /// No conversational entry; whether a countdown notice was passed over.
    NoConversation(bool),
}

/// A local command's output announcing the usage-limit countdown: "Claude
/// Code will continue automatically at …".
///
/// Anchored on the CLI's own phrasing as measured (nilan, session `b9e123f1`;
/// `RATE_LIMIT_OPTIONS_TAIL` in the tests): the output OPENS with
/// [`COUNTDOWN_NOTICE`]. Prose that merely mentions continuing automatically
/// anywhere else in a local command's output is not the notice.
fn is_countdown_notice(entry: &Value) -> bool {
    entry
        .get("message")
        .and_then(|m| m.get("content"))
        .and_then(Value::as_str)
        .and_then(|c| c.trim_start().strip_prefix("<local-command-stdout>"))
        .is_some_and(|out| out.trim_start().starts_with(COUNTDOWN_NOTICE))
}

/// How the CLI's countdown notice begins, verbatim.
const COUNTDOWN_NOTICE: &str = "Claude Code will continue automatically at ";

/// Walk `bytes` from the end and decide on the last conversational entry of
/// `thread`.
fn decide(bytes: &[u8], thread: Thread) -> Decision {
    // Lines are decoded one at a time, as they are visited: a bad byte above
    // the deciding entry does not make the read UNKNOWN, one at or below it
    // does.
    // A final newline ends the last line; it does not start an empty one, so
    // line numbers in the reasons below count real lines from the end.
    // A subagent's transcript is often still being appended: a final line
    // with no newline yet is a write in progress, not a corrupt record, so it
    // is left out and the entry above it decides.
    // A final line that already parses is complete, newline or not.
    let unterminated_start = match bytes.iter().rposition(|&b| b == b'\n') {
        Some(last_nl) => last_nl + 1,
        None => 0,
    };
    let partial_tail = thread == Thread::Subagent
        && unterminated_start < bytes.len()
        && serde_json::from_slice::<Value>(&bytes[unterminated_start..]).is_err();
    let bytes = if partial_tail {
        &bytes[..unterminated_start]
    } else {
        bytes
    };
    let bytes = bytes.strip_suffix(b"\n").unwrap_or(bytes);
    // Set once a local command's output has been passed over, so the
    // `<command-name>` entry that ran it is passed over too (see
    // [`local_command_part`]).
    let mut in_local_command = false;
    // Set once a countdown notice has been passed over below the deciding
    // entry.
    let mut countdown_notice = false;
    for (from_end, raw) in bytes.split(|&b| b == b'\n').rev().enumerate() {
        let line = match std::str::from_utf8(raw) {
            Ok(l) => l.trim(),
            Err(e) => {
                return Decision::Decided(
                    LimitStopRead::Unreadable(format!(
                        "transcript line {} from the end is not UTF-8: {e}",
                        from_end + 1
                    )),
                    None,
                    countdown_notice,
                )
            }
        };
        if line.is_empty() {
            continue;
        }
        let entry: Value = match serde_json::from_str(line) {
            Ok(v) => v,
            // A line that does not parse may be the entry that decides (a
            // truncated final write, a corrupt record): that is UNKNOWN.
            Err(e) => {
                return Decision::Decided(
                    LimitStopRead::Unreadable(format!(
                        "transcript line {} from the end does not parse: {e}",
                        from_end + 1
                    )),
                    None,
                    countdown_notice,
                )
            }
        };
        if !is_conversational(&entry, thread) {
            continue;
        }
        match local_command_part(&entry) {
            Some(LocalCommandPart::Output) => {
                in_local_command = true;
                countdown_notice |= is_countdown_notice(&entry);
                continue;
            }
            Some(LocalCommandPart::Caveat) => continue,
            Some(LocalCommandPart::Invocation) if in_local_command => {
                in_local_command = false;
                continue;
            }
            Some(LocalCommandPart::Invocation) | None => {}
        }
        return Decision::Decided(
            classify(&entry),
            entry_timestamp_ms(&entry),
            countdown_notice,
        );
    }
    Decision::NoConversation(countdown_notice)
}

/// The pieces of a LOCAL slash command the CLI records as main-thread `user`
/// entries. A local command (`/rate-limit-options`, which the CLI opens by
/// itself on a limit stop; `/model`, …) runs in the CLI and never reaches the
/// model, so it neither answers nor clears the stop above it. Measured shape
/// (nilan, session `b9e123f1`, a seven-day stop parked on the menu): after
/// the error entry come an `isMeta` `<local-command-caveat>` entry, a
/// `<command-name>/rate-limit-options</command-name>` entry and a
/// `<local-command-stdout>Claude Code will continue automatically at …`
/// entry, then end of file.
enum LocalCommandPart {
    /// `<local-command-caveat>`: always local.
    Caveat,
    /// `<local-command-stdout>` / `<local-command-stderr>`: always local.
    Output,
    /// `<command-name>`: local only when its output follows it. A slash
    /// command that IS sent to the model writes no local output, so it stays
    /// conversational and decides the read.
    Invocation,
}

fn local_command_part(entry: &Value) -> Option<LocalCommandPart> {
    if entry.get("type").and_then(Value::as_str) != Some("user") {
        return None;
    }
    let content = entry
        .get("message")
        .and_then(|m| m.get("content"))
        .and_then(Value::as_str)?
        .trim_start();
    if content.starts_with("<local-command-caveat>") {
        Some(LocalCommandPart::Caveat)
    } else if content.starts_with("<local-command-stdout>")
        || content.starts_with("<local-command-stderr>")
    {
        Some(LocalCommandPart::Output)
    } else if content.starts_with("<command-name>") {
        Some(LocalCommandPart::Invocation)
    } else {
        None
    }
}

/// A `user` or `assistant` entry of `thread`. `system`, `summary`,
/// `last-prompt`, `cost-state`, `tools-used` and the other bookkeeping types
/// are not, and in the main thread neither is a subagent's
/// (`isSidechain: true`) entry.
fn is_conversational(entry: &Value, thread: Thread) -> bool {
    let kind = entry.get("type").and_then(Value::as_str);
    if !matches!(kind, Some("user") | Some("assistant")) {
        return false;
    }
    thread == Thread::Subagent || entry.get("isSidechain").and_then(Value::as_bool) != Some(true)
}

/// An entry's `timestamp` (RFC 3339) in milliseconds since the epoch.
fn entry_timestamp_ms(entry: &Value) -> Option<i64> {
    entry
        .get("timestamp")
        .and_then(Value::as_str)
        .and_then(|t| chrono::DateTime::parse_from_rfc3339(t).ok())
        .map(|t| t.timestamp_millis())
}

fn classify(entry: &Value) -> LimitStopRead {
    let is_limit_stop = entry.get("type").and_then(Value::as_str) == Some("assistant")
        && entry.get("isApiErrorMessage").and_then(Value::as_bool) == Some(true)
        && entry.get("apiError").and_then(Value::as_str) == Some(USAGE_LIMIT_API_ERROR);
    if !is_limit_stop {
        return LimitStopRead::NotStopped;
    }
    let Some(entry_uuid) = entry.get("uuid").and_then(Value::as_str) else {
        // A stop with no identity cannot be continued exactly once.
        return LimitStopRead::Unreadable("usage-limit stop entry carries no uuid".to_string());
    };
    // The CLI writes the same limit twice. `quotaLimits` is read first, and
    // each field missing there is taken from the error's own parameters.
    let copies = [
        entry.get("quotaLimits"),
        entry
            .get("apiErrorParams")
            .and_then(|p| p.get("rate_limit_info")),
    ];
    let resets_at_ms = copies.into_iter().flatten().find_map(|limit| {
        let at = limit.get("resetsAt")?;
        at.as_i64()
            .or_else(|| at.as_f64().map(|f| f as i64))?
            .checked_mul(1000)
    });
    let rate_limit_type = copies
        .into_iter()
        .flatten()
        .find_map(|limit| limit.get("rateLimitType").and_then(Value::as_str))
        .map(str::to_string);
    let stopped_at_ms = entry_timestamp_ms(entry);
    LimitStopRead::Stopped(LimitStop {
        entry_uuid: entry_uuid.to_string(),
        resets_at_ms,
        rate_limit_type,
        stopped_at_ms,
    })
}

// ── The park list (plan 2026-11-05 Phase 2) ──────────────────────────────────
//
// A session that stopped at a usage limit and cannot be continued or migrated
// yet is PARKED here until a due time, and the scan loop re-hands it to
// `account_migration::handle_usage_limit_hint` once that time has passed
// (Phase 3 drains it). In memory only, on purpose: it is not durable state. A
// restart loses it, and the next process re-derives a park from each
// transcript that still ends at its stop. The migration stamp the handler reads
// is on the session's lifecycle record, so a migrated session whose continue
// nudge never landed is still told from a fresh stop after a restart.

/// One parked session.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Park {
    pub terminal_id: String,
    pub claude_session_id: String,
    /// When the session is due to be handed back to the handler, in
    /// milliseconds since the epoch.
    pub due_at_ms: i64,
}

/// The parks, keyed by terminal: one pane has one pending re-entry.
#[derive(Debug, Default)]
pub(crate) struct ParkList {
    by_terminal: HashMap<String, Park>,
    /// The stop (its entry uuid) and reason last REPORTED for each terminal's
    /// park. Kept when a due park is taken, so a pane re-parked for the same
    /// stop and reason on every re-entry (a probe that keeps failing) reports
    /// once, not each time. Another stop on the same pane is news.
    reported: HashMap<String, (String, &'static str)>,
}

impl ParkList {
    /// Park `terminal_id` until `due_at_ms`. A second park of the same
    /// terminal replaces the first: the newest decision about a pane is the
    /// one that holds.
    /// Returns whether the park is worth reporting: the terminal was last
    /// reported for another stop (`entry_uuid`) or reason, or never.
    pub(crate) fn park(
        &mut self,
        terminal_id: &str,
        claude_session_id: &str,
        entry_uuid: &str,
        due_at_ms: i64,
        reason: &'static str,
    ) -> bool {
        self.by_terminal.insert(
            terminal_id.to_string(),
            Park {
                terminal_id: terminal_id.to_string(),
                claude_session_id: claude_session_id.to_string(),
                due_at_ms,
            },
        );
        let reporting = (entry_uuid.to_string(), reason);
        self.reported
            .insert(terminal_id.to_string(), reporting.clone())
            != Some(reporting)
    }

    /// Remove and return at most `max` of the parks due at `now_ms`, oldest
    /// due first. The rest stay parked, still due, for a later take.
    pub(crate) fn take_due(&mut self, now_ms: i64, max: usize) -> Vec<Park> {
        let mut due: Vec<&Park> = self
            .by_terminal
            .values()
            .filter(|p| p.due_at_ms <= now_ms)
            .collect();
        due.sort_by(|a, b| {
            a.due_at_ms
                .cmp(&b.due_at_ms)
                .then_with(|| a.terminal_id.cmp(&b.terminal_id))
        });
        let ids: Vec<String> = due
            .into_iter()
            .take(max)
            .map(|p| p.terminal_id.clone())
            .collect();
        ids.iter()
            .filter_map(|id| self.by_terminal.remove(id))
            .collect()
    }

    /// Enrol `terminal_id` as due at `due_at_ms` unless it is already
    /// parked: a park the handler decided keeps its own due time. Reports
    /// nothing (the handler reports what it decides when the entry comes
    /// due). Returns whether it was enrolled.
    pub(crate) fn enrol(
        &mut self,
        terminal_id: &str,
        claude_session_id: &str,
        due_at_ms: i64,
    ) -> bool {
        if self.by_terminal.contains_key(terminal_id) {
            return false;
        }
        self.by_terminal.insert(
            terminal_id.to_string(),
            Park {
                terminal_id: terminal_id.to_string(),
                claude_session_id: claude_session_id.to_string(),
                due_at_ms,
            },
        );
        true
    }

    /// Drop every park, and reported reason, of a terminal not in `live`: a
    /// closed pane has nothing to re-enter.
    pub(crate) fn retain_live(&mut self, live: &std::collections::HashSet<&str>) {
        self.by_terminal.retain(|id, _| live.contains(id.as_str()));
        self.reported.retain(|id, _| live.contains(id.as_str()));
    }

    /// Drop `terminal_id`'s pending park and its reported reason: its stop
    /// was answered (a continue reached the pane, or the session was already
    /// working), so a due re-entry would only re-read a session no longer
    /// stopped, and a later stop's park is news again.
    pub(crate) fn forget(&mut self, terminal_id: &str) {
        self.by_terminal.remove(terminal_id);
        self.reported.remove(terminal_id);
    }

    /// [`Self::forget`], unless `in_flight` says a mover holds the session
    /// parked there: that park is kept, and `true` returned.
    pub(crate) fn forget_unless(
        &mut self,
        terminal_id: &str,
        in_flight: impl Fn(&str) -> bool,
    ) -> bool {
        let held = self
            .by_terminal
            .get(terminal_id)
            .is_some_and(|park| in_flight(&park.claude_session_id));
        if !held {
            self.forget(terminal_id);
        }
        held
    }

    /// The park on `terminal_id`, if any.
    #[cfg_attr(not(test), expect(dead_code, reason = "read by tests"))]
    pub(crate) fn get(&self, terminal_id: &str) -> Option<&Park> {
        self.by_terminal.get(terminal_id)
    }
}

/// The process's park list.
static PARKS: Mutex<Option<ParkList>> = Mutex::new(None);

/// Run `f` on the process's park list.
pub(crate) fn with_parks<T>(f: impl FnOnce(&mut ParkList) -> T) -> T {
    let mut guard = PARKS.lock().unwrap_or_else(|e| e.into_inner());
    f(guard.get_or_insert_with(ParkList::default))
}

/// Park `terminal_id` until `due_at_ms` on the process's park list; whether
/// to report it ([`ParkList::park`]).
pub(crate) fn park(
    terminal_id: &str,
    claude_session_id: &str,
    entry_uuid: &str,
    due_at_ms: i64,
    reason: &'static str,
) -> bool {
    with_parks(|parks| {
        parks.park(
            terminal_id,
            claude_session_id,
            entry_uuid,
            due_at_ms,
            reason,
        )
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use std::time::{Duration, Instant};

    /// A seven-day stop: a user prompt, an assistant reply, the usage-limit
    /// API-error entry, then only bookkeeping lines (`system` `turn_duration`
    /// first, as in all 49 jan transcripts the plan measured on merytshost). The error entry's field
    /// set and the trailing line types (`tools-used`, `file-history-snapshot`,
    /// `api-request-blob`, `api-request`, `attachment`, then the plan's
    /// `mode` … `cost-state` list) are copied from a real main-thread stop on
    /// nilan (`~/.claude-hotmail`, session `4ebed30f`, CLI 2.1.318,
    /// 2026-11-05); ids, text and times are edited.
    const SEVEN_DAY_STOP: &str = include_str!("fixtures/limit_stop/seven_day_stop.jsonl");
    /// The same shape on the five-hour window.
    const FIVE_HOUR_STOP: &str = include_str!("fixtures/limit_stop/five_hour_stop.jsonl");

    /// A monthly spend-limit stop: the error entry's fields as recorded on
    /// 2026-11-12 (CLI 2.1.322), with the seven-day fixture's ids and times.
    const SPEND_LIMIT_STOP: &str = include_str!("fixtures/limit_stop/spend_limit_stop.jsonl");

    const SEVEN_DAY_UUID: &str = "7c1d2e3f-4a5b-4c6d-8e7f-90a1b2c3d4e5";
    /// 2026-11-03T20:00:00Z, jan's reset as the plan records it.
    const SEVEN_DAY_RESETS_AT_MS: i64 = 1_793_736_000_000;

    fn write_transcript(body: &[u8]) -> tempfile::NamedTempFile {
        let mut f = tempfile::NamedTempFile::new().expect("tempfile");
        f.write_all(body).expect("write");
        f.flush().expect("flush");
        f
    }

    fn read(body: &str) -> LimitStopRead {
        let f = write_transcript(body.as_bytes());
        transcript_limit_stop(f.path())
    }

    fn assistant_text(uuid: &str, text: &str) -> String {
        serde_json::json!({
            "parentUuid": null, "isSidechain": false, "type": "assistant", "uuid": uuid,
            "timestamp": "2026-11-02T16:31:00.000Z",
            "message": {"role": "assistant", "model": "claude-opus-4-1",
                        "content": [{"type": "text", "text": text}]}
        })
        .to_string()
    }

    #[test]
    fn a_seven_day_stop_followed_by_bookkeeping_reads_stopped() {
        assert_eq!(
            read(SEVEN_DAY_STOP),
            LimitStopRead::Stopped(LimitStop {
                entry_uuid: SEVEN_DAY_UUID.to_string(),
                resets_at_ms: Some(SEVEN_DAY_RESETS_AT_MS),
                rate_limit_type: Some("seven_day".to_string()),
                // 2026-11-02T16:29:41Z, the error entry's own timestamp.
                stopped_at_ms: Some(1_793_636_981_000),
            })
        );
        // The fixture really does end in non-conversational lines: the last
        // line is `tools-used`, so a last-LINE reader cannot pass this test.
        let last = SEVEN_DAY_STOP.trim_end().lines().last().unwrap();
        assert!(last.contains("\"type\":\"tools-used\""), "{last}");
    }

    #[test]
    fn a_five_hour_stop_reads_stopped() {
        assert_eq!(
            read(FIVE_HOUR_STOP),
            LimitStopRead::Stopped(LimitStop {
                entry_uuid: "5f0e1d2c-3b4a-4958-8776-655443322110".to_string(),
                // 2026-11-02T21:00:00Z
                resets_at_ms: Some(1_793_653_200_000),
                rate_limit_type: Some("five_hour".to_string()),
                // 2026-11-02T18:37:12Z
                stopped_at_ms: Some(1_793_644_632_000),
            })
        );
    }

    /// The seven-day fixture's error entry with `edit` applied, alone.
    fn edited_stop(edit: impl FnOnce(&mut Value)) -> LimitStop {
        let line = SEVEN_DAY_STOP
            .lines()
            .find(|l| l.contains("usage_limit_reached"))
            .unwrap();
        let mut entry: Value = serde_json::from_str(line).unwrap();
        edit(&mut entry);
        match read(&format!("{entry}\n")) {
            LimitStopRead::Stopped(stop) => stop,
            other => panic!("expected a stop, got {other:?}"),
        }
    }

    /// A limit recorded only in the error's own parameters is still read, field
    /// by field, and `quotaLimits` wins where both carry one.
    #[test]
    fn a_stop_missing_from_quota_limits_is_read_from_the_error_params() {
        let only_params = edited_stop(|e| {
            e.as_object_mut().unwrap().remove("quotaLimits");
        });
        assert_eq!(only_params.resets_at_ms, Some(SEVEN_DAY_RESETS_AT_MS));
        assert_eq!(only_params.rate_limit_type.as_deref(), Some("seven_day"));
        let one_field = edited_stop(|e| {
            e["quotaLimits"] = serde_json::json!({"rateLimitType": "five_hour"});
        });
        assert_eq!(one_field.resets_at_ms, Some(SEVEN_DAY_RESETS_AT_MS));
        assert_eq!(one_field.rate_limit_type.as_deref(), Some("five_hour"));
        let neither = edited_stop(|e| {
            e["quotaLimits"] = Value::Null;
            e["apiErrorParams"] = serde_json::json!({});
        });
        assert_eq!(
            (neither.resets_at_ms, neither.rate_limit_type),
            (None, None)
        );
    }

    /// The spend-limit stop as this fleet has recorded it (72 of 72 in 45
    /// days): `seven_day` with a reset ahead. So it is parked until then, not
    /// continued into a limit that still holds.
    #[test]
    fn a_spend_limit_stop_carries_its_reset_and_waits_for_it() {
        use crate::terminal::limit_reset as lr;
        let LimitStopRead::Stopped(stop) = read(SPEND_LIMIT_STOP) else {
            panic!("the spend stop reads as a stop");
        };
        assert_eq!(stop.resets_at_ms, Some(SEVEN_DAY_RESETS_AT_MS));
        assert_eq!(stop.rate_limit_type.as_deref(), Some("seven_day"));
        let action = lr::decide(&lr::HintInputs {
            finished: false,
            read: LimitStopRead::Stopped(stop),
            probe: lr::ProbeVerdict {
                unknown: false,
                known_exhausted: false,
                resets_at_ms: None,
            },
            now_ms: BEFORE_RESET_MS,
            auto_migrate: true,
            auto_continue: true,
            config_dir_count: 2,
            migrated_at_ms: None,
            continue_after_migration: true,
        });
        assert!(
            matches!(action, lr::LimitAction::Park { due_at_ms, .. } if due_at_ms > SEVEN_DAY_RESETS_AT_MS),
            "{action:?}"
        );
    }

    #[test]
    fn a_stop_followed_by_a_user_prompt_is_not_stopped() {
        let user = serde_json::json!({
            "parentUuid": SEVEN_DAY_UUID, "isSidechain": false, "type": "user",
            "uuid": "aaaaaaaa-0000-4000-8000-000000000001",
            "message": {"role": "user", "content": "continue"}
        });
        let body = format!("{SEVEN_DAY_STOP}{user}\n");
        assert_eq!(read(&body), LimitStopRead::NotStopped);
    }

    #[test]
    fn an_assistant_reply_quoting_the_banner_is_not_stopped() {
        let quote = assistant_text(
            "bbbbbbbb-0000-4000-8000-000000000002",
            "The pane read \"You've hit your weekly limit · resets Nov 3, 9pm\".",
        );
        let body = format!(
            "{}\n{quote}\n{}\n",
            SEVEN_DAY_STOP.lines().next().unwrap(),
            r#"{"type":"system","subtype":"turn_duration","durationMs":4200,"isSidechain":false}"#
        );
        assert_eq!(read(&body), LimitStopRead::NotStopped);
    }

    #[test]
    fn a_sidechain_limit_error_under_a_main_thread_reply_is_not_stopped() {
        let error_line = SEVEN_DAY_STOP
            .lines()
            .find(|l| l.contains("usage_limit_reached"))
            .unwrap();
        let mut sidechain: Value = serde_json::from_str(error_line).unwrap();
        sidechain["isSidechain"] = Value::Bool(true);
        let main_reply = assistant_text("cccccccc-0000-4000-8000-000000000003", "All done.");
        let body = format!("{main_reply}\n{sidechain}\n");
        assert_eq!(read(&body), LimitStopRead::NotStopped);
    }

    /// The real menu-parked shape (nilan, session `b9e123f1`, ids edited): the
    /// CLI opens `/rate-limit-options` itself after the stop and records it as
    /// three main-thread `user` entries. They are local, so the stop decides.
    /// Mutation partner for "count every `user` entry".
    #[test]
    fn a_stop_parked_on_the_rate_limit_options_menu_reads_stopped() {
        let body = format!("{SEVEN_DAY_STOP}{RATE_LIMIT_OPTIONS_TAIL}");
        assert_eq!(
            read(&body),
            LimitStopRead::Stopped(LimitStop {
                entry_uuid: SEVEN_DAY_UUID.to_string(),
                resets_at_ms: Some(SEVEN_DAY_RESETS_AT_MS),
                rate_limit_type: Some("seven_day".to_string()),
                // 2026-11-02T16:29:41Z, the error entry's own timestamp.
                stopped_at_ms: Some(1_793_636_981_000),
            })
        );
    }

    /// A `<command-name>` entry with no local output after it was sent to the
    /// model: it is conversational, so the session moved on from the stop.
    #[test]
    fn a_model_bound_slash_command_after_a_stop_is_not_stopped() {
        let invocation = RATE_LIMIT_OPTIONS_TAIL.lines().nth(1).unwrap();
        assert!(
            invocation.contains("<command-name>/rate-limit-options"),
            "{invocation}"
        );
        let sent = invocation.replace("/rate-limit-options", "/implement-plan");
        let body = format!("{SEVEN_DAY_STOP}{sent}\n");
        assert_eq!(read(&body), LimitStopRead::NotStopped);
        // Local output ABOVE a later model-bound invocation does not hide it.
        let out = RATE_LIMIT_OPTIONS_TAIL.lines().nth(2).unwrap();
        let body = format!("{SEVEN_DAY_STOP}{out}\n{sent}\n");
        assert_eq!(read(&body), LimitStopRead::NotStopped);
    }

    /// The three `user` entries the CLI writes when it opens the
    /// `/rate-limit-options` menu, as measured on nilan (session `b9e123f1`,
    /// CLI-written texts verbatim; ids, times and the reset text edited).
    const RATE_LIMIT_OPTIONS_TAIL: &str = concat!(
        r#"{"parentUuid":"7c1d2e3f-4a5b-4c6d-8e7f-90a1b2c3d4e5","isSidechain":false,"promptId":"p-1","type":"user","message":{"role":"user","content":"<local-command-caveat>The command below was run directly in Claude Code, not sent to you as a request, and its output goes straight to the user. It's recorded here as context for later messages.</local-command-caveat>"},"isMeta":true,"uuid":"e1000000-0000-4000-8000-000000000001","timestamp":"2026-11-02T16:31:05.000Z","userType":"external","entrypoint":"cli","cwd":"/w","sessionId":"s","version":"2.1.318","gitBranch":"main"}"#,
        "\n",
        r#"{"parentUuid":"e1000000-0000-4000-8000-000000000001","isSidechain":false,"promptId":"p-1","type":"user","message":{"role":"user","content":"<command-name>/rate-limit-options</command-name>\n            <command-message>rate-limit-options</command-message>\n            <command-args></command-args>"},"uuid":"e1000000-0000-4000-8000-000000000002","timestamp":"2026-11-02T16:31:05.001Z","userType":"external","entrypoint":"cli","cwd":"/w","sessionId":"s","version":"2.1.318","gitBranch":"main"}"#,
        "\n",
        r#"{"parentUuid":"e1000000-0000-4000-8000-000000000002","isSidechain":false,"promptId":"p-1","type":"user","message":{"role":"user","content":"<local-command-stdout>Claude Code will continue automatically at Nov 3, 9pm. Keep this session open; it may still pause for permission prompts. Press esc to cancel the wait.</local-command-stdout>"},"uuid":"e1000000-0000-4000-8000-000000000003","timestamp":"2026-11-02T16:31:05.002Z","userType":"external","entrypoint":"cli","cwd":"/w","sessionId":"s","version":"2.1.318","gitBranch":"main"}"#,
        "\n",
    );

    /// Mutation partner for "accept any `isApiErrorMessage`".
    #[test]
    fn a_non_limit_api_error_is_not_stopped() {
        let error_line = SEVEN_DAY_STOP
            .lines()
            .find(|l| l.contains("usage_limit_reached"))
            .unwrap();
        let mut overloaded: Value = serde_json::from_str(error_line).unwrap();
        overloaded["apiError"] = Value::String("overloaded_error".to_string());
        overloaded["error"] = Value::String("server_error".to_string());
        let body = format!("{overloaded}\n");
        assert_eq!(read(&body), LimitStopRead::NotStopped);
    }

    /// The seven-day fixture's usage-limit error entry, for single-field edits.
    fn seven_day_error_entry() -> Value {
        let line = SEVEN_DAY_STOP
            .lines()
            .find(|l| l.contains("usage_limit_reached"))
            .unwrap();
        serde_json::from_str(line).unwrap()
    }

    #[test]
    fn a_limit_error_not_flagged_as_an_api_error_is_not_stopped() {
        let mut entry = seven_day_error_entry();
        entry["isApiErrorMessage"] = Value::Bool(false);
        assert_eq!(read(&format!("{entry}\n")), LimitStopRead::NotStopped);
        entry.as_object_mut().unwrap().remove("isApiErrorMessage");
        assert_eq!(read(&format!("{entry}\n")), LimitStopRead::NotStopped);
    }

    #[test]
    fn a_user_entry_carrying_the_limit_fields_is_not_stopped() {
        let mut entry = seven_day_error_entry();
        entry["type"] = Value::String("user".to_string());
        assert_eq!(read(&format!("{entry}\n")), LimitStopRead::NotStopped);
    }

    /// A stop with no `uuid` cannot be continued exactly once: UNKNOWN.
    #[test]
    fn a_limit_stop_without_a_uuid_is_unreadable() {
        let mut entry = seven_day_error_entry();
        entry.as_object_mut().unwrap().remove("uuid");
        assert_eq!(
            read(&format!("{entry}\n")),
            LimitStopRead::Unreadable("usage-limit stop entry carries no uuid".to_string())
        );
    }

    #[test]
    fn a_limit_stop_recorded_in_neither_copy_has_no_reset_time() {
        let mut entry = seven_day_error_entry();
        entry.as_object_mut().unwrap().remove("quotaLimits");
        entry.as_object_mut().unwrap().remove("apiErrorParams");
        assert_eq!(
            read(&format!("{entry}\n")),
            LimitStopRead::Stopped(LimitStop {
                entry_uuid: SEVEN_DAY_UUID.to_string(),
                resets_at_ms: None,
                rate_limit_type: None,
                stopped_at_ms: Some(1_793_636_981_000),
            })
        );
    }

    #[test]
    fn a_stop_with_no_timestamp_has_no_stop_time() {
        let mut entry = seven_day_error_entry();
        entry.as_object_mut().unwrap().remove("timestamp");
        assert!(matches!(
            read(&format!("{entry}\n")),
            LimitStopRead::Stopped(LimitStop {
                stopped_at_ms: None,
                ..
            })
        ));
    }

    #[test]
    fn a_fractional_reset_time_truncates_and_a_non_numeric_one_is_absent() {
        let mut entry = seven_day_error_entry();
        // Unusable, so the fraction below can only come from `quotaLimits`.
        entry["apiErrorParams"]["rate_limit_info"]["resetsAt"] = Value::String("soon".to_string());
        entry["quotaLimits"]["resetsAt"] = serde_json::json!(1_793_736_000.7);
        assert!(matches!(
            read(&format!("{entry}\n")),
            LimitStopRead::Stopped(LimitStop {
                resets_at_ms: Some(SEVEN_DAY_RESETS_AT_MS),
                ..
            })
        ));
        entry["quotaLimits"]["resetsAt"] = Value::String("soon".to_string());
        assert!(matches!(
            read(&format!("{entry}\n")),
            LimitStopRead::Stopped(LimitStop {
                resets_at_ms: None,
                ..
            })
        ));
    }

    /// A bad byte above the deciding entry does not make the read UNKNOWN.
    #[test]
    fn a_non_utf8_line_above_the_deciding_entry_is_not_read() {
        let mut body = b"{\"type\":\"user\",\"x\":\"\xff\"}\n".to_vec();
        body.extend_from_slice(SEVEN_DAY_STOP.as_bytes());
        let f = write_transcript(&body);
        assert!(matches!(
            transcript_limit_stop(f.path()),
            LimitStopRead::Stopped(ref s) if s.entry_uuid == SEVEN_DAY_UUID
        ));
    }

    #[test]
    fn an_empty_file_is_unreadable() {
        assert!(matches!(read(""), LimitStopRead::Unreadable(_)));
        assert!(matches!(read("\n\n  \n"), LimitStopRead::Unreadable(_)));
    }

    #[test]
    fn a_truncated_final_line_is_unreadable() {
        let mut body = SEVEN_DAY_STOP.to_string();
        body.push_str(r#"{"type":"assistant","isSidechain":false,"uuid":"dd"#);
        assert!(matches!(read(&body), LimitStopRead::Unreadable(_)));
        // The same partial line, newline-terminated, is still line 1 from the
        // end: the final newline does not count as an empty line.
        body.push('\n');
        assert!(matches!(
            read(&body),
            LimitStopRead::Unreadable(ref why) if why.starts_with("transcript line 1 from the end")
        ));
    }

    #[test]
    fn a_non_utf8_file_is_unreadable() {
        let mut body = SEVEN_DAY_STOP.as_bytes().to_vec();
        body.extend_from_slice(b"{\"type\":\"user\",\"x\":\"\xff\xfe\"}\n");
        let f = write_transcript(&body);
        assert!(matches!(
            transcript_limit_stop(f.path()),
            LimitStopRead::Unreadable(_)
        ));
    }

    #[test]
    fn a_missing_file_is_unreadable() {
        let dir = tempfile::tempdir().unwrap();
        assert!(matches!(
            transcript_limit_stop(&dir.path().join("absent.jsonl")),
            LimitStopRead::Unreadable(_)
        ));
    }

    #[test]
    fn a_transcript_with_no_conversation_is_not_stopped() {
        let body = SEVEN_DAY_STOP
            .lines()
            .filter(|l| !l.contains("\"type\":\"user\"") && !l.contains("\"type\":\"assistant\""))
            .collect::<Vec<_>>()
            .join("\n");
        assert_eq!(read(&body), LimitStopRead::NotStopped);
    }

    /// A 40 MB transcript is decided on its 256 KiB tail. The structural span
    /// assertion is the bound; the wall-clock one is a generous backstop.
    #[test]
    fn a_forty_megabyte_transcript_is_decided_on_its_tail() {
        let filler = assistant_text("eeeeeeee-0000-4000-8000-000000000004", &"x".repeat(4096));
        let mut body = String::with_capacity(41 * 1024 * 1024);
        while body.len() < 40 * 1024 * 1024 {
            body.push_str(&filler);
            body.push('\n');
        }
        body.push_str(SEVEN_DAY_STOP);
        let f = write_transcript(body.as_bytes());
        assert!(f.as_file().metadata().unwrap().len() >= 40 * 1024 * 1024);

        let started = Instant::now();
        let (read, span) = read_limit_stop(f.path());
        let elapsed = started.elapsed();
        assert_eq!(span, ReadSpan::Tail(TAIL_BYTES));
        assert!(matches!(read, LimitStopRead::Stopped(ref s) if s.entry_uuid == SEVEN_DAY_UUID));
        assert!(elapsed < Duration::from_secs(10), "took {elapsed:?}");
    }

    /// A tail that starts exactly on a line boundary keeps its first line.
    #[test]
    fn a_tail_starting_on_a_line_boundary_keeps_its_first_line() {
        let pad = format!(
            "{{\"type\":\"cost-state\",\"pad\":\"{}\"}}\n",
            "y".repeat(1024)
        );
        let mut prefix = String::new();
        while prefix.len() < 4096 {
            prefix.push_str(&pad);
        }
        // The deciding entry alone, padded with trailing spaces so the whole
        // tail is exactly TAIL_BYTES and starts at its first byte.
        let entry = seven_day_error_entry().to_string();
        let tail = format!(
            "{entry}{}\n",
            " ".repeat(TAIL_BYTES as usize - entry.len() - 1)
        );
        assert_eq!(tail.len() as u64, TAIL_BYTES);
        let f = write_transcript(format!("{prefix}{tail}").as_bytes());
        let (read, span) = read_limit_stop(f.path());
        assert_eq!(span, ReadSpan::Tail(TAIL_BYTES));
        assert!(matches!(read, LimitStopRead::Stopped(ref s) if s.entry_uuid == SEVEN_DAY_UUID));
    }

    /// `filler` repeated until it is at least `bytes` long.
    fn conversation_of(bytes: usize) -> String {
        let filler = assistant_text("eeeeeeee-0000-4000-8000-000000000005", &"z".repeat(4096));
        let mut body = String::with_capacity(bytes + filler.len() + 1);
        while body.len() < bytes {
            body.push_str(&filler);
            body.push('\n');
        }
        body
    }

    /// The measured shape: an `attachment` line (`isSidechain: false`) of more
    /// than 256 KiB after the stop. The first window holds no conversational
    /// entry, so the read widens to 1 MiB and still decides `Stopped`.
    #[test]
    fn a_stop_under_a_large_attachment_widens_the_window() {
        let big = format!("\"stdout\":\"{}\"", "x".repeat(300 * 1024));
        assert_eq!(SEVEN_DAY_STOP.matches("\"stdout\":\"\"").count(), 1);
        let stop = SEVEN_DAY_STOP.replace("\"stdout\":\"\"", &big);
        let body = format!("{}{stop}", conversation_of(2 * 1024 * 1024));
        let f = write_transcript(body.as_bytes());
        let (read, span) = read_limit_stop(f.path());
        assert_eq!(span, ReadSpan::Tail(1024 * 1024));
        assert!(matches!(read, LimitStopRead::Stopped(ref s) if s.entry_uuid == SEVEN_DAY_UUID));
    }

    /// A tail of nothing but bookkeeping falls back to the whole file.
    #[test]
    fn a_tail_with_no_conversation_falls_back_to_the_whole_file() {
        let mut body = String::from(SEVEN_DAY_STOP);
        let pad = format!(
            "{{\"type\":\"cost-state\",\"pad\":\"{}\"}}\n",
            "y".repeat(1024)
        );
        while (body.len() as u64) < TAIL_BYTES * 2 {
            body.push_str(&pad);
        }
        // The tail offset lands inside a pad line, so the partial-line drop
        // is exercised by construction, not by chance.
        let offset = body.len() - TAIL_BYTES as usize;
        assert_ne!(body.as_bytes()[offset - 1], b'\n');
        let f = write_transcript(body.as_bytes());
        let (read, span) = read_limit_stop(f.path());
        assert_eq!(span, ReadSpan::Whole);
        assert!(matches!(read, LimitStopRead::Stopped(ref s) if s.entry_uuid == SEVEN_DAY_UUID));
    }

    // ── Background subagents (plan 2026-11-05 Phase 3) ───────────────────────

    /// A background subagent's stop: its own transcript holds sidechain entries
    /// only and ends at the limit error. The field set is copied from nilan
    /// (`~/.claude-ben`, session `82ef8b01`, subagent `ad3de550`, CLI 2.1.322,
    /// 2026-11-12); ids and text are edited.
    const SUBAGENT_STOP: &str = include_str!("fixtures/limit_stop/subagent_stop.jsonl");
    /// Its parent session: the last main-thread turn at 04:48:19Z, then only
    /// bookkeeping, including the queued notice that quotes the limit.
    const SUBAGENT_PARENT: &str = include_str!("fixtures/limit_stop/subagent_parent.jsonl");
    const SUBAGENT_STOP_UUID: &str = "5a000004-0000-4000-8000-000000000004";
    /// 2026-11-12T05:02:38.041Z.
    const SUBAGENT_STOPPED_AT_MS: i64 = 1_794_459_758_041;

    /// A session dir: `<dir>/<sid>.jsonl` holding `main`, and each
    /// `(name, body)` under `<dir>/<sid>/subagents/`.
    fn session(main: &str, subagents: &[(&str, &str)]) -> (tempfile::TempDir, std::path::PathBuf) {
        let dir = tempfile::tempdir().expect("tempdir");
        let sid = "0f1e2d3c-4b5a-4968-8776-655443322110";
        let main_path = dir.path().join(format!("{sid}.jsonl"));
        std::fs::write(&main_path, main).expect("write main");
        if !subagents.is_empty() {
            let sub = dir.path().join(sid).join("subagents");
            std::fs::create_dir_all(&sub).expect("mkdir");
            for (name, body) in subagents {
                std::fs::write(sub.join(name), body).expect("write subagent");
            }
        }
        (dir, main_path)
    }

    /// `SUBAGENT_PARENT` with one more main-thread reply at `timestamp`.
    fn parent_replying_at(timestamp: &str) -> String {
        let reply = serde_json::json!({
            "parentUuid": "6b000002-0000-4000-8000-000000000002", "isSidechain": false,
            "type": "assistant", "uuid": "6b000009-0000-4000-8000-000000000009",
            "timestamp": timestamp,
            "message": {"role": "assistant", "model": "claude-opus-5-5",
                        "content": [{"type": "text", "text": "The survey failed; resuming it."}]}
        });
        format!("{SUBAGENT_PARENT}{reply}\n")
    }

    #[test]
    fn a_background_subagent_stop_after_the_last_main_turn_reads_stopped() {
        let (_dir, main) = session(
            SUBAGENT_PARENT,
            &[
                ("agent-a0c1d2e3f4a5b6c7d.jsonl", SUBAGENT_STOP),
                (
                    "agent-a0c1d2e3f4a5b6c7d.meta.json",
                    "{\"agentType\":\"general-purpose\"}",
                ),
            ],
        );
        assert_eq!(
            transcript_limit_stop(&main),
            LimitStopRead::Stopped(LimitStop {
                entry_uuid: SUBAGENT_STOP_UUID.to_string(),
                resets_at_ms: Some(1_795_032_000_000),
                rate_limit_type: Some("seven_day".to_string()),
                stopped_at_ms: Some(SUBAGENT_STOPPED_AT_MS),
            })
        );
        // The main thread alone does not read the stop: it is not a turn there.
        assert_eq!(read_limit_stop(&main).0, LimitStopRead::NotStopped);
    }

    /// The two readers part here: re-entry wants the subagent's stop, while the
    /// paste arm asks only whether the PANE is parked on a countdown. The time
    /// is inside the subagent stop's own window, so a read that took it for the
    /// pane's stop would answer armed.
    #[test]
    fn a_background_subagent_stop_does_not_arm_the_panes_countdown() {
        let (_dir, main) = session(
            SUBAGENT_PARENT,
            &[("agent-a0c1d2e3f4a5b6c7d.jsonl", SUBAGENT_STOP)],
        );
        assert!(matches!(
            transcript_limit_stop(&main),
            LimitStopRead::Stopped(_)
        ));
        assert_eq!(
            transcript_countdown_armed(&main, SUBAGENT_STOPPED_AT_MS),
            Ok(false)
        );
    }

    #[test]
    fn a_subagent_stop_before_the_last_main_turn_is_history() {
        let (_dir, main) = session(
            &parent_replying_at("2026-11-12T19:44:21.998Z"),
            &[("agent-a0c1d2e3f4a5b6c7d.jsonl", SUBAGENT_STOP)],
        );
        assert_eq!(transcript_limit_stop(&main), LimitStopRead::NotStopped);
    }

    #[test]
    fn a_subagent_that_continued_after_its_stop_is_not_stopped() {
        let resumed = serde_json::json!({
            "parentUuid": SUBAGENT_STOP_UUID, "isSidechain": true, "agentId": "a0c1d2e3f4a5b6c7d",
            "type": "assistant", "uuid": "5a000005-0000-4000-8000-000000000005",
            "timestamp": "2026-11-18T20:05:00.000Z",
            "message": {"role": "assistant", "content": [{"type": "text", "text": "Two PRs touch it."}]}
        });
        let body = format!("{SUBAGENT_STOP}{resumed}\n");
        let (_dir, main) = session(SUBAGENT_PARENT, &[("agent-a0c1d2e3f4a5b6c7d.jsonl", &body)]);
        assert_eq!(transcript_limit_stop(&main), LimitStopRead::NotStopped);
    }

    #[test]
    fn the_main_threads_own_stop_decides_before_any_subagent() {
        let (_dir, main) = session(
            SEVEN_DAY_STOP,
            &[("agent-a0c1d2e3f4a5b6c7d.jsonl", SUBAGENT_STOP)],
        );
        assert!(matches!(
            transcript_limit_stop(&main),
            LimitStopRead::Stopped(ref s) if s.entry_uuid == SEVEN_DAY_UUID
        ));
    }

    #[test]
    fn the_latest_of_two_later_subagent_stops_decides() {
        let earlier = SUBAGENT_STOP
            .replace(SUBAGENT_STOP_UUID, "5a0000ee-0000-4000-8000-0000000000ee")
            .replace("2026-11-12T05:02:38.041Z", "2026-11-12T04:59:00.000Z");
        let (_dir, main) = session(
            SUBAGENT_PARENT,
            &[
                ("agent-b0000000000000001.jsonl", &earlier),
                ("agent-a0c1d2e3f4a5b6c7d.jsonl", SUBAGENT_STOP),
            ],
        );
        assert!(matches!(
            transcript_limit_stop(&main),
            LimitStopRead::Stopped(ref s) if s.entry_uuid == SUBAGENT_STOP_UUID
        ));
    }

    #[test]
    fn an_unreadable_subagent_file_written_since_the_last_turn_is_unknown() {
        let (_dir, main) = session(
            SUBAGENT_PARENT,
            &[(
                "agent-a0c1d2e3f4a5b6c7d.jsonl",
                "{\"type\":\"assistant\",\"isSide\n",
            )],
        );
        assert!(matches!(
            transcript_limit_stop(&main),
            LimitStopRead::Unreadable(ref why) if why.contains("subagent transcript")
        ));
    }

    #[test]
    fn a_complete_subagent_stop_whose_newline_has_not_landed_reads_stopped() {
        let body = SUBAGENT_STOP.trim_end();
        let (_dir, main) = session(SUBAGENT_PARENT, &[("agent-a0c1d2e3f4a5b6c7d.jsonl", body)]);
        assert!(matches!(
            transcript_limit_stop(&main),
            LimitStopRead::Stopped(ref s) if s.entry_uuid == SUBAGENT_STOP_UUID
        ));
    }

    #[test]
    fn a_subagent_line_still_being_written_is_left_out() {
        // The stop, then the start of a line the CLI has not finished: the
        // partial line is a write in progress, and the stop above decides.
        let body = format!("{SUBAGENT_STOP}{{\"type\":\"api-request\",\"sessi");
        let (_dir, main) = session(SUBAGENT_PARENT, &[("agent-a0c1d2e3f4a5b6c7d.jsonl", &body)]);
        assert!(matches!(
            transcript_limit_stop(&main),
            LimitStopRead::Stopped(ref s) if s.entry_uuid == SUBAGENT_STOP_UUID
        ));
    }

    #[test]
    fn a_session_dir_that_is_a_file_means_no_subagents() {
        // `<sid>` beside `<sid>.jsonl` is a FILE here, so listing
        // `<sid>/subagents` fails with ENOTDIR: there are no subagent
        // transcripts, and the session's own read (a reply) stands.
        let dir = tempfile::tempdir().expect("tempdir");
        let sid = "0f1e2d3c-4b5a-4968-8776-655443322110";
        let main = dir.path().join(format!("{sid}.jsonl"));
        std::fs::write(&main, SUBAGENT_PARENT).expect("write main");
        std::fs::write(dir.path().join(sid), "not a directory").expect("write file");
        assert_eq!(transcript_limit_stop(&main), LimitStopRead::NotStopped);
    }

    #[test]
    fn a_subagent_file_not_written_since_the_last_turn_is_not_opened() {
        let (dir, main) = session(
            SUBAGENT_PARENT,
            &[("agent-a0c1d2e3f4a5b6c7d.jsonl", "not json at all")],
        );
        // Last written 2026-11-12T04:00:00Z, before the 04:48:19Z main turn:
        // it cannot hold a later entry, so its garbage is never read.
        let old = std::time::UNIX_EPOCH + Duration::from_secs(1_794_456_000);
        std::fs::File::options()
            .write(true)
            .open(dir.path().join(
                "0f1e2d3c-4b5a-4968-8776-655443322110/subagents/agent-a0c1d2e3f4a5b6c7d.jsonl",
            ))
            .and_then(|f| f.set_modified(old))
            .expect("set mtime");
        assert_eq!(transcript_limit_stop(&main), LimitStopRead::NotStopped);
    }

    // ── The park list (plan 2026-11-05 Phase 2) ──────────────────────────────

    #[test]
    fn a_park_is_due_at_its_time_and_not_before() {
        let mut parks = ParkList::default();
        parks.park("t1", "s1", "stop-1", 1_000, "not-yet-reset");
        assert!(parks.take_due(999, usize::MAX).is_empty());
        assert_eq!(
            parks.take_due(1_000, usize::MAX),
            vec![Park {
                terminal_id: "t1".to_string(),
                claude_session_id: "s1".to_string(),
                due_at_ms: 1_000,
            }]
        );
        assert!(parks.get("t1").is_none());
    }

    #[test]
    fn due_parks_come_out_oldest_first_and_a_repark_replaces() {
        let mut parks = ParkList::default();
        parks.park("t2", "s2", "stop-1", 2_000, "not-yet-reset");
        parks.park("t1", "s1", "stop-1", 3_000, "not-yet-reset");
        parks.park("t1", "s1", "stop-1", 1_000, "not-yet-reset");
        parks.park("t3", "s3", "stop-1", 9_000, "not-yet-reset");
        let due: Vec<(String, i64)> = parks
            .take_due(5_000, usize::MAX)
            .into_iter()
            .map(|p| (p.terminal_id, p.due_at_ms))
            .collect();
        assert_eq!(
            due,
            vec![("t1".to_string(), 1_000), ("t2".to_string(), 2_000)]
        );
        assert_eq!(parks.get("t3").map(|p| p.due_at_ms), Some(9_000));
    }

    #[test]
    fn a_park_reports_once_per_reason_even_across_a_drain() {
        let mut parks = ParkList::default();
        assert!(parks.park("t1", "s1", "stop-1", 1_000, "probe-unknown"));
        assert!(!parks.park("t1", "s1", "stop-1", 2_000, "probe-unknown"));
        // Taken by the re-entry and parked again for the same reason: quiet.
        assert_eq!(parks.take_due(5_000, usize::MAX).len(), 1);
        assert!(!parks.park("t1", "s1", "stop-1", 6_000, "probe-unknown"));
        // A new reason is reported.
        assert!(parks.park("t1", "s1", "stop-1", 7_000, "not-yet-reset"));
        assert!(parks.park("t2", "s2", "stop-1", 7_000, "not-yet-reset"));
        // Once its stop is answered, the pane's park and reason are gone.
        parks.forget("t1");
        assert!(parks.get("t1").is_none());
        assert!(parks.park("t1", "s1", "stop-1", 9_000, "not-yet-reset"));
    }

    #[test]
    fn a_second_stop_on_one_terminal_is_reported() {
        let mut parks = ParkList::default();
        assert!(parks.park("t1", "s1", "stop-1", 1_000, "not-yet-reset"));
        assert!(!parks.park("t1", "s1", "stop-1", 2_000, "not-yet-reset"));
        // The next limit on the same pane, parked for the same reason.
        assert!(parks.park("t1", "s1", "stop-2", 3_000, "not-yet-reset"));
        assert!(!parks.park("t1", "s1", "stop-2", 4_000, "not-yet-reset"));
    }

    /// The missing-record arm's keep: a mover holding the parked session (a
    /// migration proving the resumed pane) leaves the old pane's park alone.
    #[test]
    fn a_park_whose_session_is_being_moved_survives_the_missing_record() {
        let mut parks = ParkList::default();
        parks.park("t1", "s1", "stop-1", 1_000, "not-yet-reset");
        assert!(parks.forget_unless("t1", |sid| sid == "s1"));
        assert_eq!(parks.get("t1").map(|p| p.due_at_ms), Some(1_000));
        assert!(!parks.forget_unless("t1", |_| false));
        assert!(parks.get("t1").is_none());
        // No park, nothing to ask about.
        assert!(!parks.forget_unless("t9", |_| panic!("no park on t9")));
    }

    // ---- the armed countdown (lifecycle plan Phase 81) ---------------------

    /// An hour before the seven-day fixture's reset.
    const BEFORE_RESET_MS: i64 = SEVEN_DAY_RESETS_AT_MS - 3_600_000;

    fn countdown(body: &str) -> Result<bool, String> {
        countdown_at(body, BEFORE_RESET_MS)
    }

    fn countdown_at(body: &str, now_ms: i64) -> Result<bool, String> {
        let f = write_transcript(body.as_bytes());
        transcript_countdown_armed(f.path(), now_ms)
    }

    /// A stop is armed until its reset (plus the margin) and not after it —
    /// the mutation partner: the same transcript, only the clock moved.
    #[test]
    fn a_stop_past_its_reset_is_not_armed() {
        let margin = super::super::limit_reset::LIMIT_RESET_MARGIN_MS;
        assert_eq!(
            countdown_at(SEVEN_DAY_STOP, SEVEN_DAY_RESETS_AT_MS + margin),
            Ok(true)
        );
        assert_eq!(
            countdown_at(SEVEN_DAY_STOP, SEVEN_DAY_RESETS_AT_MS + margin + 1),
            Ok(false)
        );
    }

    /// A stop that records no reset time cannot be timed: UNKNOWN.
    #[test]
    fn a_stop_without_a_reset_time_is_an_unknown_countdown() {
        let error_line = SEVEN_DAY_STOP
            .lines()
            .find(|l| l.contains("usage_limit_reached"))
            .unwrap();
        let mut entry: Value = serde_json::from_str(error_line).unwrap();
        entry.as_object_mut().unwrap().remove("quotaLimits");
        entry.as_object_mut().unwrap().remove("apiErrorParams");
        assert!(countdown(&format!("{entry}\n")).is_err());
    }

    /// Only output that OPENS with the CLI's notice is the notice: the same
    /// words later in a local command's output are not. Mutation partner for a
    /// bare `contains("continue automatically")`.
    #[test]
    fn only_the_cli_s_own_notice_phrasing_arms_a_countdown() {
        let reply = assistant_text("eeeeeeee-0000-4000-8000-000000000005", "Done.");
        let tail = RATE_LIMIT_OPTIONS_TAIL.replace(
            "<local-command-stdout>Claude Code will continue automatically at",
            "<local-command-stdout>Model set. It will not continue automatically at",
        );
        assert_ne!(tail, RATE_LIMIT_OPTIONS_TAIL);
        assert_eq!(countdown(&format!("{reply}\n{tail}")), Ok(false));
        assert_eq!(
            countdown(&format!("{reply}\n{RATE_LIMIT_OPTIONS_TAIL}")),
            Ok(true)
        );
    }

    /// A stop is armed, parked on its menu or not; the same stop answered by
    /// a prompt is not (the mutation partner: one more line flips it).
    #[test]
    fn a_limit_stop_arms_the_countdown_and_a_later_prompt_disarms_it() {
        assert_eq!(
            countdown(&format!("{SEVEN_DAY_STOP}{RATE_LIMIT_OPTIONS_TAIL}")),
            Ok(true)
        );
        assert_eq!(countdown(SEVEN_DAY_STOP), Ok(true));
        let user = serde_json::json!({
            "isSidechain": false, "type": "user", "uuid": "u-1",
            "message": {"role": "user", "content": "continue"}
        });
        assert_eq!(
            countdown(&format!(
                "{SEVEN_DAY_STOP}{RATE_LIMIT_OPTIONS_TAIL}{user}\n"
            )),
            Ok(false)
        );
    }

    /// E-LM1: a countdown notice with NO main-chain error above it (the error
    /// was a subagent's, or never written) is still an armed countdown.
    /// Mutation partner: the same transcript without the notice is not armed.
    #[test]
    fn a_countdown_notice_with_no_main_chain_error_is_armed() {
        let reply = assistant_text("dddddddd-0000-4000-8000-000000000004", "Working on it.");
        assert_eq!(
            countdown(&format!("{reply}\n{RATE_LIMIT_OPTIONS_TAIL}")),
            Ok(true)
        );
        assert_eq!(countdown(&format!("{reply}\n")), Ok(false));
    }

    /// A transcript that cannot be read is UNKNOWN, never "not armed".
    #[test]
    fn an_unreadable_transcript_is_an_unknown_countdown() {
        assert!(countdown("").is_err());
        assert!(countdown("{\"type\":\"assistant\",").is_err());
        assert!(transcript_countdown_armed(Path::new("/no/such/transcript.jsonl"), 0).is_err());
    }
}
