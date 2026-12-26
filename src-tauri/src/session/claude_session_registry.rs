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
//! - **Live processes only.** A registry file can outlive its process (a
//!   killed process cannot remove its own file), which is why every row is validated
//!   against the process table ([`registry_row_validity`]). So this answers
//!   "what is open right now" and says nothing about already-dead sessions. That is the right shape for the write-down →
//!   rebuild → resume loop; use `past_sessions` for history.
//! - **A session id may have several rows.** "22 of 80" session ids did when
//!   this was first written (2026-07-23) — but that count filtered rows by PID
//!   membership only, with NO `procStart` check, so it counted stale files
//!   whose pid Windows had since handed to another process. Filtering by
//!   [`registry_row_validity`] as well removes those stale duplicates; what
//!   remains is two live processes on one id, which is a true fork (plan
//!   `2026-10-21-account-migration-strands-subagent-transcripts-and-forks-live-sessions`).
//!   The registry is keyed by
//!   PID, so this reader returns one entry per *file* and lets the caller
//!   collapse by `session_id` if it wants; a caller that needs to know whether
//!   a row is evidence uses [`registry_row_validity`] / [`read_registry_rows`].
//! - **Liveness is re-checked here.** A crashed process cannot clean up after
//!   itself, so an entry whose PID is absent from the live process table is
//!   dropped rather than reported as open. PID membership alone does not prove
//!   the row is the process's own (pid reuse) — that is what
//!   [`registry_row_validity`] adds.
//! - **An unlistable account is reported, not skipped.** A
//!   `<config_dir>/sessions` that exists and cannot be listed hides live
//!   sessions, so [`read_live_sessions`] names it ([`LiveSessions::unlistable`])
//!   and a caller that reads a missing row as "not live" refuses the read
//!   ([`LiveSessions::complete`]). Only an ABSENT dir is an account with
//!   nothing open. ([`read_raw_registry`] records the same failure as a
//!   `dir_errors` entry, which [`rows_from_raw`] turns into an UNKNOWN row.)
//!
//! # The `procStart` clocks (which platforms validate)
//!
//! - **Windows** writes a FILETIME (100-ns ticks since 1601 UTC) from Bun's
//!   `windowsProcessCreationTime`, with `pidDomain: "win32:<host>"` (read from
//!   the Claude Code 2.1.307 bundle, recorded in the agent checkpoint
//!   `~/.qontinui/agent-checkpoints/2026-10-21-account-migration--phase-2b.md`).
//!   Compared against [`ProcessSnapshot::creation_filetimes`] — the kernel's
//!   `GetProcessTimes` value, exact on every path that fills it — within
//!   [`PROC_START_TOLERANCE_TICKS`]. This is the form the live Windows
//!   registry files carry, e.g. `"procStart":"134374313248442634"` (a
//!   decimal-string FILETIME) with `"pidDomain":"win32:<host>"` (quoted here
//!   rather than a path: a file is named for a pid, and need not outlast the
//!   process that wrote it).
//! - **Linux / WSL** — two shapes are known, and [`proc_start_validity`]
//!   compares both. The 2.1.307 bundle read says `ps -o lstart= -p <pid>` run
//!   with `TZ=UTC LC_ALL=C` (`"Fri Oct 23 09:15:30 2026"`), with `pidDomain:
//!   "win32:<machine-id>:<pid-ns>"` (sic); a row of that shape is compared
//!   against the snapshot's `/proc` start second
//!   ([`ProcessSnapshot::creation_times`]) within [`LSTART_TOLERANCE_SECS`].
//!   A 2026-10 Linux registry row the census tests quote carries
//!   `"procStart":"285826587"` under a `linux:` domain — a `/proc/<pid>/stat`
//!   field-22 tick count — compared exactly against the snapshot's start ticks
//!   ([`ProcessSnapshot::start_ticks`]); a pid with none is UNKNOWN. Until
//!   2026-12 this reader read every `linux:` row UNKNOWN while the provider-row
//!   reader validated it — two answers for one row in one tick (review A8).
//!   The account migration still treats an unvalidatable row off Windows as
//!   "identity not checked", not as a refusal: see
//!   `terminal::migration_identity::PROC_START_CLOCK_VERIFIED`.
//!
//! [`ProcessSnapshot::creation_filetimes`]: crate::process_capture::process_tree::ProcessSnapshot::creation_filetimes
//! [`ProcessSnapshot::creation_times`]: crate::process_capture::process_tree::ProcessSnapshot::creation_times
//! [`ProcessSnapshot::start_ticks`]: crate::process_capture::process_tree::ProcessSnapshot::start_ticks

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
    /// The census fields below (and `pid_domain`) are LENIENT ([`lenient_ms`],
    /// [`lenient_string`]): a type the CLI changes in a future release reads
    /// as `None` for that field, never as a parse failure — which would drop
    /// the WHOLE row from every registry reader, the restore path's liveness
    /// oracle included.
    #[serde(default, deserialize_with = "lenient_ms")]
    status_updated_at: Option<i64>,
    /// The writing process's creation time in the [`Self::pid_domain`]'s clock
    /// — the pid-reuse discriminator beside `pid`. On Windows a FILETIME
    /// (100-ns ticks since 1601 UTC) as a decimal STRING
    /// (`"procStart":"134369923919058648"`); a Linux row has been seen carrying
    /// a `/proc/<pid>/stat` field-22 tick count (see the module doc, "The
    /// `procStart` clocks"). Absent on older CLI builds, which makes the row's
    /// validity UNKNOWN (see [`registry_row_validity`]). Read by the census AND
    /// by the validity check.
    #[serde(default, deserialize_with = "lenient_string")]
    proc_start: Option<String>,
    /// `"win32:<host>"` on Windows. Names the clock `proc_start` is in. Lenient
    /// like the census fields: a wrong type reads as `None` (which the validity
    /// check accepts as "compare as FILETIME"), never as a dropped row.
    #[serde(default, deserialize_with = "lenient_string")]
    pid_domain: Option<String>,
    /// `cli`, `sdk-ts`, … — how the process was launched.
    #[serde(default, deserialize_with = "lenient_string")]
    entrypoint: Option<String>,
    /// `<tmux session>:@<window>.%<pane>` when the CLI runs inside tmux.
    #[serde(default, deserialize_with = "lenient_string")]
    tmux: Option<String>,
}

/// String, or a number rendered as one; any other JSON type is `None`.
/// `pub(crate)`: the binder's provider index (`reconcile::ProviderSessionFile`)
/// reads `procStart` / `pidDomain` with it too.
pub(crate) fn lenient_string<'de, D>(d: D) -> Result<Option<String>, D::Error>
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
        // Claude Code by name: the row is from Claude Code's own registry.
        qontinui_runner_lib::cli_profile::claude::ID,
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

// ---------------------------------------------------------------------------
// Registry-row VALIDITY — the one answer to "is this row evidence?"
// ---------------------------------------------------------------------------

/// Tolerance, in FILETIME ticks (100 ns), between a row's `procStart` and the
/// snapshot's creation time for the same pid: `< 10` is "the same
/// microsecond".
///
/// It was introduced when the snapshot's FILETIMEs came from CIM, which
/// truncates `CreationDate` to the microsecond, so a VALID row differed from
/// it by 0-9 ticks. Every value in
/// [`ProcessSnapshot::creation_filetimes`](crate::process_capture::process_tree::ProcessSnapshot::creation_filetimes)
/// now comes from `GetProcessTimes` (the in-process walk, or the CIM
/// fallback's overlay of claude and JS-runtime pids) — the same kernel value Claude Code
/// writes — so a valid row is expected to match exactly and no current source
/// needs the slack. It is kept as harmless margin, not as a correction: a pid
/// is never reused within one microsecond (a reused pid differs by seconds to
/// days), so it cannot turn a stale row valid, and it keeps a rounding source
/// from reading a live row `Stale`.
pub const PROC_START_TOLERANCE_TICKS: u64 = 10;

/// Tolerance, in seconds, between a Linux row's `ps -o lstart` `procStart`
/// and the snapshot's `/proc` start time. Both are `btime + starttime / HZ`
/// floored to the second, but `ps` may derive boot time from uptime, which can
/// land a second either side.
pub const LSTART_TOLERANCE_SECS: i64 = 1;

/// Parse a `ps -o lstart=` timestamp written under `TZ=UTC LC_ALL=C`
/// (`"Fri Oct 23 09:15:30 2026"`, day space-padded) into Unix seconds.
pub fn parse_lstart_utc(raw: &str) -> Option<i64> {
    let collapsed = raw.split_whitespace().collect::<Vec<_>>().join(" ");
    chrono::NaiveDateTime::parse_from_str(&collapsed, "%a %b %d %H:%M:%S %Y")
        .ok()
        .map(|dt| dt.and_utc().timestamp())
}

/// Why a row is positively NOT evidence of a live session.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StaleRow {
    /// The pid is not a countable live claude in the snapshot (dead, reused by
    /// a non-claude image, or a qontinui shim).
    PidNotLiveClaude,
    /// The pid IS a live claude, but its creation time is not the row's
    /// `procStart` — the pid was reused by a later claude (2026-10-21: pid
    /// 38920 was a live claude for paktis `f2a062c0` while a stale tiohorst
    /// row still named it with `b4c069ec`).
    ProcStartMismatch,
}

/// Why a row's validity could not be established either way.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UnknownRow {
    /// The process table read failed (empty snapshot) or is a stale memo.
    ProcessTableUnreadable,
    /// The row carries no `procStart` (older CLI) — the pid is a live claude,
    /// but nothing proves the row is that process's own.
    NoProcStart,
    /// `procStart` does not parse for its domain (or overflows its clock).
    MalformedProcStart,
    /// `pidDomain` is absent, or names a clock this runner does not compare
    /// against.
    UnsupportedPidDomain,
    /// The clock the row's domain needs is not known for the pid: no exact
    /// FILETIME (a `win32:` FILETIME row — off Windows, or `GetProcessTimes`
    /// could not read it), no creation second, or no `/proc` start ticks (a
    /// `linux:` row).
    CreationTimeUnavailable,
    /// `<pid>.json` names a LIVE claude pid but could not be read or parsed
    /// (even after one retry) — most likely caught mid-write. Its session id
    /// is unknown, so it may be any session's holder.
    UnreadableFile,
    /// A `sessions/` directory exists but could not be listed — every row in
    /// it is unknown.
    RegistryDirUnreadable,
}

impl UnknownRow {
    pub fn as_str(self) -> &'static str {
        match self {
            UnknownRow::ProcessTableUnreadable => "process table unreadable",
            UnknownRow::NoProcStart => "registry row carries no procStart",
            UnknownRow::MalformedProcStart => "registry row procStart is malformed",
            UnknownRow::UnsupportedPidDomain => "registry row pidDomain is not comparable",
            UnknownRow::CreationTimeUnavailable => "process creation time unavailable",
            UnknownRow::UnreadableFile => {
                "a live claude's registry file could not be read or parsed"
            }
            UnknownRow::RegistryDirUnreadable => "a sessions/ directory could not be listed",
        }
    }
}

/// Three-valued verdict on one `<config_dir>/sessions/<pid>.json` row.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RowValidity {
    /// The row is the live claude process's own — evidence.
    Valid,
    /// Positively not evidence — ignore the row.
    Stale(StaleRow),
    /// Cannot tell. Never evidence FOR an action.
    Unknown(UnknownRow),
}

impl RowValidity {
    pub fn is_valid(self) -> bool {
        matches!(self, RowValidity::Valid)
    }

    pub fn is_unknown(self) -> bool {
        matches!(self, RowValidity::Unknown(_))
    }
}

/// The table cannot answer a validity question: a failed read (no rows) or a
/// stale memo served in place of a fresh read. `parent_map` is deliberately
/// not consulted (unlike `ProcessSnapshot::is_unknown`): a validity verdict
/// reads names and creation times only.
fn table_unknown(snapshot: &crate::process_capture::process_tree::ProcessSnapshot) -> bool {
    snapshot.stale || snapshot.names.is_empty()
}

/// Could `pid` be a LIVE Claude Code in `snapshot`: present in the table AND
/// either a countable `claude` image or a JS runtime an npm-installed Claude
/// Code runs as (`node`, `bun` — main's npm-claude liveness fix, which routes
/// every subtree read through `PaneLook`). [`may_host_claude`] alone is not
/// this predicate: it reads a pid ABSENT from the table as "may host", which
/// is right for a candidate filter and wrong here — an absent pid is dead.
fn pid_may_be_live_claude(
    pid: u32,
    snapshot: &crate::process_capture::process_tree::ProcessSnapshot,
) -> bool {
    snapshot.names.contains_key(&pid) && may_host_claude(snapshot)(pid)
}

/// THE registry-row validity rule (plan
/// `2026-10-21-account-migration-strands-subagent-transcripts-and-forks-live-sessions`,
/// Phase 3 "Registry-row validity"; shared by the migration identity check,
/// the binder's provider rung and the duplicate-host detector).
///
/// A row is VALID iff (a) its pid is a LIVE process in `snapshot` that could
/// be a Claude Code ([`pid_may_be_live_claude`]: a countable `claude` image,
/// or a JS runtime an npm-installed Claude Code runs as)
/// AND (b) its `procStart` is that pid's start by [`proc_start_validity`] —
/// the ONE clock rule, which the provider-row reader
/// ([`super::claude_activity::provider_row_validity`]) applies too, so the two
/// readers of one tick cannot disagree about one row (2026-12 review A8).
/// Registry `status`/`updatedAt` are NOT liveness signals and are not read (a
/// working pid read `busy` for 4 h).
///
/// Order matters: an UNKNOWN table (unreadable, or a stale memo — see
/// `ProcessSnapshot::stale`) is UNKNOWN before anything else; a pid that
/// cannot be a live claude is STALE even when the row has no `procStart` (no
/// procStart could make a dead pid live).
pub fn registry_row_validity(
    pid: u32,
    proc_start: Option<&str>,
    pid_domain: Option<&str>,
    snapshot: &crate::process_capture::process_tree::ProcessSnapshot,
) -> RowValidity {
    if table_unknown(snapshot) {
        return RowValidity::Unknown(UnknownRow::ProcessTableUnreadable);
    }
    if !pid_may_be_live_claude(pid, snapshot) {
        return RowValidity::Stale(StaleRow::PidNotLiveClaude);
    }
    proc_start_validity(
        proc_start,
        pid_domain,
        &super::claude_activity::PidClock::from_snapshot(pid, snapshot),
    )
}

/// THE clock rule: is a row's `procStart` (under its `pidDomain`) the start of
/// the process whose clocks are `clock`? Every registry/provider row validity
/// verdict in the runner reduces to this one function; the callers add only
/// what is theirs (the registry reader: is the pid a live claude in the table;
/// the provider reader: does the file name the pid, and do several valid files
/// agree).
///
/// - No `procStart` (an older CLI) is UNKNOWN; so is no `pidDomain` — a row
///   that names no clock cannot be checked against one.
/// - `win32:` with a decimal `procStart`: a FILETIME, compared with the
///   kernel's exact creation FILETIME within [`PROC_START_TOLERANCE_TICKS`].
///   No FILETIME for the pid is UNKNOWN — never a comparison by the coarser
///   creation second.
/// - `win32:` with a `ps -o lstart` time (the 2.1.307 bundle's Linux shape,
///   whose domain is `win32:<machine-id>:<pid-ns>`, sic): compared with the
///   creation second within [`LSTART_TOLERANCE_SECS`].
/// - `linux:` with a decimal `procStart`: `/proc/<pid>/stat` field-22 start
///   ticks. The pid's own start ticks decide whenever the clock has them (a
///   garbled value is UNKNOWN); otherwise `btime + ticks / CLK_TCK` must equal
///   the creation second, and any missing input or overflow is UNKNOWN.
/// - Any other domain is UNKNOWN; a `procStart` that does not parse for its
///   domain is UNKNOWN (malformed), never a mismatch.
pub fn proc_start_validity(
    proc_start: Option<&str>,
    pid_domain: Option<&str>,
    clock: &super::claude_activity::PidClock,
) -> RowValidity {
    let Some(raw) = proc_start.map(str::trim).filter(|s| !s.is_empty()) else {
        return RowValidity::Unknown(UnknownRow::NoProcStart);
    };
    let Some(domain) = pid_domain else {
        return RowValidity::Unknown(UnknownRow::UnsupportedPidDomain);
    };
    let verdict = |same: bool| {
        if same {
            RowValidity::Valid
        } else {
            RowValidity::Stale(StaleRow::ProcStartMismatch)
        }
    };
    if domain.starts_with("win32:") {
        if let Ok(row_ticks) = raw.parse::<u64>() {
            let Some(snap_ticks) = clock.creation_filetime else {
                return RowValidity::Unknown(UnknownRow::CreationTimeUnavailable);
            };
            return verdict(row_ticks.abs_diff(snap_ticks) < PROC_START_TOLERANCE_TICKS);
        }
        let Some(row_secs) = parse_lstart_utc(raw) else {
            return RowValidity::Unknown(UnknownRow::MalformedProcStart);
        };
        let Some(snap_secs) = clock.creation_secs.filter(|s| *s > 0) else {
            return RowValidity::Unknown(UnknownRow::CreationTimeUnavailable);
        };
        return verdict((row_secs - snap_secs).abs() <= LSTART_TOLERANCE_SECS);
    }
    if domain.starts_with("linux:") {
        let Ok(row_ticks) = raw.parse::<u64>() else {
            return RowValidity::Unknown(UnknownRow::MalformedProcStart);
        };
        if let Some(actual) = clock.proc_start_ticks.as_deref() {
            return match actual.trim().parse::<u64>() {
                Ok(actual) => verdict(actual == row_ticks),
                // A garbled `/proc` token says nothing.
                Err(_) => RowValidity::Unknown(UnknownRow::CreationTimeUnavailable),
            };
        }
        let (Some(btime), Some(tck), Some(creation)) =
            (clock.btime, clock.clk_tck, clock.creation_secs)
        else {
            return RowValidity::Unknown(UnknownRow::CreationTimeUnavailable);
        };
        if tck <= 0 {
            return RowValidity::Unknown(UnknownRow::CreationTimeUnavailable);
        }
        // An out-of-range `procStart` or overflowing arithmetic is UNKNOWN,
        // not a decisive mismatch.
        let Some(secs) = i64::try_from(row_ticks)
            .ok()
            .and_then(|t| btime.checked_add(t / tck))
        else {
            return RowValidity::Unknown(UnknownRow::MalformedProcStart);
        };
        return verdict(secs == creation);
    }
    RowValidity::Unknown(UnknownRow::UnsupportedPidDomain)
}

/// One registry file with its validity against ONE process-table snapshot —
/// the input the migration identity check and the duplicate-host detector
/// decide over.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RegistryRow {
    pub pid: u32,
    pub session_id: String,
    /// The owning account's config dir (the dir the `sessions/` lives in).
    pub config_dir: std::path::PathBuf,
    /// `kind` verbatim (`interactive` for a real window); `None` when absent.
    pub kind: Option<String>,
    pub validity: RowValidity,
}

impl RegistryRow {
    /// `kind == "interactive"` — a real window, the class a forked
    /// conversation lives in. An ABSENT kind counts as interactive, matching
    /// [`parse_registry_file`]'s default: dropping it would hide a live window.
    pub fn is_interactive(&self) -> bool {
        self.kind.as_deref().is_none_or(|k| k == "interactive")
    }
}

/// Parse one registry file into a [`RegistryRow`], validated against
/// `snapshot`. `None` for malformed JSON, or JSON with no usable `pid` or a
/// missing / empty `sessionId`.
///
/// The typed [`RegistryFile`] parse is tried first (its `procStart`,
/// `pidDomain` and census fields already accept a wrong type). JSON it still
/// rejects — a field of an unexpected TYPE elsewhere, e.g. `status` written as
/// an object — is read leniently ([`lenient_registry_fields`]) rather than
/// dropped. Dropped, it became an `UnreadableFile` row with an empty id and
/// no `kind` (counted as interactive), which made every migration on the box
/// `MaybeHeldElsewhere` for as long as that process lived.
pub fn parse_registry_row(
    bytes: &str,
    config_dir: &Path,
    snapshot: &crate::process_capture::process_tree::ProcessSnapshot,
) -> Option<RegistryRow> {
    let fields = match serde_json::from_str::<RegistryFile>(bytes) {
        Ok(raw) => LenientRegistryFields {
            pid: raw.pid,
            session_id: raw.session_id,
            kind: raw.kind,
            proc_start: raw.proc_start,
            pid_domain: raw.pid_domain,
        },
        Err(_) => lenient_registry_fields(&serde_json::from_str(bytes).ok()?)?,
    };
    if fields.session_id.trim().is_empty() {
        return None;
    }
    let validity = registry_row_validity(
        fields.pid,
        fields.proc_start.as_deref(),
        fields.pid_domain.as_deref(),
        snapshot,
    );
    Some(RegistryRow {
        pid: fields.pid,
        session_id: fields.session_id,
        config_dir: config_dir.to_path_buf(),
        kind: fields.kind,
        validity,
    })
}

/// The fields [`parse_registry_row`] needs from one registry file.
struct LenientRegistryFields {
    pid: u32,
    session_id: String,
    kind: Option<String>,
    proc_start: Option<String>,
    pid_domain: Option<String>,
}

/// Pure: the identity fields of a registry file that is valid JSON but does
/// not match [`RegistryFile`]'s types. A number or a string is accepted for
/// `pid` and `procStart` (a number is read as its decimal text, which is what
/// the Windows FILETIME comparison parses); `sessionId`, `kind` and
/// `pidDomain` are read only when they are strings. `None` without a usable
/// `pid` or `sessionId`.
fn lenient_registry_fields(v: &serde_json::Value) -> Option<LenientRegistryFields> {
    let text = |key: &str| v.get(key).and_then(|x| x.as_str()).map(str::to_string);
    let number_or_text = |key: &str| match v.get(key)? {
        serde_json::Value::String(s) => Some(s.clone()),
        serde_json::Value::Number(n) => Some(n.to_string()),
        _ => None,
    };
    let pid = number_or_text("pid")?.trim().parse::<u32>().ok()?;
    Some(LenientRegistryFields {
        pid,
        session_id: text("sessionId")?,
        kind: text("kind"),
        proc_start: number_or_text("procStart"),
        pid_domain: text("pidDomain"),
    })
}

/// One `<config_dir>/sessions/*.json` file as read from disk, not yet
/// validated.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RawRegistryFile {
    /// The owning account's config dir.
    pub config_dir: std::path::PathBuf,
    /// The pid the FILE NAME carries (`<pid>.json`); `None` for a name that is
    /// not a pid.
    pub file_pid: Option<u32>,
    /// The file's text, or why it could not be read / parsed as JSON (after
    /// one retry).
    pub content: Result<String, String>,
}

/// Every registry file under every config dir, read ONCE per poll tick on the
/// blocking pool and shared by the binder's provider rung, the confirmed-record
/// re-bind, the title refresh and the duplicate-host detector (plan
/// `2026-10-21-account-migration-strands-subagent-transcripts-and-forks-live-sessions`,
/// review fix 8). Pure data: validating it against a snapshot is
/// [`rows_from_raw`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RawRegistry {
    pub files: Vec<RawRegistryFile>,
    /// `sessions/` directories that exist but could not be listed.
    pub dir_errors: Vec<(std::path::PathBuf, String)>,
    /// `false` for the default (never read) value — a consumer must then read
    /// "no evidence", never "no rows".
    pub complete: bool,
}

/// How long [`read_raw_registry`] waits before its one retry of a file it could
/// not read or parse — long enough for Claude Code to finish a rewrite.
const REGISTRY_RETRY_DELAY: std::time::Duration = std::time::Duration::from_millis(25);

fn read_registry_file_once(path: &Path) -> Result<String, String> {
    let text = std::fs::read_to_string(path).map_err(|e| format!("read failed: {e}"))?;
    serde_json::from_str::<serde_json::Value>(&text).map_err(|e| format!("not JSON: {e}"))?;
    Ok(text)
}

/// Read every `<config_dir>/sessions/*.json` (blocking). A file that fails to
/// read or parse is retried ONCE after [`REGISTRY_RETRY_DELAY`]; a missing
/// `sessions/` is normal and silent; any OTHER listing error is recorded in
/// [`RawRegistry::dir_errors`], never dropped.
///
/// A config dir listed twice under two spellings (the discovery sweep dedups
/// by exact path, which is case-sensitive while a Windows path is not — e.g.
/// `.claude-Erik` from settings and `.claude-erik` from the scan) is read
/// ONCE on Windows, by [`crate::terminal::migration_identity::same_config_path`]:
/// reading it twice would hand every consumer two copies of each row. Off
/// Windows that comparison is case-sensitive `Path` equality, so a case-only
/// pair on a case-insensitive macOS volume is read twice (see
/// `same_config_path` for why).
pub fn read_raw_registry(config_dirs: &[std::path::PathBuf]) -> RawRegistry {
    let mut raw = RawRegistry {
        complete: true,
        ..RawRegistry::default()
    };
    let mut seen: Vec<&std::path::PathBuf> = Vec::new();
    for dir in config_dirs {
        if seen
            .iter()
            .any(|s| crate::terminal::migration_identity::same_config_path(s, dir))
        {
            continue;
        }
        seen.push(dir);
        let sessions = dir.join("sessions");
        let entries = match std::fs::read_dir(&sessions) {
            Ok(entries) => entries,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(e) => {
                raw.dir_errors.push((dir.clone(), e.to_string()));
                continue;
            }
        };
        for entry in entries {
            let entry = match entry {
                Ok(entry) => entry,
                Err(e) => {
                    raw.dir_errors.push((dir.clone(), e.to_string()));
                    continue;
                }
            };
            let path = entry.path();
            if path.extension().and_then(|e| e.to_str()) != Some("json") {
                continue;
            }
            let file_pid = path
                .file_stem()
                .and_then(|s| s.to_str())
                .and_then(|s| s.parse::<u32>().ok());
            let content = read_registry_file_once(&path).or_else(|_| {
                std::thread::sleep(REGISTRY_RETRY_DELAY);
                read_registry_file_once(&path)
            });
            raw.files.push(RawRegistryFile {
                config_dir: dir.clone(),
                file_pid,
                content,
            });
        }
    }
    raw
}

/// Validate a [`RawRegistry`] against `snapshot` into [`RegistryRow`]s.
///
/// - A parseable row is validated by [`registry_row_validity`].
/// - A file that will not read/parse (or carries no `sessionId`) whose
///   FILE-NAME pid may be a live claude ([`pid_may_be_live_claude`]) becomes an
///   [`UnknownRow::UnreadableFile`] row with an EMPTY session id — it may be
///   any session's holder (2026-10-23 review: dropping it let a mid-write
///   second holder vanish and the migration read `Confirmed`). Such a file
///   for a pid that is not a live claude is stale and dropped.
/// - Each unlistable `sessions/` dir, and a registry that was never read
///   (`complete == false`), becomes one pid-0 [`UnknownRow::RegistryDirUnreadable`]
///   row.
///
/// Sorted by `(config_dir, pid)`.
pub fn rows_from_raw(
    raw: &RawRegistry,
    snapshot: &crate::process_capture::process_tree::ProcessSnapshot,
) -> Vec<RegistryRow> {
    let mut out = Vec::new();
    if !raw.complete {
        out.push(RegistryRow {
            pid: 0,
            session_id: String::new(),
            config_dir: std::path::PathBuf::new(),
            kind: None,
            validity: RowValidity::Unknown(UnknownRow::RegistryDirUnreadable),
        });
    }
    for (dir, _why) in &raw.dir_errors {
        out.push(RegistryRow {
            pid: 0,
            session_id: String::new(),
            config_dir: dir.clone(),
            kind: None,
            validity: RowValidity::Unknown(UnknownRow::RegistryDirUnreadable),
        });
    }
    for file in &raw.files {
        let parsed = file
            .content
            .as_ref()
            .ok()
            .and_then(|text| parse_registry_row(text, &file.config_dir, snapshot));
        if let Some(row) = parsed {
            out.push(row);
            continue;
        }
        let Some(pid) = file.file_pid else { continue };
        let table_unknown = table_unknown(snapshot);
        if table_unknown || pid_may_be_live_claude(pid, snapshot) {
            out.push(RegistryRow {
                pid,
                session_id: String::new(),
                config_dir: file.config_dir.clone(),
                kind: None,
                validity: if table_unknown {
                    RowValidity::Unknown(UnknownRow::ProcessTableUnreadable)
                } else {
                    RowValidity::Unknown(UnknownRow::UnreadableFile)
                },
            });
        }
    }
    out.sort_by(|a, b| a.config_dir.cmp(&b.config_dir).then(a.pid.cmp(&b.pid)));
    out
}

/// [`read_raw_registry`] then [`rows_from_raw`] — blocking. An unreadable
/// process table is NOT fail-open: every row then reads
/// [`UnknownRow::ProcessTableUnreadable`], which is how a consumer tells "no
/// evidence" from "no duplicates".
pub fn read_registry_rows(
    config_dirs: &[std::path::PathBuf],
    snapshot: &crate::process_capture::process_tree::ProcessSnapshot,
) -> Vec<RegistryRow> {
    rows_from_raw(&read_raw_registry(config_dirs), snapshot)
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
/// When several files name the same id (a "22 of 80" count once said so, measured without a procStart check — see the module doc),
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
        // Same session id reported by two live processes — the shape the uncorrected "22 of 80" count described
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
        // Two live processes on one id (module doc) — a fork. Each process keeps its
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

    // ── Registry-row validity (plan 2026-10-21 Phase 3) ──────────────────

    use crate::process_capture::process_tree::ProcessSnapshot;

    /// A snapshot holding `claude.exe` pids with the given FILETIME creation
    /// times, plus one non-claude process so the table is never empty.
    fn snap_with(claudes: &[(u32, u64)]) -> ProcessSnapshot {
        let mut s = ProcessSnapshot::default();
        s.stale = false; // a filled fixture is a fresh read (`Default` is UNKNOWN)
        s.names.insert(1, "System".to_string());
        for (pid, ft) in claudes {
            s.names.insert(*pid, "claude.exe".to_string());
            s.creation_filetimes.insert(*pid, *ft);
        }
        s
    }

    const W: Option<&str> = Some("win32:spaceship");

    /// A registry `procStart` 8 ticks after the snapshot value (the
    /// µs-truncated gap CIM used to produce, kept as margin — see
    /// [`PROC_START_TOLERANCE_TICKS`]) is the same process: VALID. A 10-tick
    /// (1 µs) gap is not.
    ///
    /// Mutation check: changing `< PROC_START_TOLERANCE_TICKS` to `== 0`
    /// fails the first assertion; to `<= 10` fails the boundary one.
    #[test]
    fn validity_matches_at_microsecond_granularity() {
        let snap = snap_with(&[(28448, 134_369_923_919_058_640)]);
        assert_eq!(
            registry_row_validity(28448, Some("134369923919058648"), W, &snap),
            RowValidity::Valid
        );
        assert_eq!(
            registry_row_validity(28448, Some("134369923919058650"), W, &snap),
            RowValidity::Stale(StaleRow::ProcStartMismatch),
            "a 10-tick gap is a different microsecond"
        );
    }

    /// The pid-38920 fixture: a live claude now holding paktis `f2a062c0`
    /// under a valid row, while a stale tiohorst row still names it with
    /// `b4c069ec` and a procStart 0.8 days older. Only procStart tells them
    /// apart — the pid IS a countable claude.
    #[test]
    fn a_reused_pid_row_is_stale_even_though_the_pid_is_a_live_claude() {
        let snap = snap_with(&[(38920, 134_369_938_253_255_450)]);
        assert_eq!(
            registry_row_validity(38920, Some("134369938253255456"), W, &snap),
            RowValidity::Valid,
            "paktis f2a062c0 — the pid's own row"
        );
        assert_eq!(
            registry_row_validity(38920, Some("134369219930444954"), W, &snap),
            RowValidity::Stale(StaleRow::ProcStartMismatch),
            "tiohorst b4c069ec — a dead session's file on a reused pid"
        );
    }

    #[test]
    fn validity_dead_pid_is_stale_and_unknowns_are_typed() {
        let snap = snap_with(&[(7, 1_000)]);
        // Dead pid: stale even with no procStart.
        assert_eq!(
            registry_row_validity(99, None, W, &snap),
            RowValidity::Stale(StaleRow::PidNotLiveClaude)
        );
        // Pid alive but not a claude image (reused by another program).
        assert_eq!(
            registry_row_validity(1, Some("1000"), W, &snap),
            RowValidity::Stale(StaleRow::PidNotLiveClaude)
        );
        // Older CLI: no procStart → UNKNOWN, never valid.
        assert_eq!(
            registry_row_validity(7, None, W, &snap),
            RowValidity::Unknown(UnknownRow::NoProcStart)
        );
        assert_eq!(
            registry_row_validity(7, Some("abc"), W, &snap),
            RowValidity::Unknown(UnknownRow::MalformedProcStart)
        );
        // A `linux:` row needs the pid's `/proc` start ticks, which this
        // (Windows-shaped) snapshot does not carry: UNKNOWN, not a mismatch.
        assert_eq!(
            registry_row_validity(7, Some("1000"), Some("linux:box"), &snap),
            RowValidity::Unknown(UnknownRow::CreationTimeUnavailable)
        );
        // A clock this runner does not compare, or none named at all.
        assert_eq!(
            registry_row_validity(7, Some("1000"), Some("darwin:box"), &snap),
            RowValidity::Unknown(UnknownRow::UnsupportedPidDomain)
        );
        assert_eq!(
            registry_row_validity(7, Some("1000"), None, &snap),
            RowValidity::Unknown(UnknownRow::UnsupportedPidDomain)
        );
        // A claude whose creation time the snapshot does not carry.
        let mut no_ft = snap_with(&[]);
        no_ft.names.insert(7, "claude.exe".to_string());
        assert_eq!(
            registry_row_validity(7, Some("1000"), W, &no_ft),
            RowValidity::Unknown(UnknownRow::CreationTimeUnavailable)
        );
        // Unreadable table outranks everything.
        assert_eq!(
            registry_row_validity(7, Some("1000"), W, &ProcessSnapshot::default()),
            RowValidity::Unknown(UnknownRow::ProcessTableUnreadable)
        );
    }

    /// `read_registry_rows` keeps every file (no pid filter) and stamps each
    /// with its validity — including the incident's real file shape, which
    /// carries `procStart`/`pidDomain` as strings.
    #[test]
    fn read_registry_rows_validates_every_file() {
        let root = tmpdir("validated");
        let acct = root.join(".claude-paktis");
        let sdir = acct.join("sessions");
        fs::write(
            sdir.join("46416.json"),
            r#"{"pid":46416,"sessionId":"0c4e3025","cwd":"D:\\qontinui-root","procStart":"134369000000000005","pidDomain":"win32:spaceship","kind":"interactive","entrypoint":"cli","status":"busy"}"#,
        )
        .unwrap();
        fs::write(sdir.join("51.json"), r#"{"pid":51,"sessionId":"dead"}"#).unwrap();
        fs::write(sdir.join("52.json"), "{garbage").unwrap();
        let snap = snap_with(&[(46416, 134_369_000_000_000_000)]);

        let rows = read_registry_rows(&[acct.clone()], &snap);
        assert_eq!(
            rows.len(),
            2,
            "the malformed file is skipped, the dead one kept"
        );
        let live = rows.iter().find(|r| r.pid == 46416).unwrap();
        assert_eq!(live.validity, RowValidity::Valid);
        assert_eq!(live.session_id, "0c4e3025");
        assert_eq!(live.config_dir, acct);
        assert!(live.is_interactive());
        let dead = rows.iter().find(|r| r.pid == 51).unwrap();
        assert_eq!(
            dead.validity,
            RowValidity::Stale(StaleRow::PidNotLiveClaude)
        );
        let _ = fs::remove_dir_all(&root);
    }

    /// Round-12 S1: valid JSON that fails the typed parse (here `procStart`
    /// as a NUMBER, `status` as an object) is read leniently — its real id,
    /// kind and procStart — instead of becoming an id-less `UnreadableFile`
    /// row that reads as a possible holder of every session. Torn content
    /// still yields `None` (and stays `UnreadableFile` in `rows_from_raw`).
    ///
    /// Mutation check: returning `None` on a typed-parse error again fails
    /// the first assertion.
    #[test]
    fn a_registry_file_with_unexpected_field_types_is_read_leniently() {
        let snap = snap_with(&[(46416, 134_369_000_000_000_000)]);
        let future = r#"{"pid":46416,"sessionId":"0c4e3025","procStart":134369000000000005,"pidDomain":"win32:spaceship","kind":"sdk-cli","status":{"busy":true}}"#;
        let row = parse_registry_row(future, Path::new("c"), &snap).expect("read leniently");
        assert_eq!(row.session_id, "0c4e3025");
        assert_eq!(row.kind.as_deref(), Some("sdk-cli"));
        assert!(!row.is_interactive());
        assert_eq!(
            row.validity,
            registry_row_validity(
                46416,
                Some("134369000000000005"),
                Some("win32:spaceship"),
                &snap
            )
        );
        assert_eq!(parse_registry_row("{torn", Path::new("c"), &snap), None);
        assert_eq!(
            parse_registry_row(r#"{"pid":46416,"procStart":1}"#, Path::new("c"), &snap),
            None,
            "no sessionId: not a row"
        );

        let raw = RawRegistry {
            files: vec![RawRegistryFile {
                config_dir: PathBuf::from("c"),
                file_pid: Some(46416),
                content: Ok(future.to_string()),
            }],
            dir_errors: Vec::new(),
            complete: true,
        };
        let rows = rows_from_raw(&raw, &snap);
        assert_eq!(rows.len(), 1);
        assert_eq!(
            rows[0].session_id, "0c4e3025",
            "not an id-less UnreadableFile row"
        );
    }

    #[test]
    fn registry_row_kind_absent_counts_as_interactive_but_sdk_does_not() {
        let snap = snap_with(&[]);
        let r = |kind: Option<&str>| RegistryRow {
            pid: 1,
            session_id: "s".into(),
            config_dir: PathBuf::from("c"),
            kind: kind.map(str::to_string),
            validity: registry_row_validity(1, None, None, &snap),
        };
        assert!(r(None).is_interactive());
        assert!(r(Some("interactive")).is_interactive());
        assert!(!r(Some("sdk")).is_interactive());
    }

    // ── 2026-10-23 review fixes ─────────────────────────────────────────────

    fn raw_file(cfg: &str, pid: Option<u32>, content: Result<&str, &str>) -> RawRegistryFile {
        RawRegistryFile {
            config_dir: PathBuf::from(cfg),
            file_pid: pid,
            content: content.map(str::to_string).map_err(str::to_string),
        }
    }

    /// Fix 2: a live claude's file that would not read or parse becomes an
    /// UNKNOWN row with an EMPTY id (it may hold any session) — never dropped.
    /// The same for a dead pid is stale noise and IS dropped. An unlistable
    /// `sessions/` dir, and a registry that was never read, are one pid-0
    /// `RegistryDirUnreadable` row each.
    ///
    /// Mutation checks: dropping the unreadable-file arm loses the pid-7 row;
    /// dropping the `!raw.complete` row or the `dir_errors` loop fails the
    /// pid-0 assertions.
    #[test]
    fn rows_from_raw_keeps_what_it_could_not_read_as_unknown() {
        let snap = snap_with(&[(7, 1_000), (9, 1_000), (11, 1_000)]);
        let raw = RawRegistry {
            files: vec![
                raw_file(".claude-a", Some(7), Err("not JSON: EOF")),
                raw_file(".claude-a", Some(8), Err("not JSON: EOF")),
                raw_file(".claude-a", Some(9), Ok(r#"{"pid":9}"#)),
                raw_file(
                    ".claude-a",
                    Some(11),
                    Ok(r#"{"pid":11,"sessionId":"s11","procStart":"1000","pidDomain":"win32:h"}"#),
                ),
                raw_file(".claude-a", None, Err("read failed")),
            ],
            dir_errors: vec![(PathBuf::from(".claude-b"), "access denied".into())],
            complete: true,
        };
        let rows = rows_from_raw(&raw, &snap);
        let by_pid = |pid: u32| {
            rows.iter()
                .filter(move |r| r.pid == pid)
                .collect::<Vec<_>>()
        };
        assert_eq!(by_pid(7).len(), 1);
        assert_eq!(by_pid(7)[0].session_id, "");
        assert_eq!(
            by_pid(7)[0].validity,
            RowValidity::Unknown(UnknownRow::UnreadableFile)
        );
        assert!(by_pid(8).is_empty(), "a dead pid's torn file is noise");
        assert_eq!(
            by_pid(9)[0].validity,
            RowValidity::Unknown(UnknownRow::UnreadableFile),
            "an id-less file of a live claude is as unknown as a torn one"
        );
        assert_eq!(by_pid(11)[0].validity, RowValidity::Valid);
        let dir_rows = by_pid(0);
        assert_eq!(dir_rows.len(), 1);
        assert_eq!(dir_rows[0].config_dir, PathBuf::from(".claude-b"));
        assert_eq!(
            dir_rows[0].validity,
            RowValidity::Unknown(UnknownRow::RegistryDirUnreadable)
        );

        let never_read = rows_from_raw(&RawRegistry::default(), &snap);
        assert_eq!(never_read.len(), 1);
        assert_eq!(
            never_read[0].validity,
            RowValidity::Unknown(UnknownRow::RegistryDirUnreadable)
        );

        // An unreadable table: the torn file reads ProcessTableUnreadable.
        let torn_only = RawRegistry {
            files: vec![raw_file(".claude-a", Some(7), Err("x"))],
            dir_errors: vec![],
            complete: true,
        };
        assert_eq!(
            rows_from_raw(&torn_only, &ProcessSnapshot::default())[0].validity,
            RowValidity::Unknown(UnknownRow::ProcessTableUnreadable)
        );
    }

    /// Fix 2: the disk read records — never drops — what it could not read: a
    /// torn file's content is an `Err` (after its one retry), a `sessions`
    /// path that cannot be listed is a `dir_errors` entry, and a missing
    /// `sessions/` is silent.
    ///
    /// Mutation check: restoring the old `let Ok(entries) = … else continue`
    /// loses the `dir_errors` entry.
    #[test]
    fn read_raw_registry_records_unreadable_files_and_dirs() {
        let root = tmpdir("raw");
        let acct = root.join(".claude-paktis");
        fs::write(acct.join("sessions").join("7.json"), "{torn").unwrap();
        fs::write(
            acct.join("sessions").join("8.json"),
            r#"{"pid":8,"sessionId":"s"}"#,
        )
        .unwrap();
        fs::write(acct.join("sessions").join("notes.txt"), "x").unwrap();
        let file_not_dir = root.join(".claude-broken");
        fs::create_dir_all(&file_not_dir).unwrap();
        fs::write(file_not_dir.join("sessions"), "a file, not a dir").unwrap();
        let missing = root.join(".claude-none");
        fs::create_dir_all(&missing).unwrap();

        let raw = read_raw_registry(&[acct.clone(), file_not_dir.clone(), missing]);
        assert!(raw.complete);
        assert_eq!(raw.files.len(), 2, "{:?}", raw.files);
        let torn = raw.files.iter().find(|f| f.file_pid == Some(7)).unwrap();
        assert!(torn.content.is_err(), "{torn:?}");
        let ok = raw.files.iter().find(|f| f.file_pid == Some(8)).unwrap();
        assert!(ok.content.is_ok());
        assert_eq!(raw.dir_errors.len(), 1, "{:?}", raw.dir_errors);
        assert_eq!(raw.dir_errors[0].0, file_not_dir);
        let _ = fs::remove_dir_all(&root);
    }

    /// Round-11 W1: one config dir listed under two spellings is read once.
    ///
    /// Mutation check: dropping the `seen` dedup reads the file twice.
    #[test]
    fn read_raw_registry_reads_a_twice_spelled_dir_once() {
        let root = tmpdir("twice");
        let acct = root.join(".claude-paktis");
        fs::write(
            acct.join("sessions").join("8.json"),
            r#"{"pid":8,"sessionId":"s"}"#,
        )
        .unwrap();
        let respelled = root.join(".").join(".claude-paktis");
        let mut dirs = vec![acct.clone(), respelled];
        if cfg!(windows) {
            dirs.push(root.join(".CLAUDE-PAKTIS"));
        }
        let raw = read_raw_registry(&dirs);
        assert_eq!(raw.files.len(), 1, "{:?}", raw.files);
        assert_eq!(raw.files[0].config_dir, acct);
        let _ = fs::remove_dir_all(&root);
    }

    /// Fix 3: the Linux clock. `ps -o lstart=` under `TZ=UTC LC_ALL=C`, day
    /// space-padded, parses to Unix seconds; anything else does not.
    #[test]
    fn parse_lstart_utc_reads_the_ps_format() {
        assert_eq!(
            parse_lstart_utc("Fri Oct 23 09:15:30 2026"),
            Some(1_792_746_930)
        );
        assert_eq!(
            parse_lstart_utc("Sat Oct  3 09:15:30 2026"),
            Some(1_791_018_930)
        );
        assert_eq!(
            parse_lstart_utc("  Sat Oct  3 09:15:30 2026\n"),
            Some(1_791_018_930)
        );
        assert_eq!(parse_lstart_utc("2026-10-23T09:15:30Z"), None);
        assert_eq!(parse_lstart_utc(""), None);
    }

    /// Fix 3: an lstart `procStart` validates against the snapshot's `/proc`
    /// start seconds within ±`LSTART_TOLERANCE_SECS`; further off is a reused
    /// pid; a pid with no start time is UNKNOWN. The Linux `pidDomain`
    /// (`win32:<machine-id>:<pid-ns>`, sic) is accepted.
    ///
    /// Mutation checks: `<= LSTART_TOLERANCE_SECS` → `== 0` fails the +1 s
    /// case; → `<= 2` fails the +2 s case; dropping the `> 0` filter makes the
    /// zero-start case Stale.
    #[test]
    fn validity_compares_an_lstart_proc_start_to_the_second() {
        const LINUX: Option<&str> = Some("win32:4f1c2a:4026531836");
        let mut snap = snap_with(&[]);
        snap.names.insert(300, "claude".to_string());
        snap.creation_times.insert(300, 1_792_746_930);
        snap.names.insert(301, "claude".to_string());
        snap.creation_times.insert(301, 0);
        let v = |pid: u32, ps: &str| registry_row_validity(pid, Some(ps), LINUX, &snap);
        assert_eq!(v(300, "Fri Oct 23 09:15:30 2026"), RowValidity::Valid);
        assert_eq!(v(300, "Fri Oct 23 09:15:31 2026"), RowValidity::Valid);
        assert_eq!(v(300, "Fri Oct 23 09:15:29 2026"), RowValidity::Valid);
        assert_eq!(
            v(300, "Fri Oct 23 09:15:32 2026"),
            RowValidity::Stale(StaleRow::ProcStartMismatch)
        );
        assert_eq!(
            v(301, "Fri Oct 23 09:15:30 2026"),
            RowValidity::Unknown(UnknownRow::CreationTimeUnavailable)
        );
        assert_eq!(
            v(300, "yesterday"),
            RowValidity::Unknown(UnknownRow::MalformedProcStart)
        );
    }

    /// A8: one validity RULE. Given the SAME clocks for a pid — the snapshot's
    /// FILETIME, creation second and `/proc` start ticks, handed to the
    /// provider reader through `PidClock::from_snapshot` — the registry
    /// reader and the provider-row reader apply one rule
    /// ([`proc_start_validity`]) and give one answer per row: including the
    /// `linux:` start-ticks rows the registry reader used to read UNKNOWN
    /// while the provider reader validated them, and the `win32:` rows the
    /// provider reader used to accept within a whole second.
    ///
    /// What this does NOT pin: that the two readers are FED the same clocks.
    /// In production the provider reader (`claude_activity::read_provider_rows`)
    /// builds its `PidClock` from the anchor's snapshot times plus a fresh
    /// `/proc/<pid>/stat` read and `btime`/`CLK_TCK`, while the registry
    /// reader reads the tick's snapshot only, so on Linux the two can still
    /// disagree when the snapshot and the fresh `/proc` read differ (a pid the
    /// snapshot holds no start ticks for). Feeding the production clock here
    /// would read this machine's real `/proc` for fixture pids, so the test
    /// pins the shared rule only (round-20 review A4).
    ///
    /// Mutation checks: restoring the registry reader's old `linux:` arm
    /// (`UnsupportedPidDomain`) fails the two `linux` cases; restoring the
    /// provider reader's 1 s FILETIME slack fails `win32 1 s off`.
    #[test]
    fn the_registry_and_provider_readers_apply_one_rule_to_the_same_clocks() {
        use super::super::claude_activity::{
            provider_row_validity, PidClock, ProviderRowValidity, ValidityMode,
        };
        const FT: u64 = 134_369_000_000_000_000;
        const TICKS: u64 = 285_826_587;
        let mut snap = snap_with(&[(7, FT)]);
        snap.names.insert(8, "claude".to_string());
        snap.start_ticks.insert(8, TICKS);
        snap.names.insert(9, "claude".to_string()); // no clocks at all

        let cases: [(&str, u32, Option<&str>, String, &str); 7] = [
            (
                "win32 exact",
                7,
                Some("win32:h"),
                (FT + 3).to_string(),
                "valid",
            ),
            (
                "win32 1 s off",
                7,
                Some("win32:h"),
                (FT + 10_000_000).to_string(),
                "stale",
            ),
            (
                "linux ticks",
                8,
                Some("linux:h"),
                TICKS.to_string(),
                "valid",
            ),
            (
                "linux ticks off",
                8,
                Some("linux:h"),
                (TICKS - 1).to_string(),
                "stale",
            ),
            (
                "linux no ticks",
                9,
                Some("linux:h"),
                TICKS.to_string(),
                "unknown",
            ),
            (
                "win32 no filetime",
                9,
                Some("win32:h"),
                FT.to_string(),
                "unknown",
            ),
            ("no domain", 7, None, FT.to_string(), "unknown"),
        ];
        for (name, pid, domain, proc_start, want) in cases {
            let registry =
                match registry_row_validity(pid, Some(proc_start.as_str()), domain, &snap) {
                    RowValidity::Valid => "valid",
                    RowValidity::Stale(_) => "stale",
                    RowValidity::Unknown(_) => "unknown",
                };
            let body = serde_json::json!({
                "pid": pid,
                "sessionId": "s",
                "procStart": proc_start,
                "pidDomain": domain,
            })
            .to_string();
            let provider = match provider_row_validity(
                pid,
                &[(PathBuf::from("c"), body)],
                &PidClock::from_snapshot(pid, &snap),
                ValidityMode::Strict,
            ) {
                ProviderRowValidity::Valid { .. } => "valid",
                ProviderRowValidity::Stale => "stale",
                ProviderRowValidity::Unknown => "unknown",
            };
            assert_eq!((registry, provider), (want, want), "{name}");
        }
    }

    /// A8: the `linux:` clock against a snapshot's `/proc` start ticks:
    /// exact equality is the same process, any other count a reused pid.
    #[test]
    fn validity_compares_a_linux_start_ticks_row_exactly() {
        let mut snap = snap_with(&[]);
        snap.names.insert(300, "claude".to_string());
        snap.start_ticks.insert(300, 5_000_000);
        let v = |ps: &str| registry_row_validity(300, Some(ps), Some("linux:box"), &snap);
        assert_eq!(v("5000000"), RowValidity::Valid);
        assert_eq!(
            v("5000001"),
            RowValidity::Stale(StaleRow::ProcStartMismatch)
        );
        assert_eq!(
            v("Fri Oct 23 09:15:30 2026"),
            RowValidity::Unknown(UnknownRow::MalformedProcStart)
        );
    }
}
