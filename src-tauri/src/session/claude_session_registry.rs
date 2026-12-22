//! Reader for **Claude Code's own live-session registry** — the authoritative
//! source for the name an operator sees in a session window and in `/resume`.
//!
//! Claude Code writes one JSON file per running interactive process:
//!
//! ```text
//! <config_dir>/sessions/<pid>.json
//! {"pid":2804,"sessionId":"b770ae37-…","cwd":"D:\\qontinui-root",
//!  "startedAt":1784712055852,"version":"2.1.217","peerProtocol":1,
//!  "kind":"interactive","entrypoint":"cli",
//!  "name":"per-agent coord-mcp proxy","status":"idle",
//!  "updatedAt":…,"statusUpdatedAt":…}
//! ```
//!
//! `name` is *exactly* the window/`/resume` string. Verified against
//! operator-supplied ground truth on 2026-07-23.
//!
//! # Why this module exists (and why the sibling readers are not enough)
//!
//! [`super::past_sessions`] derives a `resume_name` by scraping the transcript
//! (last `/rename` custom-title → `ai-title` → auto-summary →
//! first-user-message preview → registry title). Measured against this
//! registry on 2026-07-23 that
//! derivation was wrong on both axes:
//!
//! | | |
//! |---|---|
//! | sessions in Claude's registry | 80 |
//! | known to the runner's lifecycle store | 33 |
//! | of those 33, name matched the window name | **11** |
//!
//! The transcript preview is simply a *different string* from the window name
//! (`"PR qontinui/qontinui-coord#1151 just merged…"` vs `"qontinui-coord-73"`),
//! so no amount of fallback-chain tuning reconciles them. Read the registry.
//!
//! # Scope and limits
//!
//! - **Live processes only.** Claude Code removes the file when a process
//!   exits, so this answers "what is open right now" and says nothing about
//!   already-dead sessions. That is the right shape for the write-down →
//!   rebuild → resume loop; use `past_sessions` for history.
//! - **A session id may have several live processes.** 22 of 80 did at time of
//!   writing, each carrying its own auto-generated `<dir>-<2hex>` name. The
//!   registry is keyed by PID, so this reader returns one entry per *process*
//!   and lets the caller collapse by `session_id` if it wants.
//! - **Liveness is re-checked here.** A crashed process cannot clean up after
//!   itself, so an entry whose PID is absent from the live process table is
//!   dropped rather than reported as open.
//! - **An unlistable account is reported, not skipped.** A
//!   `<config_dir>/sessions` that exists and cannot be listed hides live
//!   sessions, so [`read_live_sessions`] names it ([`LiveSessions::unlistable`])
//!   and a caller that reads a missing row as "not live" refuses the read
//!   ([`LiveSessions::complete`]). Only an ABSENT dir is an account with
//!   nothing open.

use std::collections::{HashMap, HashSet};
use std::path::Path;

use serde::{Deserialize, Serialize};

use super::claude_activity::{list_sessions_dir, SessionsListing, UnlistableSessionsDir};
use super::past_sessions::{account_from_config_dir, PastSessionAccount};

/// Raw on-disk shape of `<config_dir>/sessions/<pid>.json`.
///
/// Only the fields this reader needs are modelled; Claude Code adds others
/// (`version`, `peerProtocol`, `peerFeatures`, `messagingSocketPath`, …) that
/// are deliberately ignored so a new key in a future CLI release cannot break
/// deserialization.
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
struct RegistryFile {
    pid: u32,
    session_id: String,
    /// Absent on very old CLI builds (or a registry write we caught before the
    /// field landed). Such a row is degraded for DISPLAY but its `sessionId` +
    /// `pid` still prove liveness, so [`parse_registry_file`] KEEPS it with an
    /// empty name rather than dropping it — silently removing a live id from
    /// the liveness oracle would let the restore path respawn (fork) it.
    name: Option<String>,
    /// How Claude Code arrived at `name`. `"derived"` means *it* invented the
    /// name from the cwd (`qontinui-root-ec`, `qontinui-coord-88`) and `"auto"`
    /// that it generated a title; `"user"`, or an **absent** key on older CLIs,
    /// means an operator `/rename` (or a launch-time name) supplied it.
    ///
    /// Kept `Option` + `serde(default)` because most rows omit it entirely (12
    /// of the 17 named rows on the operator's box on 2026-07-28), and because a
    /// future CLI may add further variants. Consumers classify it with
    /// `session_lifecycle_store::is_claude_chosen_name_source`.
    #[serde(default)]
    name_source: Option<String>,
    cwd: Option<String>,
    #[serde(default)]
    kind: Option<String>,
    #[serde(default)]
    status: Option<String>,
    #[serde(default)]
    started_at: Option<i64>,
    #[serde(default)]
    updated_at: Option<i64>,
    /// When `status` last changed (epoch ms). NOT a liveness clock: it moves
    /// on status changes only. The session census takes liveness from the last
    /// turn line's own timestamp instead — not even from transcript mtime,
    /// which coord finding `124c0ce9` measured moving without turns. Carried
    /// for the session census only.
    ///
    /// The four census-only fields below are LENIENT ([`lenient_ms`],
    /// [`lenient_string`]): a type the CLI changes in a future release reads
    /// as `None` for that field, never as a parse failure — which would drop
    /// the WHOLE row from every registry reader, the restore path's liveness
    /// oracle included.
    #[serde(default, deserialize_with = "lenient_ms")]
    status_updated_at: Option<i64>,
    /// Process start token (a string: `/proc/<pid>/stat` field 22 on Linux),
    /// the pid-reuse discriminator beside `pid`.
    #[serde(default, deserialize_with = "lenient_string")]
    proc_start: Option<String>,
    /// `cli`, `sdk-ts`, … — how the process was launched.
    #[serde(default, deserialize_with = "lenient_string")]
    entrypoint: Option<String>,
    /// `<tmux session>:@<window>.%<pane>` when the CLI runs inside tmux.
    #[serde(default, deserialize_with = "lenient_string")]
    tmux: Option<String>,
}

/// String, or a number rendered as one; any other JSON type is `None`.
fn lenient_string<'de, D>(d: D) -> Result<Option<String>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    Ok(match serde_json::Value::deserialize(d)? {
        serde_json::Value::String(s) => Some(s),
        serde_json::Value::Number(n) => Some(n.to_string()),
        _ => None,
    })
}

/// Epoch ms as an integer, a float (truncated) or a numeric string; any other
/// value is `None`.
fn lenient_ms<'de, D>(d: D) -> Result<Option<i64>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    Ok(match serde_json::Value::deserialize(d)? {
        serde_json::Value::Number(n) => n.as_i64().or_else(|| n.as_f64().map(|f| f as i64)),
        serde_json::Value::String(s) => s.trim().parse::<i64>().ok(),
        _ => None,
    })
}

/// One live Claude Code process, as the operator sees it.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LiveClaudeSession {
    /// The `--resume` key.
    pub session_id: String,
    /// The name shown in the session window and in `/resume`. Ground truth.
    /// Empty when the registry file carried no `name` (very old CLI builds) —
    /// the row is still a LIVE session and must count for liveness; display
    /// callers substitute a placeholder.
    pub name: String,
    /// Provenance of [`Self::name`], verbatim from the registry file
    /// (`nameSource`). `Some("derived")` marks Claude Code's own
    /// `<dir>-<2hex>` auto-derivation, which is *weaker* than the names the
    /// runner's other surfaces already show — callers must not let such a name
    /// preempt an existing one. `None` (the common case) and any other value
    /// mean the name is operator-chosen and should win.
    ///
    /// Deliberately **not** filtered here: [`read_live_sessions`] is also the
    /// backing read for the `/copy-names` listing, which wants every live
    /// session regardless of provenance. The precedence decision belongs at the
    /// display site.
    pub name_source: Option<String>,
    /// OS process id that reported this entry.
    pub pid: u32,
    /// Account + CLI wrapper derived from the owning config dir.
    pub account: PastSessionAccount,
    /// Working directory the process was launched in. Forward slashes, so the
    /// value drops straight into a shell command on Windows.
    pub working_dir: String,
    /// Claude Code's self-reported status (`idle` / `busy` / `waiting` / …).
    pub status: String,
    /// `interactive` for real windows.
    pub kind: String,
    pub started_at: i64,
    pub updated_at: i64,
    /// Registry `statusUpdatedAt` (epoch ms), when present. See
    /// `RegistryFile::status_updated_at` — never a liveness clock.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub status_updated_at: Option<i64>,
    /// Registry `procStart`, verbatim, when present.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub proc_start: Option<String>,
    /// Registry `entrypoint`, verbatim, when present.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub entrypoint: Option<String>,
    /// Registry `tmux` locator, verbatim, when present.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tmux: Option<String>,
    /// Ready-to-run, from the shared
    /// [`crate::session::session_ledger::resume_command_for`]:
    /// `cd "<dir>" && CLAUDE_CONFIG_DIR="<config>" claude --resume <id>`, the
    /// config dir being the one this registry file lives under.
    ///
    /// `None` when the row carries no `cwd` (or a path that cannot be quoted
    /// safely): the `cd` is **not** cosmetic — Claude Code scopes sessions by
    /// project directory, so a resume from the wrong cwd does not find the
    /// session — and the line is omitted rather than guessed.
    pub resume_command: Option<String>,
}

impl LiveClaudeSession {
    /// Project this live row into the durable-record identity overlay (D1).
    ///
    /// The one place the live→durable field mapping lives, so the confirmation
    /// hook and the liveness poll cannot drift apart on it.
    ///
    /// A NAMELESS row (old CLI builds write no `name`) contributes neither
    /// `session_name` nor `name_source`: it is still a live session and still
    /// carries a real account, but claiming a provenance for a name that does
    /// not exist would be an invented value. The account is always contributed
    /// — it is derived from the owning config dir, which is always known here.
    pub fn identity_update(
        &self,
    ) -> crate::session::session_lifecycle_store::SessionIdentityUpdate {
        use crate::session::session_lifecycle_store::{durable_name_source, SessionIdentityUpdate};
        let named = !self.name.trim().is_empty();
        SessionIdentityUpdate {
            account_label: Some(self.account.label.clone()),
            account_wrapper: Some(self.account.wrapper.clone()),
            session_name: named.then(|| self.name.clone()),
            name_source: named.then(|| durable_name_source(self.name_source.as_deref())),
            ..Default::default()
        }
    }
}

/// Parse one registry file's bytes. Returns `None` only when the JSON is
/// malformed or carries no usable `sessionId` — nothing to be live *as*.
///
/// A row WITHOUT a `name` is kept (empty-string name): this reader doubles as
/// the restore path's liveness oracle, and for that purpose a sessionId-bearing
/// row with a live pid IS a live session regardless of what it is called.
/// Dropping it would silently remove a live id from the oracle and let the
/// restore path respawn — fork — that session. Display callers (`/copy-names`)
/// substitute a placeholder for the empty name.
fn parse_registry_file(bytes: &str, config_dir: &Path) -> Option<LiveClaudeSession> {
    let raw: RegistryFile = serde_json::from_str(bytes).ok()?;
    let name = raw.name.unwrap_or_default();
    if raw.session_id.is_empty() {
        return None;
    }
    let account = account_from_config_dir(config_dir.to_str());
    // Normalize separators so the emitted `cd` works verbatim in the POSIX-ish
    // shells the operator pastes into (Git Bash, the runner's own PTY).
    let working_dir = raw.cwd.unwrap_or_default().replace('\\', "/");
    let resume_command = crate::session::session_ledger::resume_command_for(
        Some(working_dir.as_str()),
        config_dir.to_str(),
        &raw.session_id,
    );
    Some(LiveClaudeSession {
        session_id: raw.session_id,
        name,
        name_source: raw.name_source,
        pid: raw.pid,
        account,
        working_dir,
        status: raw.status.unwrap_or_else(|| "unknown".to_string()),
        kind: raw.kind.unwrap_or_else(|| "interactive".to_string()),
        started_at: raw.started_at.unwrap_or(0),
        updated_at: raw.updated_at.unwrap_or(0),
        status_updated_at: raw.status_updated_at,
        proc_start: raw.proc_start,
        entrypoint: raw.entrypoint,
        tmux: raw.tmux,
        resume_command,
    })
}

/// Extract the live-PID set from a process-table snapshot, FAILING CLOSED on
/// an empty table.
///
/// The runner itself is always a live process, so on a healthy read the table
/// can never be empty — emptiness means the snapshot helper failed (the same
/// failure mode `main.rs`'s liveness poll guards with `tick_snapshot_ok`).
/// Returning an empty set here would make [`read_live_sessions`] filter EVERY
/// registry row out, and the command would report success + `[]` — which the
/// frontend restore oracle reads as "definitively no live sessions" and
/// respawns (forks) everything. An indeterminate read must surface as an
/// error so the frontend maps it to `null` → skip-unknown instead.
pub fn live_pids_from_snapshot(
    snapshot: &crate::process_capture::process_tree::ProcessSnapshot,
) -> Result<HashSet<u32>, String> {
    if snapshot.names.is_empty() {
        return Err(
            "process-table snapshot came back empty (the runner itself is always live, so an \
             empty table is a failed read) — session liveness is indeterminate"
                .to_string(),
        );
    }
    if snapshot.stale {
        return Err(
            "process-table snapshot is stale (the last good table, served after a failed read) \
             — session liveness is indeterminate"
                .to_string(),
        );
    }
    Ok(snapshot.names.keys().copied().collect())
}

/// A `<pid>.json` named for a live pid whose image could host Claude Code
/// ([`may_host_claude`]) that could not be read or parsed. The session that pid
/// hosts is then UNKNOWN. Claude Code rewrites the file on every status
/// change, so this may be a write caught mid-way and gone on the next read.
/// Nothing here reads it again. A caller that polls (the lifecycle poll's
/// identity refresh, the identity reporter) reads it on its next tick, but a
/// caller that reads once — the cold-restore drain, the profile resume —
/// fails that restore closed on one torn read: it skips the sessions it
/// cannot prove are not live rather than risk forking one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UnreadableRecord {
    pub path: std::path::PathBuf,
    pub error: String,
}

impl std::fmt::Display for UnreadableRecord {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{} ({})", self.path.display(), self.error)
    }
}

/// What one [`read_live_sessions`] saw.
#[derive(Debug, Default)]
pub struct LiveSessions {
    /// The live rows found in every `sessions/` dir that could be listed,
    /// sorted by account, then name, then pid.
    pub sessions: Vec<LiveClaudeSession>,
    /// Every `<config_dir>/sessions` that exists but could not be listed. While
    /// this is non-empty, a session MISSING from [`Self::sessions`] may still
    /// be live — its record is in a dir nobody could read.
    pub unlistable: Vec<UnlistableSessionsDir>,
    /// Every record named for a live pid that could host Claude Code and that
    /// could not be read or parsed. While this is non-empty, the session that
    /// pid hosts is missing from [`Self::sessions`] and may well be live.
    pub unreadable_records: Vec<UnreadableRecord>,
}

impl LiveSessions {
    /// Did every dir list and every live pid's record read?
    pub fn is_complete(&self) -> bool {
        self.unlistable.is_empty() && self.unreadable_records.is_empty()
    }

    /// The rows, for a caller that reads a MISSING row as "not live" — the
    /// restore path's liveness oracle, the identity reporter's `live` bit.
    /// `Err` when any dir could not be listed or any live pid's record could
    /// not be read: such a caller must treat the whole read as indeterminate,
    /// never as an account with nothing open.
    pub fn complete(self) -> Result<Vec<LiveClaudeSession>, String> {
        if self.is_complete() {
            return Ok(self.sessions);
        }
        let gaps: Vec<String> = self
            .unlistable
            .iter()
            .map(ToString::to_string)
            .chain(self.unreadable_records.iter().map(ToString::to_string))
            .collect();
        Err(format!(
            "Claude Code's session registry could not be read in full ({}) — a session \
             recorded there may be live, so liveness is indeterminate",
            gaps.join("; ")
        ))
    }
}

/// Could the live process `pid` in `snapshot` be a Claude Code — a `claude`
/// image, or one a JS-runtime Claude Code runs as (`node`, `bun`, or an image
/// the snapshot could not read)? Only such a pid's unreadable record leaves a
/// session UNKNOWN: a `<pid>.json` named for a live `bash` or `conhost` is a
/// stale record from a crashed `claude` whose pid was reused, and counting it
/// would keep every strict read incomplete for as long as the file stays.
pub fn may_host_claude(
    snapshot: &crate::process_capture::process_tree::ProcessSnapshot,
) -> impl Fn(u32) -> bool + '_ {
    use crate::process_capture::process_tree::{is_countable_claude, may_be_js_runtime_claude};
    move |pid| is_countable_claude(pid, snapshot) || may_be_js_runtime_claude(pid, snapshot)
}

/// One attempt to read and parse a registry file.
enum RecordRead {
    Parsed(LiveClaudeSession),
    /// Deleted before it could be read: its process exited.
    Gone,
    /// It exists and could not be read, or did not parse; why.
    Failed(String),
}

fn read_record_file(path: &Path, config_dir: &Path) -> RecordRead {
    match std::fs::read_to_string(path) {
        Ok(bytes) => match parse_registry_file(&bytes, config_dir) {
            Some(session) => RecordRead::Parsed(session),
            None => RecordRead::Failed("does not parse as a session record".to_string()),
        },
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => RecordRead::Gone,
        Err(e) => RecordRead::Failed(e.to_string()),
    }
}

/// The pid a registry file is named for (`<pid>.json`), if its name is one.
fn pid_of_record_path(path: &Path) -> Option<u32> {
    path.file_stem()?.to_str()?.parse().ok()
}

/// Read every `<config_dir>/sessions/*.json`, keeping only entries whose PID is
/// in `live_pids`.
///
/// Per FILE, one corrupt file never hides the others: every readable row is
/// still returned. A READABLE record is reported when the pid it names is
/// live, whatever that pid's image, as before — dropping one by image would
/// read a `claude` under a runtime nobody listed (`deno`, `node22`) as closed,
/// and the strict oracle would then fork it. An UNREADABLE one is weighed by
/// the pid its file name gives: for a pid that is not live, or for a live pid
/// whose image could not host Claude Code (`may_host_claude` says no — a
/// reused pid), it is a stale record and is skipped; for a live pid that could
/// host Claude Code it is reported in [`LiveSessions::unreadable_records`]
/// rather than dropped, since dropping it would read that live session as
/// closed. Per DIR, a `sessions/` dir that exists and cannot be listed is
/// reported in [`LiveSessions::unlistable`] rather than read as an account
/// with no live session ([`list_sessions_dir`]).
/// Results are sorted by account then name so the output is stable between
/// calls (PID iteration order is not).
pub fn read_live_sessions(
    config_dirs: &[std::path::PathBuf],
    live_pids: &HashSet<u32>,
    may_host_claude: &dyn Fn(u32) -> bool,
) -> LiveSessions {
    let mut out = Vec::new();
    let mut unlistable = Vec::new();
    let mut unreadable_records = Vec::new();
    for dir in config_dirs {
        let paths = match list_sessions_dir(dir) {
            SessionsListing::Listed(paths) => paths,
            SessionsListing::Absent => continue, // no sessions dir on this account — normal
            SessionsListing::Unlistable(why) => {
                unlistable.push(why);
                continue;
            }
        };
        for path in paths {
            if path.extension().and_then(|e| e.to_str()) != Some("json") {
                continue;
            }
            let names_a_live_claude = pid_of_record_path(&path)
                .is_some_and(|pid| live_pids.contains(&pid) && may_host_claude(pid));
            let session = match read_record_file(&path, dir) {
                RecordRead::Parsed(session) => session,
                RecordRead::Gone => continue, // its process exited
                RecordRead::Failed(_) if !names_a_live_claude => continue, // a stale file
                RecordRead::Failed(error) => {
                    unreadable_records.push(UnreadableRecord { path, error });
                    continue;
                }
            };
            if !live_pids.contains(&session.pid) {
                continue; // stale file left by a crashed process
            }
            out.push(session);
        }
    }
    out.sort_by(|a, b| {
        a.account
            .label
            .cmp(&b.account.label)
            .then_with(|| a.name.cmp(&b.name))
            .then_with(|| a.pid.cmp(&b.pid))
    });
    LiveSessions {
        sessions: out,
        unlistable,
        unreadable_records,
    }
}

/// Find the live-registry row for ONE session id, WITHOUT taking a
/// process-table snapshot.
///
/// [`read_live_sessions`] filters by live PID, which costs a full process-table
/// snapshot (a PowerShell / `/proc` sweep). That price is right for "list
/// everything open right now" but wrong for the identity stamp on
/// `POST /control/session-open`, which runs on the provider's STARTUP path and
/// must not add a system scan to it.
///
/// The trade is stated rather than hidden: without the PID filter a stale file
/// left by a crashed process can be returned. It cannot name a DIFFERENT
/// session — the correlation key is the session id itself — so the worst case
/// is a slightly outdated name for the right session, which the 45s liveness
/// poll then refreshes. That is strictly better than the alternative (no name
/// at all until the first poll tick).
///
/// Returns `None` when no file names the id — the common case at startup, since
/// Claude Code may not have written its registry file by the time the
/// SessionStart hook fires. `None` means UNKNOWN: callers must leave the stored
/// value alone (the sticky rule), never blank it. That is also why a
/// `sessions/` dir that cannot be listed needs no answer of its own here: it
/// costs only that dir's rows, and a row it hid reads `None` — already UNKNOWN
/// to every caller, which is an identity stamp and never a liveness decision.
///
/// When several files name the same id (22 of 80 did on the operator's box),
/// an OPERATOR-named row wins over one Claude named itself (`derived`/`auto`) — a `/rename`
/// is the string the operator actually sees, and letting an auto-name preempt
/// it is the precedence bug this module's doc comment warns about.
pub fn find_live_session_by_id(
    config_dirs: &[std::path::PathBuf],
    session_id: &str,
) -> Option<LiveClaudeSession> {
    let mut best: Option<LiveClaudeSession> = None;
    for_each_registry_file(config_dirs, |session| {
        if session.session_id == session_id && displaces(best.as_ref(), &session) {
            best = Some(session);
        }
    });
    best
}

/// Every registry file under `config_dirs`, indexed by session id with the
/// SAME precedence [`find_live_session_by_id`] applies per id — one directory
/// walk for a whole listing instead of one per row. Unfiltered by PID, for the
/// same reason that function is.
pub fn index_live_sessions_by_id(
    config_dirs: &[std::path::PathBuf],
) -> HashMap<String, LiveClaudeSession> {
    let mut index: HashMap<String, LiveClaudeSession> = HashMap::new();
    for_each_registry_file(config_dirs, |session| {
        if displaces(index.get(&session.session_id), &session) {
            index.insert(session.session_id.clone(), session);
        }
    });
    index
}

/// Whether `candidate` replaces `held` for the same id: the first row wins,
/// and only an operator-named row displaces an already-held one — and only
/// when what it displaces is Claude's own name (`derived`/`auto`).
fn displaces(held: Option<&LiveClaudeSession>, candidate: &LiveClaudeSession) -> bool {
    let claude_chosen = |s: &LiveClaudeSession| {
        super::session_lifecycle_store::is_claude_chosen_name_source(s.name_source.as_deref())
    };
    match held {
        None => true,
        Some(prev) => !claude_chosen(candidate) && claude_chosen(prev),
    }
}

/// Parse every `<config_dir>/sessions/*.json`, fail-open per file.
fn for_each_registry_file(
    config_dirs: &[std::path::PathBuf],
    mut visit: impl FnMut(LiveClaudeSession),
) {
    for dir in config_dirs {
        let SessionsListing::Listed(paths) = list_sessions_dir(dir) else {
            // Absent (normal) or unlistable: either way this dir names no row,
            // and a missing row is `None` — UNKNOWN — to every caller.
            continue;
        };
        for path in paths {
            if path.extension().and_then(|e| e.to_str()) != Some("json") {
                continue;
            }
            let Ok(bytes) = std::fs::read_to_string(&path) else {
                continue;
            };
            if let Some(session) = parse_registry_file(&bytes, dir) {
                visit(session);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::path::PathBuf;

    /// Every live pid could host Claude Code — the predicate for a test about
    /// something else.
    fn every_pid(_: u32) -> bool {
        true
    }

    fn tmpdir(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("claude-reg-test-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(d.join(".claude-paktis").join("sessions")).unwrap();
        d
    }

    const SAMPLE: &str = r#"{"pid":2804,"sessionId":"b770ae37-1ffa-4888-a5d1-89d058307adf","cwd":"D:\\qontinui-root","startedAt":1784712055852,"version":"2.1.217","peerProtocol":1,"kind":"interactive","entrypoint":"cli","name":"per-agent coord-mcp proxy","status":"idle","updatedAt":1784770342016,"statusUpdatedAt":1784770342016}"#;

    #[test]
    fn parses_the_operator_ground_truth_row() {
        // Forward slashes deliberately: `Path::file_name` treats `\` as an
        // ordinary character on Linux, so a Windows-style `C:\claude\...`
        // literal yields the WHOLE string as the file name there, the
        // `.claude-` prefix never matches, and the account silently degrades
        // to `unknown`/`claude`. Forward slashes parse identically on both
        // platforms, so this asserts the real mapping in CI as well as locally.
        let s = parse_registry_file(SAMPLE, Path::new("C:/claude/.claude-paktis")).unwrap();
        assert_eq!(s.name, "per-agent coord-mcp proxy");
        assert_eq!(s.session_id, "b770ae37-1ffa-4888-a5d1-89d058307adf");
        assert_eq!(s.pid, 2804);
        assert_eq!(s.account.label, "paktis");
        assert_eq!(s.account.wrapper, "clp");
        assert_eq!(s.working_dir, "D:/qontinui-root");
        assert_eq!(s.status, "idle");
        assert_eq!(
            s.resume_command.as_deref(),
            Some(
                "cd \"D:/qontinui-root\" && CLAUDE_CONFIG_DIR=\"C:/claude/.claude-paktis\" \
                 claude --resume b770ae37-1ffa-4888-a5d1-89d058307adf"
            )
        );
    }

    #[test]
    fn a_retyped_census_field_never_drops_the_row() {
        // procStart as a NUMBER and statusUpdatedAt as a non-numeric STRING:
        // the row must still parse, with the odd values degraded per field.
        let row = r#"{"pid":7,"sessionId":"7f7e6038-d85c-426f-b930-bc429fe62c58","procStart":123,"statusUpdatedAt":"x","entrypoint":["cli"],"tmux":null,"name":"n"}"#;
        let s = parse_registry_file(row, Path::new("/home/x/.claude-a")).unwrap();
        assert_eq!(s.pid, 7);
        assert_eq!(s.proc_start.as_deref(), Some("123"));
        assert_eq!(s.status_updated_at, None);
        assert_eq!(s.entrypoint, None);
        assert_eq!(s.tmux, None);
        let numeric = r#"{"pid":8,"sessionId":"s","statusUpdatedAt":"1790832214000"}"#;
        assert_eq!(
            parse_registry_file(numeric, Path::new("/x/.claude-a"))
                .unwrap()
                .status_updated_at,
            Some(1790832214000)
        );
    }

    #[test]
    fn census_fields_are_carried_through_verbatim() {
        // A 2026-10 Linux row: `procStart` is a STRING, `tmux` a locator.
        let row = r#"{"pid":1060775,"sessionId":"7f7e6038-d85c-426f-b930-bc429fe62c58","cwd":"/home/x/p","startedAt":1790794061417,"procStart":"285826587","kind":"interactive","entrypoint":"cli","tmux":"t-sess:@650.%652","name":"n","nameSource":"user","status":"idle","updatedAt":1790832214533,"statusUpdatedAt":1790832214000}"#;
        let s = parse_registry_file(row, Path::new("/home/x/.claude-tiohorst")).unwrap();
        assert_eq!(s.proc_start.as_deref(), Some("285826587"));
        assert_eq!(s.entrypoint.as_deref(), Some("cli"));
        assert_eq!(s.tmux.as_deref(), Some("t-sess:@650.%652"));
        assert_eq!(s.status_updated_at, Some(1790832214000));
        // The ground-truth row has no procStart/tmux: absent stays absent.
        let old = parse_registry_file(SAMPLE, Path::new("C:/claude/.claude-paktis")).unwrap();
        assert_eq!(old.proc_start, None);
        assert_eq!(old.tmux, None);
        assert_eq!(old.status_updated_at, Some(1784770342016));
    }

    #[test]
    fn name_source_is_carried_through_verbatim() {
        // The operator's box on 2026-07-28: 5 of 17 named rows look like this —
        // Claude Code's own `<dir>-<2hex>` auto-derivation. The reader must
        // surface the provenance (and must NOT drop the row) so the display
        // sites can refuse to let it preempt a better name.
        let derived = r#"{"pid":198780,"sessionId":"6c71bd20","cwd":"D:\\qontinui-root","kind":"interactive","entrypoint":"sdk-cli","name":"qontinui-coord-c7","nameSource":"derived"}"#;
        let s = parse_registry_file(derived, Path::new("C:/claude/.claude-qontinui")).unwrap();
        assert_eq!(s.name, "qontinui-coord-c7");
        assert_eq!(s.name_source.as_deref(), Some("derived"));

        // The other 12 carry no `nameSource` key at all and hold real operator
        // names — absent means operator-chosen, not unknown.
        let operator_named = r#"{"pid":1,"sessionId":"s","name":"worktree prune","cwd":"/x"}"#;
        let s = parse_registry_file(operator_named, Path::new(".claude-gmail")).unwrap();
        assert_eq!(s.name, "worktree prune");
        assert_eq!(s.name_source, None);
    }

    /// The D1 projection: a named row contributes account + name + a RESOLVED
    /// provenance; a nameless one contributes only the account, never an
    /// invented name or a provenance for a name that does not exist.
    #[test]
    fn identity_update_projects_account_and_resolves_name_provenance() {
        let operator = parse_registry_file(SAMPLE, Path::new("C:/claude/.claude-paktis")).unwrap();
        let u = operator.identity_update();
        assert_eq!(u.account_label.as_deref(), Some("paktis"));
        assert_eq!(u.account_wrapper.as_deref(), Some("clp"));
        assert_eq!(u.session_name.as_deref(), Some("per-agent coord-mcp proxy"));
        // Absent `nameSource` resolves to an explicit operator marker, so the
        // durable record's `None` keeps its one meaning: "never observed".
        assert_eq!(u.name_source.as_deref(), Some("operator"));
        // Not this projection's business — the D1 fields it cannot know stay None.
        assert_eq!(u.tenant_id, None);
        assert_eq!(u.task_run_id, None);
        assert_eq!(u.bypass_permissions, None);

        let derived = parse_registry_file(
            r#"{"pid":1,"sessionId":"s","name":"qontinui-root-ec","nameSource":"derived"}"#,
            Path::new("C:/claude/.claude-gmail"),
        )
        .unwrap();
        let u = derived.identity_update();
        assert_eq!(u.name_source.as_deref(), Some("derived"));
        assert_eq!(u.account_label.as_deref(), Some("gmail"));

        // A nameless row (old CLI build) is still a live session with a real
        // account, but contributes no name and no provenance.
        let nameless = parse_registry_file(
            r#"{"pid":1,"sessionId":"s"}"#,
            Path::new("C:/x/.claude-gmail"),
        )
        .unwrap();
        let u = nameless.identity_update();
        assert_eq!(u.account_label.as_deref(), Some("gmail"));
        assert_eq!(u.session_name, None);
        assert_eq!(u.name_source, None);
    }

    /// `find_live_session_by_id` locates ONE session by id without a process
    /// snapshot, prefers an operator-named row over a derived one when several
    /// processes report the same id, and answers `None` (UNKNOWN) for an id no
    /// file names.
    #[test]
    fn find_live_session_by_id_prefers_the_operator_named_row() {
        let root = tmpdir("find-by-id");
        let acct = root.join(".claude-paktis");
        let sessions = acct.join("sessions");
        // Same session id reported by two live processes — the shape 22 of 80
        // rows had on the operator's box.
        fs::write(
            sessions.join("11.json"),
            r#"{"pid":11,"sessionId":"dup","name":"qontinui-root-ec","nameSource":"derived","cwd":"/x"}"#,
        )
        .unwrap();
        fs::write(
            sessions.join("12.json"),
            r#"{"pid":12,"sessionId":"dup","name":"merge train steward","cwd":"/x"}"#,
        )
        .unwrap();
        fs::write(
            sessions.join("13.json"),
            r#"{"pid":13,"sessionId":"other","name":"unrelated","cwd":"/x"}"#,
        )
        .unwrap();

        let dirs = vec![acct.clone()];
        let found = find_live_session_by_id(&dirs, "dup").expect("id is present");
        assert_eq!(
            found.name, "merge train steward",
            "an operator name must not be preempted by Claude's auto-name"
        );
        assert_eq!(found.account.label, "paktis");

        assert_eq!(
            find_live_session_by_id(&dirs, "other").unwrap().name,
            "unrelated"
        );
        assert!(
            find_live_session_by_id(&dirs, "absent").is_none(),
            "an id no file names is UNKNOWN, not an empty session"
        );
        // A config dir with no sessions dir is normal, not an error.
        assert!(find_live_session_by_id(&[root.join(".claude-nothing")], "dup").is_none());

        // The one-walk index applies the same precedence per id.
        let index = index_live_sessions_by_id(&dirs);
        assert_eq!(index.len(), 2);
        assert_eq!(index["dup"].name, "merge train steward");
        assert_eq!(index["other"].name, "unrelated");
        assert!(!index.contains_key("absent"));

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn name_source_survives_the_json_round_trip_as_camel_case() {
        // The frontend gate reads `nameSource`; a snake_case key there would
        // silently disable it (every row would look operator-named).
        let derived =
            r#"{"pid":1,"sessionId":"s","name":"qontinui-root-ec","nameSource":"derived"}"#;
        let s = parse_registry_file(derived, Path::new(".claude-gmail")).unwrap();
        let json = serde_json::to_value(&s).unwrap();
        assert_eq!(json["nameSource"], "derived");

        let plain = r#"{"pid":1,"sessionId":"s","name":"worktree prune"}"#;
        let s = parse_registry_file(plain, Path::new(".claude-gmail")).unwrap();
        let json = serde_json::to_value(&s).unwrap();
        assert!(json["nameSource"].is_null());
    }

    #[test]
    fn derived_rows_are_still_listed() {
        // `/copy-names` wants every live session; only the display sites apply
        // the precedence gate.
        let root = tmpdir("derived");
        let acct = root.join(".claude-paktis");
        fs::write(
            acct.join("sessions").join("42.json"),
            r#"{"pid":42,"sessionId":"d","name":"qontinui-root-ec","nameSource":"derived"}"#,
        )
        .unwrap();
        let live: HashSet<u32> = [42].into_iter().collect();
        let got = read_live_sessions(&[acct], &live, &every_pid)
            .complete()
            .unwrap();
        assert_eq!(got.len(), 1);
        assert_eq!(got[0].name_source.as_deref(), Some("derived"));
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn unknown_future_keys_do_not_break_parsing() {
        let json = r#"{"pid":1,"sessionId":"s","name":"n","cwd":"/x","brandNewKey":{"a":[1,2]}}"#;
        assert!(parse_registry_file(json, Path::new(".claude-gmail")).is_some());
    }

    #[test]
    fn rejects_malformed_and_idless_rows() {
        assert!(parse_registry_file("{not json", Path::new(".claude-gmail")).is_none());
        let empty_id = r#"{"pid":1,"sessionId":"","name":"n"}"#;
        assert!(parse_registry_file(empty_id, Path::new(".claude-gmail")).is_none());
    }

    #[test]
    fn keeps_nameless_rows_for_liveness() {
        // A sessionId-bearing row with a live pid IS a live session even when
        // `name` is absent (old CLI build). Dropping it fail-open would remove
        // a live id from the restore oracle → respawn-while-alive fork.
        let nameless = r#"{"pid":1,"sessionId":"s","cwd":"/x"}"#;
        let s = parse_registry_file(nameless, Path::new(".claude-gmail")).unwrap();
        assert_eq!(s.session_id, "s");
        assert_eq!(s.name, "");
        assert_eq!(
            s.resume_command.as_deref(),
            Some("cd \"/x\" && CLAUDE_CONFIG_DIR=\".claude-gmail\" claude --resume s")
        );
    }

    #[test]
    fn nameless_row_with_live_pid_appears_in_read_live_sessions() {
        let root = tmpdir("nameless");
        let acct = root.join(".claude-paktis");
        fs::write(
            acct.join("sessions").join("42.json"),
            r#"{"pid":42,"sessionId":"live-id","cwd":"/w","status":"idle"}"#,
        )
        .unwrap();

        let live: HashSet<u32> = [42].into_iter().collect();
        let got = read_live_sessions(&[acct], &live, &every_pid)
            .complete()
            .unwrap();
        assert_eq!(got.len(), 1);
        assert_eq!(got[0].session_id, "live-id");
        assert_eq!(got[0].name, "");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn empty_process_snapshot_is_a_failed_read_not_an_empty_pid_set() {
        // FAIL CLOSED: the runner itself is always live, so an empty table is
        // impossible on a healthy read. success + [] would tell the frontend
        // "definitively nothing alive" → respawn (fork) everything.
        use crate::process_capture::process_tree::ProcessSnapshot;
        let empty = ProcessSnapshot::default();
        assert!(live_pids_from_snapshot(&empty).is_err());

        let mut ok = ProcessSnapshot::default();
        ok.names.insert(1234, "claude.exe".to_string());
        // Built from `Default`, it is still stale: a full but stale table is
        // the last good one, not a live read.
        assert!(live_pids_from_snapshot(&ok).is_err());
        ok.stale = false;
        let pids = live_pids_from_snapshot(&ok).unwrap();
        assert!(pids.contains(&1234));
        assert_eq!(pids.len(), 1);
    }

    /// No `cwd` ⇒ no resume line: a resume from the wrong directory cannot
    /// find the session, so the line is omitted rather than guessed. The row
    /// itself is kept — it still proves liveness.
    #[test]
    fn omits_the_resume_line_when_cwd_is_absent() {
        let json = r#"{"pid":7,"sessionId":"abc","name":"n"}"#;
        let s = parse_registry_file(json, Path::new(".claude-gmail")).unwrap();
        assert_eq!(s.session_id, "abc");
        assert_eq!(s.resume_command, None);
    }

    /// An account outside the five the wrapper table knew resumes under its
    /// own config dir — the wrapper table gave it a bare `claude`, i.e. the
    /// DEFAULT account.
    #[test]
    fn an_account_outside_the_wrapper_table_resumes_under_its_own_dir() {
        let s = parse_registry_file(SAMPLE, Path::new("C:/claude/.claude-niklas")).unwrap();
        assert_eq!(s.account.label, "niklas");
        assert_eq!(s.account.wrapper, "claude");
        assert_eq!(
            s.resume_command.as_deref(),
            Some(
                "cd \"D:/qontinui-root\" && CLAUDE_CONFIG_DIR=\"C:/claude/.claude-niklas\" \
                 claude --resume b770ae37-1ffa-4888-a5d1-89d058307adf"
            )
        );
    }

    #[test]
    fn drops_entries_whose_pid_is_not_live() {
        let root = tmpdir("stale");
        let acct = root.join(".claude-paktis");
        fs::write(acct.join("sessions").join("2804.json"), SAMPLE).unwrap();

        let none: HashSet<u32> = HashSet::new();
        assert!(read_live_sessions(&[acct.clone()], &none, &every_pid)
            .complete()
            .unwrap()
            .is_empty());

        let live: HashSet<u32> = [2804].into_iter().collect();
        assert_eq!(
            read_live_sessions(&[acct], &live, &every_pid)
                .complete()
                .unwrap()
                .len(),
            1
        );
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn one_corrupt_file_does_not_hide_the_others() {
        let root = tmpdir("corrupt");
        let acct = root.join(".claude-paktis");
        let sdir = acct.join("sessions");
        fs::write(sdir.join("2804.json"), SAMPLE).unwrap();
        fs::write(sdir.join("9999.json"), "{{{ truncated").unwrap();
        fs::write(sdir.join("notes.txt"), SAMPLE).unwrap(); // non-json ignored

        let live: HashSet<u32> = [2804, 9999].into_iter().collect();
        let read = read_live_sessions(&[acct], &live, &every_pid);
        assert_eq!(read.sessions.len(), 1);
        assert_eq!(read.sessions[0].name, "per-agent coord-mcp proxy");
        let _ = fs::remove_dir_all(&root);
    }

    /// A LIVE pid's record that cannot be parsed leaves the session that pid
    /// hosts unknown: the read reports the file
    /// and `complete()` refuses, so no caller reads that live session as
    /// closed. A corrupt file for a pid that is NOT live is a stale record and
    /// leaves the read complete.
    #[test]
    fn a_live_pids_unreadable_record_makes_the_read_indeterminate() {
        let root = tmpdir("torn");
        let acct = root.join(".claude-paktis");
        let sdir = acct.join("sessions");
        fs::write(sdir.join("2804.json"), SAMPLE).unwrap();
        fs::write(sdir.join("9999.json"), r#"{"pid":9999,"sessionId":"torn"#).unwrap();

        let stale_only: HashSet<u32> = [2804].into_iter().collect();
        assert_eq!(
            read_live_sessions(&[acct.clone()], &stale_only, &every_pid)
                .complete()
                .unwrap()
                .len(),
            1,
            "a corrupt file for a dead pid is a stale record"
        );

        let live: HashSet<u32> = [2804, 9999].into_iter().collect();
        let read = read_live_sessions(&[acct], &live, &every_pid);
        assert_eq!(read.sessions.len(), 1, "the readable row is kept");
        assert_eq!(read.unreadable_records.len(), 1);
        assert_eq!(read.unreadable_records[0].path, sdir.join("9999.json"));
        let err = read
            .complete()
            .expect_err("a live pid's unreadable record is indeterminate");
        assert!(err.contains("9999.json"), "{err}");
        let _ = fs::remove_dir_all(&root);
    }

    /// A torn record named for a live pid whose image could NOT host Claude
    /// Code — a crashed `claude`'s leftover whose pid a `bash` or `conhost`
    /// now holds — is a stale record: it leaves the read complete, so it
    /// cannot keep every strict read incomplete for as long as the file stays.
    #[test]
    fn a_torn_record_named_for_a_live_shell_leaves_the_read_complete() {
        let root = tmpdir("reused");
        let acct = root.join(".claude-paktis");
        let sdir = acct.join("sessions");
        fs::write(sdir.join("2804.json"), SAMPLE).unwrap();
        fs::write(sdir.join("9999.json"), r#"{"pid":9999,"sessionId":"torn"#).unwrap();
        let live: HashSet<u32> = [2804, 9999].into_iter().collect();
        let only_2804_hosts_claude = |pid: u32| pid == 2804;
        let read = read_live_sessions(&[acct], &live, &only_2804_hosts_claude);
        assert!(
            read.unreadable_records.is_empty(),
            "{:?}",
            read.unreadable_records
        );
        assert_eq!(read.complete().unwrap().len(), 1);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn missing_sessions_dir_is_not_an_error() {
        let root = tmpdir("nosessions");
        let bare = root.join(".claude-hotmail");
        fs::create_dir_all(&bare).unwrap();
        let live: HashSet<u32> = [1].into_iter().collect();
        // An ABSENT sessions dir is an account with nothing open: a complete
        // read, not an indeterminate one.
        assert!(read_live_sessions(&[bare], &live, &every_pid)
            .complete()
            .unwrap()
            .is_empty());
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn several_live_processes_may_share_one_session_id() {
        // 22 of 80 session ids did at time of writing. Each process keeps its
        // own auto-generated name, so the reader must return BOTH rows rather
        // than collapsing them — the caller decides how to present it.
        let root = tmpdir("shared");
        let acct = root.join(".claude-gmail");
        fs::create_dir_all(acct.join("sessions")).unwrap();
        let mk = |pid: u32, name: &str| {
            format!(
                r#"{{"pid":{pid},"sessionId":"same-id","name":"{name}","cwd":"/w","status":"idle"}}"#
            )
        };
        fs::write(
            acct.join("sessions").join("10.json"),
            mk(10, "qontinui-web-0c"),
        )
        .unwrap();
        fs::write(
            acct.join("sessions").join("11.json"),
            mk(11, "qontinui-web-07"),
        )
        .unwrap();

        let live: HashSet<u32> = [10, 11].into_iter().collect();
        let got = read_live_sessions(&[acct], &live, &every_pid)
            .complete()
            .unwrap();
        assert_eq!(got.len(), 2);
        assert_eq!(got.iter().filter(|s| s.session_id == "same-id").count(), 2);
        let _ = fs::remove_dir_all(&root);
    }

    /// The restore path's liveness oracle must not read a `sessions/` dir it
    /// cannot list as an account with nothing open: the live session recorded
    /// there would read "not live", and the restore would type `claude
    /// --resume` for it — a fork. The read reports the dir, `complete()`
    /// refuses, and a row from a dir that WAS listed is still returned beside
    /// it for the callers that can use a partial read.
    #[cfg(unix)]
    #[test]
    fn an_unlistable_sessions_dir_makes_the_read_indeterminate() {
        let root = tmpdir("unlistable");
        let readable = root.join(".claude-paktis");
        fs::write(readable.join("sessions").join("2804.json"), SAMPLE).unwrap();
        let hidden = root.join(".claude-gmail");
        fs::create_dir_all(hidden.join("sessions")).unwrap();
        fs::write(
            hidden.join("sessions").join("77.json"),
            r#"{"pid":77,"sessionId":"hidden-live","name":"n","cwd":"/w"}"#,
        )
        .unwrap();
        let Some(restore) =
            crate::session::claude_activity::unlistable_fixture::unreadable_sessions_dir(&hidden)
        else {
            let _ = fs::remove_dir_all(&root);
            return;
        };

        let live: HashSet<u32> = [2804, 77].into_iter().collect();
        let read = read_live_sessions(&[readable, hidden.clone()], &live, &every_pid);
        assert_eq!(read.sessions.len(), 1, "the listable dir's row is kept");
        assert_eq!(read.unlistable.len(), 1);
        assert_eq!(read.unlistable[0].sessions_dir, hidden.join("sessions"));
        let err = read
            .complete()
            .expect_err("an unlistable dir is indeterminate");
        assert!(err.contains("indeterminate"), "{err}");
        drop(restore);
        let _ = fs::remove_dir_all(&root);
    }
}
