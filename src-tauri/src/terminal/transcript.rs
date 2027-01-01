//! Claude Code transcript reader — parses JSONL session transcripts from disk.
//!
//! Reads Claude Code's on-disk session transcripts (structured JSONL with message
//! types, text blocks, plan content) without any dependency on Claude Code itself.

use crate::str_utils::truncate_str;
use qontinui_runner_lib::file_tail::read_tail_lossy;
use serde::{Deserialize, Serialize};
use std::cell::{OnceCell, RefCell};
use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::SystemTime;
use tracing::{debug, trace};

mod project_index;
pub use project_index::{folders_beneath, select_pairs, PairSelection, ProjectsIndex};

// ── Types ────────────────────────────────────────────────────────────────────

/// Metadata about a Claude Code session found on disk.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TranscriptSession {
    pub session_id: String,
    pub project_path: String,
    pub config_dir: String,
    pub message_count: usize,
    pub last_modified: String,                 // ISO 8601
    pub started_at: Option<String>,            // ISO 8601 — timestamp of first record
    pub first_message_preview: Option<String>, // first ~80 chars of first user message
    pub has_plans: bool,                       // true if any message has planContent
    pub display_name: String,                  // human-readable title derived from content
    /// Optional overrides for the two status axes the frontend's
    /// `sessionStatusModel` classifies (location: where the process is;
    /// activity: what it is doing).
    ///
    /// `None` for real on-disk transcripts (omitted from the serialized JSON
    /// via `skip_serializing_if`, preserving the wire shape for every existing
    /// consumer). `Some(...)` is set only by the debug-gated test-fixtures path
    /// (`mcp::test_fixtures`) when an injected fake session is projected into
    /// this struct, so `useSessionManager` can render a card in any
    /// location × activity cell without a real PTY tab. Values are the
    /// frontend's kebab-case `SessionLocation` / `SessionActivity` literals.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub injected_location: Option<String>,
    /// See [`Self::injected_location`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub injected_activity: Option<String>,
    /// Optional synthetic-tab spec, set only by the debug-gated test-fixtures
    /// path (`mcp::test_fixtures`) for a *tab-backed* injected fake.
    ///
    /// `None` for real on-disk transcripts (omitted from the serialized JSON
    /// via `skip_serializing_if`). When `Some(...)`, the frontend derives a
    /// minimal `TerminalTab` from it (`syntheticTabs.ts`) and feeds it through
    /// the REAL `useSessionManager` classification path, so an injected fake
    /// exercises the production exit-code arm (`Exited` / `Exited — error`)
    /// and the silent-tab-without-digest arm (`Unknown`) rather than having
    /// its status stated by the `injected_location` / `injected_activity`
    /// short-circuit.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub injected_tab: Option<InjectedTabSpec>,
    /// The REAL `--resume` name for this session: the label set via Claude's
    /// `/rename` (a `custom-title` transcript record — the LAST one wins), else
    /// the title Claude generated for the session (an `ai-title` record), else
    /// Claude's auto-generated `summary`. Distinct from [`Self::display_name`],
    /// which is a first-user-message preview and is KEPT. `None` for a
    /// transcript that carries none of the three. Computed by
    /// [`extract_resume_name_from_path`]; omitted from the wire when absent so
    /// the legacy shape is preserved (mirrors the `injected_*` idiom above).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resume_name: Option<String>,
}

/// Synthetic-tab spec carried on a *tab-backed* injected fake (see
/// `TranscriptSession::injected_tab`). Defined here (an always-compiled
/// module) rather than in the cfg-gated `mcp::test_fixtures` so the field type
/// resolves in release builds without the `test-fixtures` feature. Only ever
/// populated behind that gated seam; the frontend consumer is dead code in a
/// release build.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct InjectedTabSpec {
    /// `true` → a live synthetic tab the staleness sweep ages silent; with no
    /// transcript digest behind it the classifier reads activity `Unknown`.
    /// `false` → a dead tab whose `exit_code` the classifier reads as
    /// `Exited` / `Exited — error (code N)`.
    pub is_alive: bool,
    /// Exit code for a dead synthetic tab (`0` → `Exited`, non-zero →
    /// `Exited — error`). `None` for a live tab.
    pub exit_code: Option<i32>,
    /// Pre-age in ms for a live tab's `lastOutput` so the 60s staleness sweep
    /// classifies it stale. `None` for dead tabs.
    pub quiet_ms: Option<u64>,
}

/// A single parsed message from a Claude Code transcript.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TranscriptMessage {
    pub uuid: String,
    pub msg_type: String,             // "user" | "assistant"
    pub timestamp: String,            // ISO 8601
    pub text: String,                 // extracted plain text
    pub plan_content: Option<String>, // planContent field from user records
    pub model: Option<String>,        // from assistant records
    pub has_tool_use: bool,           // whether assistant used tools
}

/// One operator-authored prompt, projected out of a session transcript.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UserPromptRecord {
    pub uuid: String,
    pub timestamp: String,
    pub text: String,
}

/// Result of [`read_user_prompts`].
///
/// Carries the transcript's mtime so a polling caller can hand it back and get
/// `unchanged: true` with an empty body instead of a re-read — the difference
/// between a stat and parsing a 10 MB JSONL every few seconds.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UserPromptsResult {
    pub mtime_ms: u64,
    pub unchanged: bool,
    pub prompts: Vec<UserPromptRecord>,
}

/// Lightweight digest of a session's tail — used for frozen detection and work summary hints.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SessionDigest {
    pub session_id: String,
    pub config_dir: String,
    pub project_path: String,
    pub last_message_type: String,      // "user" | "assistant" | ""
    pub last_message_timestamp: String, // ISO 8601
    pub last_message_preview: String,   // last ~200 chars of text
    pub last_assistant_had_tool_use: bool,
    pub likely_frozen: bool, // heuristic: recent + mid-task + not completed
    pub work_summary_hint: String, // "Task: {first} — Last: {last_snippet}"
}

// ── Session Cache ───────────────────────────────────────────────────────────

/// Cached session entry: stores parsed metadata alongside the file's mtime
/// so we can skip re-reading files whose content hasn't changed.
struct CachedSession {
    mtime: SystemTime,
    session: Option<TranscriptSession>, // None = workflow or empty session (filtered)
}

static SESSION_CACHE: once_cell::sync::Lazy<Mutex<HashMap<PathBuf, CachedSession>>> =
    once_cell::sync::Lazy::new(|| Mutex::new(HashMap::new()));

// ── Why the accessors below exist ───────────────────────────────────────────
//
// `SESSION_CACHE` is a process-global `std::sync::Mutex`. Until 2026-08-23
// `list_sessions` took it ONCE and held it across the entire directory walk —
// every `fs::metadata`, every `fs::read_to_string`, for every transcript in
// the project dir. Any thread that then wanted the cache parked on file IO it
// had no interest in, and because the walk was also being called INLINE from
// async code (`session::reconcile`), the parked threads were tokio workers.
// Eight workers on this box, one 45s reconcile tick plus two 30s transcript
// polls each parking one, and the runtime stops scheduling anything at all —
// stage 3 of the wedge.
//
// The lock is now taken per-entry, in these three tiny synchronous helpers,
// and is NEVER held across an `fs::` call. That is enforced by construction:
// the walk has no guard in scope to hold.

/// Look one path up. `Some(hit)` when the cache has an entry for `path` whose
/// mtime still matches (the inner `Option` is the cached-as-filtered case);
/// `None` when the caller must read the file.
fn cache_lookup(path: &Path, mtime: SystemTime) -> Option<Option<TranscriptSession>> {
    let cache = SESSION_CACHE.lock().unwrap_or_else(|e| e.into_inner());
    cache
        .get(path)
        .filter(|c| c.mtime == mtime)
        .map(|c| c.session.clone())
}

/// Record one freshly-read entry.
fn cache_store(path: PathBuf, mtime: SystemTime, session: Option<TranscriptSession>) {
    let mut cache = SESSION_CACHE.lock().unwrap_or_else(|e| e.into_inner());
    cache.insert(path, CachedSession { mtime, session });
}

/// Evict entries under `project_dir` that this scan did not observe — their
/// transcript files are gone from disk. Only touches the current project dir
/// so other projects/config dirs keep their entries.
fn cache_evict_orphans(project_dir: &Path, seen: &HashSet<PathBuf>) {
    let mut cache = SESSION_CACHE.lock().unwrap_or_else(|e| e.into_inner());
    cache.retain(|path, _| !path.starts_with(project_dir) || seen.contains(path));
}

// Test seam: called once per transcript file DURING the walk, so a test can
// observe — from another thread, at that exact moment — whether the walking
// thread is holding `SESSION_CACHE`. Compiles to nothing outside `cfg(test)`.
//
// Thread-local, so only the walk on the thread that armed it is probed: a
// process-global seam also fired for every OTHER test's concurrent walk and
// made the probe count nondeterministic.
#[cfg(test)]
thread_local! {
    static WALK_PROBE: std::cell::Cell<Option<fn()>> = const { std::cell::Cell::new(None) };
}

#[cfg(test)]
fn walk_probe() {
    if let Some(f) = WALK_PROBE.with(std::cell::Cell::get) {
        f();
    }
}

#[cfg(not(test))]
#[inline(always)]
fn walk_probe() {}

// ── Config Dir Discovery ─────────────────────────────────────────────────────

/// Find the config directories holding `profile`'s transcripts on this
/// machine. Empty for a profile whose sessions do not live in per-account
/// config dirs of JSONL transcripts
/// ([`qontinui_runner_lib::session_archive::discovery::sweeps_profile`]) —
/// the sweep below is that layout's, and would hand another CLI's directories
/// to anyone else. Callers reading Claude Code transcripts pass
/// [`qontinui_runner_lib::cli_profile::claude::PROFILE`].
///
/// For such a profile it checks (in order):
/// 1. `CLAUDE_CONFIG_DIR` env var
/// 2. User-configured dirs from settings (validated for `projects/` subfolder)
/// 3. A sweep of `<claude_root>/.claude-*` — `C:\claude` on Windows, `$HOME`
///    elsewhere (`session_archive::discovery::claude_root_for`) — EVERY
///    multi-account Claude config dir on the box, not just this session's
/// 4. `~/.claude` fallback (standard location)
///
/// Step 3 was missing from this list until 2026-08-10, which made the function
/// read as session-scoped when it is in fact MACHINE-scoped: it enumerates every
/// account's transcript tree. Every caller that then scans each returned dir
/// (e.g. [`crate::session::reconcile::DiskTranscriptIndex`], the
/// transcript watcher, Past Sessions) pays for and reaches exactly "every
/// account on this machine", not only the current session's.
pub fn find_transcript_config_dirs(
    profile: &qontinui_types::cli_session::CliProfile,
) -> Vec<PathBuf> {
    if !qontinui_runner_lib::session_archive::discovery::sweeps_profile(profile) {
        return Vec::new();
    }
    // The rule itself lives in the LIB crate
    // (`session_archive::discovery::discover_account_homes`) because
    // `qontinui-pr session-archive-backfill` needs the identical sweep and is a
    // separate crate root that cannot reach this module. Only the settings
    // roster stays here — reading it needs `crate::settings`, which is
    // bin-side — so it is passed in as the `configured` argument. One rule, two
    // callers; a second copy would be the "kept in sync by shape, not by
    // import" failure mode this tree argues against everywhere else.
    claude_config_dirs_from(
        &qontinui_runner_lib::session_archive::discovery::ambient_discovery(),
        &crate::settings::get_claude_config_dirs(),
    )
}

/// [`find_transcript_config_dirs`] over explicit discovery inputs: `ambient` (what
/// the machine itself supplies) and the settings roster `configured`. One
/// composition for every caller, so a test can run it over a temp home.
pub(crate) fn claude_config_dirs_from(
    ambient: &qontinui_runner_lib::session_archive::discovery::AmbientDiscovery,
    configured: &[String],
) -> Vec<PathBuf> {
    ambient
        .discover(configured)
        .into_iter()
        .map(|home| home.config_dir)
        .collect()
}

/// Claude Code's cap on a sanitized project-dir name. A longer name is cut to
/// its first `MAX_PROJECT_DIR_NAME` characters and suffixed with `-<hash>`, and
/// that hash is not reproducible from Rust — see [`project_dir`].
const MAX_PROJECT_DIR_NAME: usize = 200;

/// Whether `project_path`'s `projects/<dir>` name is pure path arithmetic —
/// i.e. a caller can name where a session's transcript WILL land before it
/// exists. `false` past [`MAX_PROJECT_DIR_NAME`], where the on-disk name
/// carries a hash only Claude Code computes, so an absent file there proves
/// nothing.
pub(crate) fn project_dir_is_computable(project_path: &str) -> bool {
    encode_project_path(project_path).len() <= MAX_PROJECT_DIR_NAME
}

/// Encode a project path (a session's cwd) to the directory name Claude Code
/// stores its transcripts under: `<config_dir>/projects/<encoded>/`.
///
/// The rule is Claude Code's own: every UTF-16 code unit of the cwd that is not
/// ASCII `[A-Za-z0-9]` becomes `-`. It is ASCII-only and per UTF-16 unit because
/// the producer is a JS regex (`/[^a-zA-Z0-9]/g`), so `é` is one `-` and a
/// non-BMP char such as `😀` (a surrogate pair) is two. `char::is_alphanumeric`
/// would keep Unicode letters and disagree with the producer.
///
/// A trailing `/` or `\` is dropped first (a cwd never carries one, except a
/// bare root), so a settings value spelled `.../proj/` still lands on `proj`'s
/// dir.
///
/// Measured 2026-10-07 across 17 `~/.claude*/projects` dirs: this rule matched
/// 826 of 827 `(projects dir, first-record cwd)` pairs (the one miss changed cwd
/// after its first record). The encoder it replaced did not map `.`, and matched
/// 0 of the 32 dotted cwds — so every session under `~/.qontinui/…` or a
/// `.claude-*` scratch dir silently had no transcript.
///
/// Examples: `/home/u/.qontinui/x_y` → `-home-u--qontinui-x-y`,
/// `C:\Users\x\proj` → `C--Users-x-proj`.
///
/// A result longer than [`MAX_PROJECT_DIR_NAME`] is NOT the on-disk name; use
/// [`session_transcript_path`] / [`project_dir`], which resolve that case.
pub(crate) fn encode_project_path(project_path: &str) -> String {
    let trimmed = project_path.trim_end_matches(['/', '\\']);
    // Keep a bare root (`/`, `C:\`) as given: trimming it would erase the dir.
    let path = if trimmed.is_empty() || trimmed.ends_with(':') {
        project_path
    } else {
        trimmed
    };
    path.encode_utf16()
        .map(|unit| match u8::try_from(unit) {
            Ok(b) if b.is_ascii_alphanumeric() => char::from(b),
            _ => '-',
        })
        .collect()
}

/// The `<config_dir>/projects/<dir>` Claude Code uses for `project_path`.
///
/// For an encoded name of at most [`MAX_PROJECT_DIR_NAME`] chars this is pure
/// path arithmetic. Past that, Claude Code's on-disk name is
/// `<first 200 chars>-<hash>` with a hash we cannot compute, so this scans
/// `projects/` for a dir named `<first 200 chars>-…`:
///
/// - with `session_id`, the candidate holding `<session_id>.jsonl` wins;
/// - without one, the candidate whose transcripts record `project_path` as
///   their `cwd` — never a lone candidate on its own, which may be a sibling
///   cwd sharing the 200-char prefix.
///
/// When nothing matches, the untruncated encoded path is returned (it does not
/// exist), so callers' existence checks behave as before.
pub(crate) fn project_dir(
    config_dir: &Path,
    project_path: &str,
    session_id: Option<&str>,
) -> PathBuf {
    let projects = config_dir.join("projects");
    let encoded = encode_project_path(project_path);
    if encoded.len() <= MAX_PROJECT_DIR_NAME {
        return projects.join(encoded);
    }
    // `encoded` is pure ASCII, so a byte slice is a char slice.
    let prefix = format!(
        "{}-",
        encoded.get(..MAX_PROJECT_DIR_NAME).unwrap_or(&encoded)
    );
    let mut candidates: Vec<PathBuf> = fs::read_dir(&projects)
        .into_iter()
        .flatten()
        .flatten()
        .filter(|e| {
            e.file_name()
                .to_str()
                .is_some_and(|n| n.starts_with(&prefix))
        })
        .map(|e| e.path())
        .filter(|p| p.is_dir())
        .collect();
    candidates.sort();
    let found = match session_id {
        Some(sid) => {
            let file = format!("{sid}.jsonl");
            candidates.into_iter().find(|d| d.join(&file).is_file())
        }
        None => candidates
            .into_iter()
            .find(|d| dir_records_cwd(d, project_path)),
    };
    found.unwrap_or_else(|| projects.join(encoded))
}

/// Whether any transcript directly in `dir` records `cwd` as a session cwd —
/// the tiebreak between long-name dirs that share a 200-char prefix.
fn dir_records_cwd(dir: &Path, cwd: &str) -> bool {
    use std::io::{BufRead, BufReader};
    let Ok(entries) = fs::read_dir(dir) else {
        return false;
    };
    entries.flatten().any(|e| {
        let path = e.path();
        if path.extension().and_then(|x| x.to_str()) != Some("jsonl") {
            return false;
        }
        let Ok(file) = fs::File::open(&path) else {
            return false;
        };
        BufReader::new(file)
            .lines()
            .take(20)
            .map_while(Result::ok)
            .filter_map(|l| serde_json::from_str::<serde_json::Value>(&l).ok())
            .any(|v| {
                v.get("cwd")
                    .and_then(|c| c.as_str())
                    .is_some_and(|c| same_cwd(c, cwd))
            })
    })
}

/// The path the project folder `<config_dir>/projects/<folder>` stands for, as a
/// transcript in it recorded it; `None` when none did. A folder name cannot be
/// decoded back to its path, and a session may move to another folder after its
/// start, so only a recorded path that encodes to this very name counts.
///
/// A folder never changes the path it stands for, so a found path is kept. A
/// folder without one is read again: its first record may still come.
pub fn recorded_project_path(config_dir: &Path, folder: &str) -> Option<String> {
    static KNOWN: once_cell::sync::Lazy<Mutex<HashMap<PathBuf, String>>> =
        once_cell::sync::Lazy::new(Mutex::default);
    let dir = config_dir.join("projects").join(folder);
    if let Some(path) = KNOWN.lock().unwrap_or_else(|e| e.into_inner()).get(&dir) {
        return Some(path.clone());
    }
    let stands_for = |cwd: &str| {
        let encoded = encode_project_path(cwd);
        match encoded.get(..MAX_PROJECT_DIR_NAME) {
            Some(head) if encoded.len() > MAX_PROJECT_DIR_NAME => {
                folder.starts_with(&format!("{head}-"))
            }
            _ => encoded.eq_ignore_ascii_case(folder),
        }
    };
    let path = fs::read_dir(&dir)
        .ok()?
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| path.extension().is_some_and(|x| x == "jsonl"))
        .find_map(|path| {
            read_head_lines(&path, 20)?
                .lines()
                .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
                .filter_map(|record| Some(record.get("cwd")?.as_str()?.to_string()))
                .find(|cwd| stands_for(cwd))
        })?;
    KNOWN
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert(dir, path.clone());
    Some(path)
}

/// Two cwd spellings name the same dir: trailing separators ignored, `\\` and
/// `/` equal, and on Windows (case-insensitive paths) case ignored.
fn same_cwd(a: &str, b: &str) -> bool {
    fn norm(p: &str) -> String {
        let p = p.trim_end_matches(['/', '\\']).replace('\\', "/");
        if cfg!(windows) {
            p.to_lowercase()
        } else {
            p
        }
    }
    norm(a) == norm(b)
}

/// The entries of `<config_dir>/projects/`: one folder per project path.
///
/// A `projects/` that cannot be listed yields none, as an absent one does — but
/// a failure other than "not found" is logged as what it is rather than read
/// silently as absence (the re-bind gate's contract,
/// `session::reconcile::rebind_transcript_exists`; round-21 review R6). An
/// absent `projects/` is an account that never ran a session: normal, so not
/// logged.
fn project_entries(config_dir: &Path) -> impl Iterator<Item = fs::DirEntry> {
    let projects = config_dir.join("projects");
    let entries = match fs::read_dir(&projects) {
        Ok(entries) => Some(entries),
        Err(e) => {
            if e.kind() != std::io::ErrorKind::NotFound {
                debug!(
                    path = %projects.display(),
                    error = %e,
                    "transcript lookup: listing projects/ failed — no copy read from it"
                );
            }
            None
        }
    };
    entries.into_iter().flatten().flatten()
}

/// Every `projects/<dir>/<session_id>.jsonl` under `config_dir`.
fn transcript_copies_in(config_dir: &Path, session_id: &str) -> Vec<PathBuf> {
    let file = format!("{session_id}.jsonl");
    project_entries(config_dir)
        .map(|entry| entry.path().join(&file))
        .filter(|path| path.is_file())
        .collect()
}

fn modified(path: &Path) -> Option<std::time::SystemTime> {
    fs::metadata(path).and_then(|m| m.modified()).ok()
}

/// The most recently written of `copies`. One session id can exist in several
/// places: the runner copies a transcript between accounts
/// (`account_migration`, `respawn`) and never touches the source, so the
/// source is a FROZEN copy and the newest file is the live one.
fn newest(copies: impl IntoIterator<Item = PathBuf>) -> Option<PathBuf> {
    copies.into_iter().max_by_key(|p| modified(p))
}

/// Locate the on-disk transcript for `session_id` WITHOUT knowing its project
/// path, by sweeping every Claude config dir on this machine
/// ([`find_transcript_config_dirs`] is MACHINE-scoped), plus `also_in` when the
/// caller recorded one, for `projects/*/<session_id>.jsonl`. Session ids are
/// unique, but a migrated session leaves frozen copies behind, so the NEWEST
/// copy wins rather than the first one found.
///
/// The one by-id resolver: the turn-ending shadow uses it when it holds only a
/// session id, and the by-path resolvers fall back to it when the computed
/// path misses (a cwd that changed after the first record, an encoding drift).
pub(crate) fn find_transcript_by_session_id(
    also_in: Option<&Path>,
    session_id: &str,
) -> Option<PathBuf> {
    let mut dirs = find_transcript_config_dirs(&qontinui_runner_lib::cli_profile::claude::PROFILE);
    if let Some(dir) = also_in {
        dirs.push(dir.to_path_buf());
    }
    newest_copy_among(&dirs, session_id)
}

/// The newest `<session_id>.jsonl` under any of `config_dirs`.
fn newest_copy_among(config_dirs: &[PathBuf], session_id: &str) -> Option<PathBuf> {
    let mut seen = HashSet::new();
    newest(
        config_dirs
            .iter()
            .filter(|d| seen.insert(d.as_path()))
            .flat_map(|config_dir| transcript_copies_in(config_dir, session_id)),
    )
}

/// Transcript lookups for a caller that asks about MANY sessions at once (the
/// Previous Sessions listing). It gives the answers [`find_transcript_config_dirs`]
/// and [`find_transcript_by_session_id`] give, without paying for them per
/// session: the config dirs are discovered once, and the `projects/` folders of
/// a config dir are listed at most once, each on the first lookup that needs it.
/// Asked one session at a time, a listing with many deleted transcripts walks
/// every project folder on the machine once per missing transcript.
///
/// A snapshot of the disk, not a cache: build one per request and drop it.
pub(crate) struct TranscriptFinder {
    config_dirs: OnceCell<Vec<PathBuf>>,
    /// Config dir -> session id -> that session's copies there, in the order
    /// [`transcript_copies_in`] finds them.
    listed: RefCell<HashMap<PathBuf, HashMap<String, Vec<PathBuf>>>>,
}

impl TranscriptFinder {
    /// Over every Claude config dir on this machine, discovered on first use.
    pub(crate) fn on_this_machine() -> Self {
        Self {
            config_dirs: OnceCell::new(),
            listed: RefCell::default(),
        }
    }

    /// Over exactly `config_dirs`.
    #[cfg(test)]
    pub(crate) fn over(config_dirs: Vec<PathBuf>) -> Self {
        Self {
            config_dirs: OnceCell::from(config_dirs),
            listed: RefCell::default(),
        }
    }

    pub(crate) fn config_dirs(&self) -> &[PathBuf] {
        self.config_dirs.get_or_init(|| {
            find_transcript_config_dirs(&qontinui_runner_lib::cli_profile::claude::PROFILE)
        })
    }

    /// The newest `<session_id>.jsonl` under any of the config dirs, plus
    /// `also_in` when the caller recorded one: [`find_transcript_by_session_id`]
    /// over this finder's listing.
    pub(crate) fn newest_copy(&self, also_in: Option<&Path>, session_id: &str) -> Option<PathBuf> {
        let mut listed = self.listed.borrow_mut();
        let mut seen = HashSet::new();
        let mut copies = Vec::new();
        for dir in self
            .config_dirs()
            .iter()
            .map(PathBuf::as_path)
            .chain(also_in)
        {
            if !seen.insert(dir) {
                continue;
            }
            let by_id = listed
                .entry(dir.to_path_buf())
                .or_insert_with(|| transcript_names_in(dir));
            let found = by_id.get(session_id).into_iter().flatten();
            copies.extend(found.filter(|path| path.is_file()).cloned());
        }
        newest(copies)
    }
}

/// Every `projects/<dir>/<id>.jsonl` under `config_dir`, by id. Names only: a
/// file is looked at when its session is asked for.
fn transcript_names_in(config_dir: &Path) -> HashMap<String, Vec<PathBuf>> {
    let mut by_id: HashMap<String, Vec<PathBuf>> = HashMap::new();
    for project in project_entries(config_dir) {
        let Ok(files) = fs::read_dir(project.path()) else {
            continue; // a plain file, or a folder that cannot be listed
        };
        for file in files.flatten() {
            let name = file.file_name();
            if let Some(id) = name.to_str().and_then(|n| n.strip_suffix(".jsonl")) {
                by_id.entry(id.to_string()).or_default().push(file.path());
            }
        }
    }
    by_id
}

/// The transcript a reader of one known session should open: the NEWEST copy
/// of `<session_id>.jsonl` under `config_dir` or any other Claude config dir on
/// this machine, else [`session_transcript_path`] (which does not exist, so the
/// caller's existence check fails as before).
///
/// Newest rather than "the exact path in `config_dir`": a migrated session's
/// frozen copy sits at the SAME encoded path in its old config dir
/// (`session_carry::copy_transcript` keeps the project dir), so callers
/// that loop over config dirs would otherwise read the frozen copy whenever its
/// dir came first. The exact path in each config dir is checked first (a few
/// `stat`s); the full `projects/*` sweep runs only when none exists.
fn existing_session_transcript(config_dir: &Path, project_path: &str, session_id: &str) -> PathBuf {
    let mut dirs = vec![config_dir.to_path_buf()];
    dirs.extend(find_transcript_config_dirs(
        &qontinui_runner_lib::cli_profile::claude::PROFILE,
    ));
    let mut seen = HashSet::new();
    dirs.retain(|d| seen.insert(d.clone()));
    newest(
        dirs.iter()
            .map(|d| session_transcript_path(d, project_path, session_id))
            .filter(|p| p.is_file()),
    )
    .or_else(|| newest_copy_among(&dirs, session_id))
    .unwrap_or_else(|| session_transcript_path(config_dir, project_path, session_id))
}

/// The transcript of `session_id` held by `config_dir` ITSELF: the exact
/// encoded path, else the newest copy under another `projects/<dir>/` of the
/// same config dir. For a per-account view (one listed session = one copy),
/// where reading another account's copy would mislabel it — and for the
/// binder's confirmed-record re-bind, whose PTY cwd is not the session's when
/// `claude` was started in a subdirectory (`cd sub && claude`).
pub(crate) fn session_transcript_in(
    config_dir: &Path,
    project_path: &str,
    session_id: &str,
) -> PathBuf {
    let path = session_transcript_path(config_dir, project_path, session_id);
    if path.is_file() {
        return path;
    }
    newest(transcript_copies_in(config_dir, session_id)).unwrap_or(path)
}

/// Absolute path to the on-disk JSONL transcript for a `(config_dir,
/// project_path, session_id)` triple, whether or not it exists.
///
/// `<config_dir>/projects/<encoded(project_path)>/<session_id>.jsonl`, with the
/// over-200-char project dir resolved by [`project_dir`]. Exposed so the
/// chat-resume path (Phase 3, restart resilience) can probe whether a lossless
/// `--resume` is possible before deciding to fall back to a lossy output_log
/// summary.
pub fn session_transcript_path(config_dir: &Path, project_path: &str, session_id: &str) -> PathBuf {
    project_dir(config_dir, project_path, Some(session_id)).join(format!("{}.jsonl", session_id))
}

/// The config dirs a `--resume` probe searches: every account on this machine
/// ([`find_transcript_config_dirs`]) plus `extra` — the dir the caller would spawn
/// under — when the sweep did not already find it.
pub fn transcript_search_dirs(extra: Option<&str>) -> Vec<PathBuf> {
    search_dirs_with(
        find_transcript_config_dirs(&qontinui_runner_lib::cli_profile::claude::PROFILE),
        extra,
    )
}

/// [`transcript_search_dirs`] over an explicit sweep — the seam its test drives.
fn search_dirs_with(mut dirs: Vec<PathBuf>, extra: Option<&str>) -> Vec<PathBuf> {
    if let Some(extra) = extra {
        let extra = PathBuf::from(extra);
        if !dirs.iter().any(|d| d == &extra) {
            dirs.push(extra);
        }
    }
    dirs
}

/// The first of `config_dirs` that holds the on-disk transcript of
/// `(project_path, session_id)` at [`session_transcript_path`] — i.e. the
/// account a `--resume <session_id>` must run under to find its conversation.
/// `None` when no dir holds it.
pub fn config_dir_holding_transcript(
    config_dirs: &[PathBuf],
    project_path: &str,
    session_id: &str,
) -> Option<PathBuf> {
    config_dirs
        .iter()
        .find(|cfg| session_transcript_path(cfg, project_path, session_id).is_file())
        .cloned()
}

// ── Which account a `--resume` must run under ─────────────────────────────────

/// How a `--resume <session_id>` must be launched so the child finds its
/// conversation. Shared by every resume seam (the agentic phase, chat resume),
/// so the transcript-follows-the-account rule has one implementation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ResumeAccount {
    /// Pin the child's `CLAUDE_CONFIG_DIR` to this dir — the config dir that
    /// holds the transcript (a roster account's, or the ambient default's),
    /// whose `.credentials.json` is live. Carried as `AccountChoice::Pinned`.
    Pinned(String),
    /// The transcript is under the ambient default location (the dir a child
    /// with no `CLAUDE_CONFIG_DIR` inherits), a spawn with no account resolves
    /// there too, and that account is live. Resume WITHOUT setting an account:
    /// pinning that dir explicitly would move the child's global config from
    /// `~/.claude.json` to `$CLAUDE_CONFIG_DIR/.claude.json` (losing user-level
    /// MCP servers, onboarding and project trust), and a macOS login off the
    /// Keychain item Claude Code reads for the default location.
    Ambient,
    /// A `--resume` cannot find its conversation (or the account that holds it
    /// cannot authenticate): start fresh / fall back to a replay summary.
    /// `reason` is what the caller logs.
    NotResumable { reason: String },
}

impl ResumeAccount {
    /// The session account carrier this decision launches with —
    /// `(account, inherit_ambient_account)` as `AiSessionContext` /
    /// `AiSessionConfig` carry them — or `Err(reason)` when it is not
    /// resumable. `Pinned` → `(Some(AccountChoice::Pinned(dir)), false)`;
    /// `Ambient` → `(None, true)`: no account, and no pick either.
    pub(crate) fn into_session_account(
        self,
    ) -> Result<(Option<crate::ai_provider::AccountChoice>, bool), String> {
        match self {
            ResumeAccount::Pinned(dir) => {
                Ok((Some(crate::ai_provider::AccountChoice::Pinned(dir)), false))
            }
            ResumeAccount::Ambient => Ok((None, true)),
            ResumeAccount::NotResumable { reason } => Err(reason),
        }
    }
}

/// What [`decide_resume_account`] decides over.
pub(crate) struct ResumeAccountProbe<'a> {
    /// The config dirs searched for the transcript, in order.
    pub search_dirs: &'a [PathBuf],
    pub project_path: &'a str,
    pub session_id: &'a str,
    /// The dir a child spawned with no `CLAUDE_CONFIG_DIR` inherits
    /// ([`ambient_claude_config_dir`]).
    pub ambient_dir: Option<&'a Path>,
    /// What the spawn's no-choice resolution names
    /// (`get_effective_config_dir_for(cli, None)`) — the dir an [`Ambient`]
    /// resume actually runs under. Anything but `None` or the ambient dir
    /// itself would put the resume on another account.
    ///
    /// [`Ambient`]: ResumeAccount::Ambient
    pub no_choice_dir: Option<&'a str>,
}

/// Decide which account a `--resume` runs under.
///
/// The transcript's location is ground truth: the first of `search_dirs`
/// holding `session_transcript_path(dir, project_path, session_id)` owns the
/// conversation.
///
/// - A transcript under the AMBIENT default, while a spawn with no account
///   resolves to that same dir (or to nothing), is [`ResumeAccount::Ambient`]
///   when that account is live by either check — `has_valid_credentials` (the
///   `<dir>/.credentials.json` check) or `ambient_has_valid_credentials`
///   (`default_location_has_valid_credentials`, which also sees the macOS
///   Keychain). It is NOT pinned even with file credentials: setting
///   `CLAUDE_CONFIG_DIR` explicitly — even to `~/.claude` — makes Claude Code
///   read its global config from `$CLAUDE_CONFIG_DIR/.claude.json` instead of
///   `~/.claude.json`, and the child loses the operator's user-level MCP
///   servers, onboarding state and project trust.
/// - Any other holding dir that passes `has_valid_credentials` is
///   [`ResumeAccount::Pinned`] to it: a pin names the account explicitly, so
///   the no-choice resolution cannot move it. That includes the ambient
///   default when the no-choice resolution would land elsewhere — there the
///   pin is the only way to keep the resume on the transcript's account.
/// - Anything else is [`ResumeAccount::NotResumable`].
pub(crate) fn decide_resume_account(
    probe: &ResumeAccountProbe<'_>,
    has_valid_credentials: impl Fn(&str) -> bool,
    ambient_has_valid_credentials: impl FnOnce() -> bool,
) -> ResumeAccount {
    let Some(dir) =
        config_dir_holding_transcript(probe.search_dirs, probe.project_path, probe.session_id)
    else {
        return ResumeAccount::NotResumable {
            reason: format!(
                "no transcript for it under any of {} config dir(s) for cwd {}",
                probe.search_dirs.len(),
                probe.project_path
            ),
        };
    };
    let dir_str = dir.to_string_lossy().to_string();
    let under_ambient = probe
        .ambient_dir
        .is_some_and(|ambient| same_dir(ambient, &dir));
    let no_choice_elsewhere = probe
        .no_choice_dir
        .filter(|d| !same_dir(Path::new(d), &dir));

    if under_ambient && no_choice_elsewhere.is_none() {
        if has_valid_credentials(&dir_str) || ambient_has_valid_credentials() {
            return ResumeAccount::Ambient;
        }
        return ResumeAccount::NotResumable {
            reason: format!(
                "its transcript is under the ambient default {dir_str}, which has no valid credentials"
            ),
        };
    }
    if has_valid_credentials(&dir_str) {
        return ResumeAccount::Pinned(dir_str);
    }
    if let (true, Some(other)) = (under_ambient, no_choice_elsewhere) {
        return ResumeAccount::NotResumable {
            reason: format!(
                "its transcript is under the ambient default {dir_str}, whose login only the \
                 default-location check can see, but a spawn with no account resolves to {other}"
            ),
        };
    }
    ResumeAccount::NotResumable {
        reason: format!(
            "its transcript is under {dir_str}, whose account has no valid credentials"
        ),
    }
}

/// [`decide_resume_account`] on this machine: every account's dir plus
/// `extra` searched ([`transcript_search_dirs`]), the real ambient default,
/// the real credential checks, and the no-choice resolution of `cli_settings`.
pub(crate) fn resume_account_on_this_machine(
    extra: Option<&str>,
    project_path: &str,
    session_id: &str,
    cli_settings: &crate::settings::ClaudeCliSettings,
) -> ResumeAccount {
    let search_dirs = transcript_search_dirs(extra);
    let ambient_dir = ambient_claude_config_dir();
    let (no_choice_dir, _source) =
        crate::ai_provider::get_effective_config_dir_for(cli_settings, None);
    decide_resume_account(
        &ResumeAccountProbe {
            search_dirs: &search_dirs,
            project_path,
            session_id,
            ambient_dir: ambient_dir.as_deref(),
            no_choice_dir: no_choice_dir.as_deref(),
        },
        crate::ai_provider::oauth_refresh::has_valid_credentials,
        crate::ai_provider::oauth_refresh::default_location_has_valid_credentials,
    )
}

/// The config dir a `claude` child inherits when the spawn sets no
/// `CLAUDE_CONFIG_DIR`: the runner's own `$CLAUDE_CONFIG_DIR` when set, else
/// `~/.claude` (Claude Code's default).
pub(crate) fn ambient_claude_config_dir() -> Option<PathBuf> {
    match std::env::var_os("CLAUDE_CONFIG_DIR") {
        Some(dir) if !dir.is_empty() => Some(PathBuf::from(dir)),
        _ => dirs::home_dir().map(|home| home.join(".claude")),
    }
}

/// The config dir a spawn's child actually runs under: the dir the spawn
/// resolved, else (`None` — no `CLAUDE_CONFIG_DIR` set) the ambient default it
/// inherits ([`ambient_claude_config_dir`]). `None` only with neither (no home
/// dir).
pub(crate) fn child_config_dir(resolved: Option<&str>) -> Option<String> {
    child_config_dir_with(resolved, ambient_claude_config_dir())
}

/// [`child_config_dir`] with the ambient dir passed in. PURE.
pub(crate) fn child_config_dir_with(
    resolved: Option<&str>,
    ambient: Option<PathBuf>,
) -> Option<String> {
    resolved
        .map(str::to_string)
        .or_else(|| ambient.map(|p| p.to_string_lossy().to_string()))
}

/// Whether two config-dir spellings name the same dir: equal as paths, equal
/// once both canonicalize (a symlinked `~/.claude`, a `..` segment), or — when
/// either does not exist — equal once separators are unified and a trailing
/// separator dropped (case-folded on Windows), so the ambient
/// `C:\Users\x\.claude` and a roster `C:/Users/x/.claude` are one account.
pub(crate) fn same_dir(a: &Path, b: &Path) -> bool {
    if a == b {
        return true;
    }
    if let (Ok(ca), Ok(cb)) = (fs::canonicalize(a), fs::canonicalize(b)) {
        return ca == cb;
    }
    fn normalize(p: &Path) -> String {
        let s = p.to_string_lossy().replace('\\', "/");
        let s = s.trim_end_matches('/');
        if cfg!(windows) {
            s.to_lowercase()
        } else {
            s.to_string()
        }
    }
    normalize(a) == normalize(b)
}

// ── Resume-name extraction (previous-sessions listing) ───────────────────────
//
// The `--resume` name a user actually sees is NOT the first-message preview
// [`generate_display_name`] computes. It lives in the transcript JSONL as one of
// three record kinds, in this order of authority:
//
// 1. `{"type":"custom-title","customTitle":"…"}` — the operator's explicit
//    `/rename` (Claude appends one per rename; the LAST is the current name).
// 2. `{"type":"ai-title","aiTitle":"…","sessionId":"…"}` — the title Claude
//    deliberately generated for the session.
// 3. `{"type":"summary","summary":"…"}` — the auto summary record (near the
//    HEAD).
//
// A `/rename` is the operator speaking, so it outranks any generated title; an
// `ai-title` is a deliberate titling pass, so it outranks the incidental auto
// `summary`. These helpers recover it. Kept separate from `display_name` (still
// the useful first-message preview).

/// Turn a raw transcript-sourced string into a displayable TITLE: strip ANSI
/// escapes, trim, and reject what is left if it is empty.
///
/// Titles come out of a terminal transcript, so they can carry raw SGR/OSC
/// escapes verbatim — a `/rename` whose argument was pasted from colored
/// output, or an auto-`summary` derived from one. Nothing downstream renders a
/// terminal: the session manager, the previous-sessions rows and the tab
/// titles all put the string into DOM text, where `[1;32m` shows up as
/// literal garbage in the label (and lands verbatim in every UI-Bridge element
/// `text`).
///
/// Reuses [`crate::terminal::strip_ansi`] — the runner's ONE ANSI stripper,
/// already used by the Tauri command surface and the MCP HTTP API for
/// scrollback previews. A second escape scanner here would be a second spelling
/// of one thing, free to drift on exactly the sequences that matter.
///
/// Applied at every point a raw string BECOMES a title
/// ([`last_custom_title`], [`last_ai_title`], [`last_summary`],
/// [`generate_display_name`]) rather than at the public projections, so no
/// future caller can reach an unsanitized one.
fn sanitize_title(raw: &str) -> Option<String> {
    let cleaned = crate::terminal::strip_ansi(raw);
    let trimmed = cleaned.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.to_string())
    }
}

/// Scan `lines` for the LAST `custom-title` record and return its
/// `customTitle`. A cheap substring pre-check avoids parsing every line.
fn last_custom_title<'a>(lines: impl Iterator<Item = &'a str>) -> Option<String> {
    let mut found = None;
    for line in lines {
        let line = line.trim();
        if line.is_empty() || !line.contains("custom-title") {
            continue;
        }
        if let Ok(v) = serde_json::from_str::<serde_json::Value>(line) {
            if v.get("type").and_then(|t| t.as_str()) == Some("custom-title") {
                if let Some(title) = v.get("customTitle").and_then(|t| t.as_str()) {
                    if let Some(t) = sanitize_title(title) {
                        found = Some(t);
                    }
                }
            }
        }
    }
    found
}

/// Scan `lines` for the LAST `ai-title` record and return its `aiTitle`. Same
/// shape as [`last_custom_title`] — same forward scan keeping the last hit, same
/// cheap substring pre-check, same [`sanitize_title`].
///
/// Claude writes `{"type":"ai-title","aiTitle":"…","sessionId":"…"}` when it
/// titles a session itself. It ranks BELOW `custom-title` (an explicit
/// `/rename` is the operator overriding the generated name and must keep
/// winning) and ABOVE `summary` (a deliberate title beats the incidental auto
/// summary).
fn last_ai_title<'a>(lines: impl Iterator<Item = &'a str>) -> Option<String> {
    let mut found = None;
    for line in lines {
        let line = line.trim();
        if line.is_empty() || !line.contains("ai-title") {
            continue;
        }
        if let Ok(v) = serde_json::from_str::<serde_json::Value>(line) {
            if v.get("type").and_then(|t| t.as_str()) == Some("ai-title") {
                if let Some(title) = v.get("aiTitle").and_then(|t| t.as_str()) {
                    if let Some(t) = sanitize_title(title) {
                        found = Some(t);
                    }
                }
            }
        }
    }
    found
}

/// Scan `lines` for the LAST `summary` record and return its `summary`.
fn last_summary<'a>(lines: impl Iterator<Item = &'a str>) -> Option<String> {
    let mut found = None;
    for line in lines {
        let line = line.trim();
        if line.is_empty() || !line.contains("\"summary\"") {
            continue;
        }
        if let Ok(v) = serde_json::from_str::<serde_json::Value>(line) {
            if v.get("type").and_then(|t| t.as_str()) == Some("summary") {
                if let Some(s) = v.get("summary").and_then(|t| t.as_str()) {
                    if let Some(s) = sanitize_title(s) {
                        found = Some(s);
                    }
                }
            }
        }
    }
    found
}

/// The `--resume` name for an in-memory transcript string: the LAST
/// `custom-title` (a `/rename`), else the last `ai-title` (a title Claude
/// generated for the session), else the last `summary` (the auto summary), else
/// `None`. In-memory variant — used by unit tests; the production path uses
/// [`extract_resume_name_from_path`] to avoid loading a multi-MB file.
fn extract_resume_name(content: &str) -> Option<String> {
    last_custom_title(content.lines())
        .or_else(|| last_ai_title(content.lines()))
        .or_else(|| last_summary(content.lines()))
}

/// Read the first `max_lines` lines of `path` as a newline-joined string.
/// `None` on any I/O error (fail-soft).
fn read_head_lines(path: &Path, max_lines: usize) -> Option<String> {
    use std::io::{BufRead, BufReader};
    let file = fs::File::open(path).ok()?;
    let reader = BufReader::new(file);
    let mut out = String::new();
    for line in reader.lines().take(max_lines) {
        out.push_str(&line.ok()?);
        out.push('\n');
    }
    Some(out)
}

/// Bounded-read [`extract_resume_name`] for the production path: a `/rename`
/// `custom-title` is appended near the END (scan the last ~64 KB) and Claude's
/// auto `summary` sits near the HEAD (scan the first ~40 lines), so the whole
/// (multi-MB) transcript is never loaded. Returns the LAST `custom-title`, else
/// the last `ai-title`, else the last `summary` in the head slice, else `None`.
///
/// An `ai-title` can land anywhere: Claude re-titles as the session evolves
/// (appended, so the freshest one is in the tail) but a session titled once at
/// the start and never again keeps its only record near the head. Both slices
/// are already being read, so it is checked in each — tail first, since the last
/// record written is the current title.
pub fn extract_resume_name_from_path(path: &Path) -> Option<String> {
    let tail = read_tail_lossy(path, 64 * 1024);
    if let Some(name) = tail.as_deref().and_then(|t| last_custom_title(t.lines())) {
        return Some(name);
    }
    if let Some(name) = tail.as_deref().and_then(|t| last_ai_title(t.lines())) {
        return Some(name);
    }
    let head = read_head_lines(path, 40)?;
    // `custom-title` is checked here too, and FIRST. The tail scan above misses a
    // transcript larger than 64 KB whose only `/rename` landed near the head, and
    // without this arm an `ai-title` in that same head would outrank it - inverting
    // the precedence this function documents. (On `origin/main` the head slice read
    // only `summary`, so a head-only `custom-title` was missed outright.)
    last_custom_title(head.lines())
        .or_else(|| last_ai_title(head.lines()))
        .or_else(|| last_summary(head.lines()))
}

/// Best human name for the transcript at `path` for the "previous sessions"
/// listing: the `/rename`/`summary` resume name ([`extract_resume_name_from_path`])
/// if present, else the first-user-message preview ([`generate_display_name`]).
/// `None` only when the file is unreadable/empty — the caller supplies its own
/// title/date default.
///
/// The listing asks for every session the runner has seen, and few of them are
/// still written to, so a file is read again only when it has changed.
pub fn resume_or_preview_name_from_path(path: &Path) -> Option<String> {
    type Names = HashMap<PathBuf, ((SystemTime, u64), String)>;
    static NAMES: once_cell::sync::Lazy<Mutex<Names>> = once_cell::sync::Lazy::new(Mutex::default);
    let names = || NAMES.lock().unwrap_or_else(|e| e.into_inner());

    let meta = fs::metadata(path).ok()?;
    let modified = meta.modified().ok()?;
    let version = (modified, meta.len());
    if let Some((_, name)) = names().get(path).filter(|(of, _)| *of == version) {
        return Some(name.clone());
    }
    let name = match extract_resume_name_from_path(path) {
        Some(name) => name,
        None => {
            let preview = extract_first_user_preview(&read_head_lines(path, 60)?);
            let last_modified = chrono::DateTime::<chrono::Utc>::from(modified)
                .format("%Y-%m-%dT%H:%M:%S%.3fZ")
                .to_string();
            generate_display_name(&preview, &last_modified)
        }
    };
    names().insert(path.to_path_buf(), (version, name.clone()));
    Some(name)
}

// ── Session Listing ──────────────────────────────────────────────────────────

/// List Claude Code sessions for a given project path.
///
/// Scans the config dir's `projects/{encoded_path}/` for `.jsonl` files
/// and returns metadata for each session found.
pub fn list_sessions(
    config_dir: &Path,
    project_path: &str,
) -> Result<Vec<TranscriptSession>, String> {
    let project_dir = project_dir(config_dir, project_path, None);

    if !project_dir.exists() {
        // TRACE, not DEBUG: periodic callers (the session reconciler, the
        // latest-session fallback) still reach this per probed pair, and at a
        // DEBUG filter one line per miss flooded the runner log (measured
        // 2026-10-18 at 9-11 GB/day, plan
        // `2026-10-19-runner-transcript-scan-stats-and-logs-every-missing-project-dir`).
        // The all-projects listing no longer probes absent pairs at
        // all (`ProjectsIndex` / `select_pairs`); it logs one aggregate line
        // per scan instead.
        trace!(
            "No project directory found at {:?} (encoded from '{}')",
            project_dir,
            project_path
        );
        return Ok(Vec::new());
    }

    let mut sessions = Vec::new();
    let entries = fs::read_dir(&project_dir)
        .map_err(|e| format!("Failed to read project directory {:?}: {}", project_dir, e))?;

    let mut seen: HashSet<PathBuf> = HashSet::new();

    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().and_then(|e| e.to_str()) != Some("jsonl") {
            continue;
        }
        let Some(stem) = path.file_stem().and_then(|s| s.to_str()) else {
            continue;
        };
        seen.insert(path.clone());

        // Get file mtime
        let metadata = fs::metadata(&path);
        let mtime = metadata.as_ref().ok().and_then(|m| m.modified().ok());

        // Observation point for the lock-scope test (no-op in a real build).
        walk_probe();

        // Check cache: if we've seen this file with the same mtime, reuse the
        // result. The lock is held for THIS lookup only — never across the
        // reads below.
        if let Some(mtime) = mtime {
            if let Some(cached) = cache_lookup(&path, mtime) {
                if let Some(mut s) = cached {
                    // Update project_path/config_dir in case they differ
                    s.project_path = project_path.to_string();
                    s.config_dir = config_dir.to_string_lossy().to_string();
                    sessions.push(s);
                }
                // else: cached as filtered (workflow/empty) — skip
                continue;
            }
        }

        let session_id = stem.to_string();
        let last_modified = mtime
            .map(|t| {
                // Millisecond precision so `get_latest_session_id`'s `since` filter
                // can compare against `Date.now()`-derived spawn timestamps without
                // a second-boundary truncation race that drops fresh sessions whose
                // mtime falls in the same wall-clock second as the spawn.
                chrono::DateTime::<chrono::Utc>::from(t)
                    .format("%Y-%m-%dT%H:%M:%S%.3fZ")
                    .to_string()
            })
            .unwrap_or_default();

        // Read file content for line count, preview, and plan detection
        let content = fs::read_to_string(&path).unwrap_or_default();

        // Skip workflow-spawned sessions (they use bypassPermissions)
        if is_workflow_session(&content) {
            if let Some(mt) = mtime {
                cache_store(path.clone(), mt, None);
            }
            continue;
        }

        // Count actual user/assistant messages (cheap substring check)
        let message_count = content
            .lines()
            .filter(|l| {
                l.contains("\"type\":\"user\"")
                    || l.contains("\"type\": \"user\"")
                    || l.contains("\"type\":\"assistant\"")
                    || l.contains("\"type\": \"assistant\"")
            })
            .count();

        // Skip sessions with no real messages
        if message_count == 0 {
            if let Some(mt) = mtime {
                cache_store(path.clone(), mt, None);
            }
            continue;
        }

        // Substring check for plans (cheap — no JSON parse needed)
        let has_plans = content.contains("\"planContent\"");

        // Extract first user message preview (scan first ~20 lines)
        let first_message_preview = extract_first_user_preview(&content);
        let display_name = generate_display_name(&first_message_preview, &last_modified);

        // Extract started_at from first record's timestamp
        let started_at = extract_first_timestamp(&content);

        // The real `--resume` name (last `/rename` custom-title, else the last
        // `ai-title`, else the auto summary) — bounded head+tail read off disk,
        // not the whole file.
        let resume_name = extract_resume_name_from_path(&path);

        let session = TranscriptSession {
            session_id,
            project_path: project_path.to_string(),
            config_dir: config_dir.to_string_lossy().to_string(),
            message_count,
            last_modified,
            started_at,
            first_message_preview,
            has_plans,
            display_name,
            // Real on-disk sessions never carry a status override; the
            // frontend classifies status from tab/registry/digest inputs.
            injected_location: None,
            injected_activity: None,
            injected_tab: None,
            resume_name,
        };

        if let Some(mt) = mtime {
            cache_store(path.clone(), mt, Some(session.clone()));
        }

        sessions.push(session);
    }

    // Evict orphaned cache entries: any path under this project_dir that we
    // didn't observe in this scan corresponds to a session file that was
    // deleted from disk. Only touch entries under the *current* project_dir
    // so we don't disturb cached entries for other projects/config dirs.
    // One short critical section, after all the IO is done.
    cache_evict_orphans(&project_dir, &seen);

    // Sort by last_modified descending (newest first)
    sessions.sort_by(|a, b| b.last_modified.cmp(&a.last_modified));

    Ok(sessions)
}

// ── Session Reading ──────────────────────────────────────────────────────────

/// Parse a Claude Code JSONL transcript file into structured messages.
///
/// Only extracts `user` and `assistant` message records. Skips `system`,
/// `progress`, `file-history-snapshot`, and other non-message record types.
pub fn read_session(
    config_dir: &Path,
    project_path: &str,
    session_id: &str,
) -> Result<Vec<TranscriptMessage>, String> {
    let file_path = existing_session_transcript(config_dir, project_path, session_id);

    if !file_path.exists() {
        return Err(format!("Session file not found: {:?}", file_path));
    }
    read_transcript_file(&file_path)
}

/// [`read_session`] addressed by the transcript's own path — for a caller that
/// enumerated the files itself (`transcript_search` walks
/// [`crate::session::reconcile::DiskTranscriptIndex::transcript_files`]) and
/// has no project path to re-encode.
pub fn read_transcript_file(file_path: &Path) -> Result<Vec<TranscriptMessage>, String> {
    let content = fs::read_to_string(file_path)
        .map_err(|e| format!("Failed to read session file {:?}: {}", file_path, e))?;

    let mut messages = Vec::new();

    for line in content.lines() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }

        let record: serde_json::Value = match serde_json::from_str(line) {
            Ok(v) => v,
            Err(_) => continue, // Skip malformed lines
        };

        let record_type = record
            .get("type")
            .and_then(|t| t.as_str())
            .unwrap_or_default();

        match record_type {
            "user" => {
                if let Some(msg) = parse_user_record(&record) {
                    messages.push(msg);
                }
            }
            "assistant" => {
                if let Some(msg) = parse_assistant_record(&record) {
                    messages.push(msg);
                }
            }
            _ => {
                // Skip system, progress, file-history-snapshot, etc.
            }
        }
    }

    Ok(messages)
}

/// Read ONLY the operator's own prompts from a session transcript.
///
/// Distinct from [`read_session`] on both axes that matter to a caller that
/// polls:
///
/// 1. **It filters machine-authored `user` records.** A `user` record is not
///    the same thing as something a human typed. Claude Code files slash-command
///    EXPANSIONS (`isMeta`), post-`/compact` continuation summaries
///    (`isCompactSummary`) and subagent turns (`isSidechain`) under the same
///    role, and those carry no text marker to filter on — only these JSON
///    flags, which [`TranscriptMessage`] does not preserve. Measured across 905
///    real user records here, they were 102 + 13 records totalling ~3.5 MB of
///    machine text that a text-only filter cannot distinguish from a prompt.
///
/// 2. **It returns prompts, not the whole conversation.** The same corpus's
///    largest transcript is 10.4 MB / 7,294 records, of which 108 are
///    operator prompts — so `read_session` ships ~99% assistant output that a
///    prompts view discards, on every poll.
///
/// `since_mtime_ms` short-circuits: when the file's mtime is unchanged the
/// parse is skipped entirely and `unchanged: true` comes back.
pub fn read_user_prompts(
    config_dir: &Path,
    project_path: &str,
    session_id: &str,
    since_mtime_ms: Option<u64>,
) -> Result<UserPromptsResult, String> {
    let file_path = existing_session_transcript(config_dir, project_path, session_id);

    let meta = fs::metadata(&file_path)
        .map_err(|e| format!("Session file not readable {:?}: {}", file_path, e))?;
    let mtime_ms = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0);

    // mtime 0 means we could not read a modification time at all — treat that
    // as "always changed" rather than letting an unknown masquerade as a match.
    if mtime_ms != 0 && since_mtime_ms == Some(mtime_ms) {
        return Ok(UserPromptsResult {
            mtime_ms,
            unchanged: true,
            prompts: Vec::new(),
        });
    }

    let content = fs::read_to_string(&file_path)
        .map_err(|e| format!("Failed to read session file {:?}: {}", file_path, e))?;

    let mut prompts = Vec::new();
    for line in content.lines() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let record: serde_json::Value = match serde_json::from_str(line) {
            Ok(v) => v,
            Err(_) => continue, // Skip malformed lines
        };
        if let Some(msg) = operator_prompt_record(&record) {
            prompts.push(UserPromptRecord {
                uuid: msg.uuid,
                timestamp: msg.timestamp,
                text: msg.text,
            });
        }
    }

    Ok(UserPromptsResult {
        mtime_ms,
        unchanged: false,
        prompts,
    })
}

/// The operator's own prompt in `record`, or `None` for anything else: a
/// non-`user` record, a machine-authored `user` record
/// ([`is_machine_authored_user_record`]), or one carrying no text (a bare
/// `tool_result`). Reuses the shared extractor so the prompts view and the
/// transcript panel agree on what a record's text IS — they differ only in
/// which records they keep.
fn operator_prompt_record(record: &serde_json::Value) -> Option<TranscriptMessage> {
    if record.get("type").and_then(|t| t.as_str()) != Some("user") {
        return None;
    }
    if is_machine_authored_user_record(record) {
        return None;
    }
    parse_user_record(record)
}

/// [`operator_prompt_record`]'s text for ONE raw transcript line, as a live
/// tail sees it. The review-note confirmation (`mcp::session_review`) reads
/// prompts this way so it agrees with [`read_user_prompts`] — the read the
/// Terminal page's prompts panel shows — about which lines are prompts.
pub(crate) fn operator_prompt_text_of_line(line: &str) -> Option<String> {
    let record: serde_json::Value = serde_json::from_str(line.trim()).ok()?;
    operator_prompt_record(&record).map(|msg| msg.text)
}

/// True when a `user` record was written by the harness rather than typed by
/// the operator. Each flag is Claude Code's own, and absent on a real prompt.
pub(crate) fn is_machine_authored_user_record(record: &serde_json::Value) -> bool {
    const MACHINE_FLAGS: [&str; 3] = ["isMeta", "isCompactSummary", "isSidechain"];
    MACHINE_FLAGS
        .iter()
        .any(|f| record.get(*f).and_then(|v| v.as_bool()).unwrap_or(false))
}

/// Parse a `user` type record from the JSONL transcript.
fn parse_user_record(record: &serde_json::Value) -> Option<TranscriptMessage> {
    let uuid = record.get("uuid")?.as_str()?.to_string();
    let timestamp = record
        .get("timestamp")
        .and_then(|t| t.as_str())
        .unwrap_or_default()
        .to_string();

    // Check for planContent (top-level field on user records)
    let plan_content = record
        .get("planContent")
        .and_then(|p| p.as_str())
        .map(|s| s.to_string());

    // Extract text from message.content
    let content = record.get("message")?.get("content")?;

    // content is either a string (direct user text) or an array
    let text = if let Some(text_str) = content.as_str() {
        text_str.to_string()
    } else if let Some(arr) = content.as_array() {
        // Filter for text blocks, skip tool_result blocks
        let texts: Vec<String> = arr
            .iter()
            .filter_map(|block| {
                let block_type = block.get("type")?.as_str()?;
                if block_type == "text" {
                    block.get("text").and_then(|t| t.as_str()).map(String::from)
                } else {
                    None // Skip tool_result and other block types
                }
            })
            .collect();

        if texts.is_empty() {
            return None; // No text content (e.g., only tool results)
        }
        texts.join("\n")
    } else {
        return None;
    };

    // Skip empty messages
    if text.trim().is_empty() && plan_content.is_none() {
        return None;
    }

    Some(TranscriptMessage {
        uuid,
        msg_type: "user".to_string(),
        timestamp,
        text,
        plan_content,
        model: None,
        has_tool_use: false,
    })
}

/// Parse an `assistant` type record from the JSONL transcript.
pub(crate) fn parse_assistant_record(record: &serde_json::Value) -> Option<TranscriptMessage> {
    let uuid = record.get("uuid")?.as_str()?.to_string();
    let timestamp = record
        .get("timestamp")
        .and_then(|t| t.as_str())
        .unwrap_or_default()
        .to_string();

    let message = record.get("message")?;
    let model = message
        .get("model")
        .and_then(|m| m.as_str())
        .map(String::from);

    let content = message.get("content")?.as_array()?;

    let mut texts = Vec::new();
    let mut has_tool_use = false;

    for block in content {
        let block_type = block
            .get("type")
            .and_then(|t| t.as_str())
            .unwrap_or_default();
        match block_type {
            "text" => {
                if let Some(text) = block.get("text").and_then(|t| t.as_str()) {
                    texts.push(text.to_string());
                }
            }
            "tool_use" => {
                has_tool_use = true;
            }
            _ => {} // Skip thinking, etc.
        }
    }

    // Only include messages that have text content
    if texts.is_empty() {
        return None;
    }

    Some(TranscriptMessage {
        uuid,
        msg_type: "assistant".to_string(),
        timestamp,
        text: texts.join("\n"),
        plan_content: None,
        model,
        has_tool_use,
    })
}

// ── Touched-File Extraction (Phase 1.5 — transcript-tail populator) ──────────
//
// These helpers walk an `{type:"assistant"}` JSONL record and emit a
// `TouchedFile` for each `Edit` / `Write` / `MultiEdit` `tool_use` block. They
// are pure (no I/O) and live next to `parse_assistant_record` because they
// share the same `serde_json::Value` walking style and timestamp field.
//
// Consumed by `terminal::transcript_watcher` to populate
// `project.session_touched_files` for PTY-launched AI tabs (the SDK
// `auto_register_file` path covers SDK chat sessions).

/// One file-edit observation extracted from a single tool-use block in a
/// transcript record. The runtime tail task converts these into
/// `pg.record_file_touched` calls.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct TouchedFile {
    /// The CLI-side session id (the JSONL file's stem). Carried through so
    /// the consumer doesn't have to thread it separately.
    pub session_id: String,
    /// Absolute file path as the tool reported it. NOT canonicalized — the
    /// downstream dirty-subset query buckets by git toplevel, which handles
    /// path-normalization there.
    pub file_path: String,
    /// Which tool produced the touch.
    pub tool: ToolKind,
    /// Wall-clock ms when the record was written, parsed from the record's
    /// top-level `timestamp` field (ISO-8601). Falls back to "now" when
    /// missing or unparseable.
    pub recorded_at_ms: u64,
}

/// Tool that wrote to a file. Match arm is intentionally explicit so adding a
/// new tool (NotebookEdit, etc.) is a deliberate extension, not a guess.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum ToolKind {
    Edit,
    Write,
    MultiEdit,
}

/// Errors from `parse_line_for_touched_files`. Malformed JSON is the only
/// case — the caller logs and continues, never panics.
#[derive(Debug, thiserror::Error)]
pub enum ParseError {
    #[error("malformed JSON: {0}")]
    MalformedJson(String),
}

/// Parse the record's top-level `timestamp` field (ISO-8601) into wall-clock
/// ms. Falls back to `SystemTime::now()` when absent or unparseable.
fn record_timestamp_ms(record: &serde_json::Value) -> u64 {
    if let Some(ts) = record.get("timestamp").and_then(|t| t.as_str()) {
        if let Ok(dt) = chrono::DateTime::parse_from_rfc3339(ts) {
            let ms = dt.timestamp_millis();
            if ms >= 0 {
                return ms as u64;
            }
        }
    }
    SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// Walk `content[]` of an `{type:"assistant"}` record and emit a TouchedFile
/// for each Edit/Write/MultiEdit `tool_use` block. Returns 0..N entries (a
/// single record can carry multiple tool_use blocks). Skips non-touching
/// blocks, unknown tools, and blocks with missing/non-string `input.file_path`
/// silently — never fails.
///
/// The input shape is identical to what `parse_assistant_record:444` already
/// consumes; reuse that mental model.
pub fn extract_touched_files_from_assistant_record(
    session_id: &str,
    record: &serde_json::Value,
) -> Vec<TouchedFile> {
    let recorded_at_ms = record_timestamp_ms(record);

    let Some(message) = record.get("message") else {
        return Vec::new();
    };
    let Some(content) = message.get("content").and_then(|c| c.as_array()) else {
        return Vec::new();
    };

    let mut out = Vec::new();
    for block in content {
        let block_type = block
            .get("type")
            .and_then(|t| t.as_str())
            .unwrap_or_default();
        if block_type != "tool_use" {
            continue;
        }
        let name = match block.get("name").and_then(|n| n.as_str()) {
            Some(n) => n,
            None => continue,
        };
        let tool = match name {
            "Edit" => ToolKind::Edit,
            "Write" => ToolKind::Write,
            "MultiEdit" => ToolKind::MultiEdit,
            // Future tools (NotebookEdit, etc.) need an explicit arm — don't
            // guess. Read/Bash/Grep/Glob/etc. fall through silently.
            _ => continue,
        };

        // All three tools key the path on `input.file_path` (string). Skip
        // blocks that are missing/non-string rather than failing; the parser
        // is intentionally tolerant of upstream shape drift.
        let Some(file_path) = block
            .get("input")
            .and_then(|i| i.get("file_path"))
            .and_then(|p| p.as_str())
        else {
            continue;
        };

        out.push(TouchedFile {
            session_id: session_id.to_string(),
            file_path: file_path.to_string(),
            tool,
            recorded_at_ms,
        });
    }
    out
}

/// Convenience wrapper: parse one JSONL line, dispatch by `type`, and return
/// touched files (empty for non-assistant records). Wraps `serde_json::from_str`
/// + `extract_touched_files_from_assistant_record`. Malformed JSON →
/// `Err(ParseError)`; the caller logs and continues — never panics.
pub fn parse_line_for_touched_files(
    session_id: &str,
    line: &str,
) -> Result<Vec<TouchedFile>, ParseError> {
    let trimmed = line.trim();
    if trimmed.is_empty() {
        return Ok(Vec::new());
    }
    let record: serde_json::Value =
        serde_json::from_str(trimmed).map_err(|e| ParseError::MalformedJson(e.to_string()))?;

    let record_type = record
        .get("type")
        .and_then(|t| t.as_str())
        .unwrap_or_default();
    if record_type != "assistant" {
        return Ok(Vec::new());
    }
    Ok(extract_touched_files_from_assistant_record(
        session_id, &record,
    ))
}

// ── Agent-log Extraction (Phase 2 — transcript → coord.agent_logs) ───────────
//
// These helpers walk an `{type:"assistant"}` JSONL record and emit the
// meaningful conversational content — assistant text + tool_use invocations —
// as `AgentLogObs` rows. The transcript watcher converts each into a
// `coord.agent_logs` entry so PTY-launched CLI Claude sessions become visible
// on the `/admin/coord/agents` dashboard (the runner-managed-session path is
// covered separately by the `AgentLogEmitter` Phase-1 milestones). Pure (no
// I/O); shares the same `serde_json::Value` walking style as
// `extract_touched_files_from_assistant_record`.

/// Cap on emitted payload text (assistant text and serialized tool input). Keeps
/// per-line coord traffic bounded for verbose assistant turns / large tool
/// inputs; the watcher streams a continuous tail, not a one-shot snapshot.
const AGENT_LOG_TEXT_CAP: usize = 8 * 1024;

/// One meaningful observation extracted from an assistant transcript record,
/// ready to become a `coord.agent_logs` entry. The watcher maps each to an
/// `AgentLogEmitter::emit(level, event, payload)` call.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AgentLogObs {
    /// An assistant text block. `event:"assistant"`, `payload:{text}`.
    Assistant { text: String },
    /// A tool invocation. `event:"tool_use"`, `payload:{tool, input?}`.
    ToolUse {
        tool: String,
        /// Compact-serialized, truncated tool input (omitted when absent).
        input: Option<String>,
    },
}

/// Truncate `s` to at most `AGENT_LOG_TEXT_CAP` bytes on a char boundary,
/// appending an ellipsis marker when it was cut. Bounds per-line volume.
#[expect(
    clippy::string_slice,
    reason = "legacy str byte slice — migrate to str::get / char_indices / str_utils::truncate_str; plan 2026-09-14-runner-str-byte-slice-class-has-no-lint-gate"
)]
fn truncate_for_log(s: &str) -> String {
    if s.len() <= AGENT_LOG_TEXT_CAP {
        return s.to_string();
    }
    let mut end = AGENT_LOG_TEXT_CAP;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}…[truncated]", &s[..end])
}

/// Walk `content[]` of an `{type:"assistant"}` record and emit an `AgentLogObs`
/// for each text block (assistant turn) and each `tool_use` block (tool
/// invocation), in document order. Skips `thinking`, `tool_result`, and other
/// noise. Non-assistant records and missing/blank text yield nothing.
pub fn extract_agent_log_obs_from_assistant_record(record: &serde_json::Value) -> Vec<AgentLogObs> {
    let Some(content) = record
        .get("message")
        .and_then(|m| m.get("content"))
        .and_then(|c| c.as_array())
    else {
        return Vec::new();
    };

    let mut out = Vec::new();
    for block in content {
        let block_type = block
            .get("type")
            .and_then(|t| t.as_str())
            .unwrap_or_default();
        match block_type {
            "text" => {
                if let Some(text) = block.get("text").and_then(|t| t.as_str()) {
                    if !text.trim().is_empty() {
                        out.push(AgentLogObs::Assistant {
                            text: truncate_for_log(text),
                        });
                    }
                }
            }
            "tool_use" => {
                let Some(tool) = block.get("name").and_then(|n| n.as_str()) else {
                    continue;
                };
                let input = block
                    .get("input")
                    .filter(|i| !i.is_null())
                    .map(|i| truncate_for_log(&serde_json::to_string(i).unwrap_or_default()));
                out.push(AgentLogObs::ToolUse {
                    tool: tool.to_string(),
                    input,
                });
            }
            _ => {} // thinking / tool_result / etc. — skip.
        }
    }
    out
}

/// Convenience wrapper: parse one JSONL line, dispatch by `type`, and return
/// agent-log observations (empty for non-assistant or malformed records — the
/// watcher tolerates noise and never fails on a single bad line).
pub fn parse_line_for_agent_log(line: &str) -> Vec<AgentLogObs> {
    let trimmed = line.trim();
    if trimmed.is_empty() {
        return Vec::new();
    }
    let Ok(record) = serde_json::from_str::<serde_json::Value>(trimmed) else {
        return Vec::new();
    };
    if record.get("type").and_then(|t| t.as_str()) != Some("assistant") {
        return Vec::new();
    }
    extract_agent_log_obs_from_assistant_record(&record)
}

/// Crate-visible re-export of `is_workflow_session`, so other modules apply
/// the same first-5-lines filter without duplicating the logic: the
/// transcript watcher's head sniff and its in-task re-check, and the session
/// transcript tailer. The function itself stays private to this module.
pub(crate) fn is_workflow_session_marker(content: &str) -> bool {
    is_workflow_session(content)
}

// ── Text Extraction ──────────────────────────────────────────────────────────

/// Format messages as readable conversation text suitable for `inline_context`.
pub fn extract_text_from_messages(messages: &[TranscriptMessage]) -> String {
    let mut parts = Vec::new();

    for msg in messages {
        let role = match msg.msg_type.as_str() {
            "user" => "User",
            "assistant" => "Assistant",
            _ => &msg.msg_type,
        };

        // Include plan content if present
        if let Some(ref plan) = msg.plan_content {
            parts.push(format!("## {} (Plan)\n\n{}", role, plan));
        }

        if !msg.text.trim().is_empty() {
            parts.push(format!("## {}\n\n{}", role, msg.text));
        }
    }

    parts.join("\n\n---\n\n")
}

/// Parse a `last_modified` string back into a `DateTime<Utc>`.
///
/// Accepts both RFC 3339 (the format produced by Claude Code's own JSONL
/// records) and the `"%Y-%m-%dT%H:%M:%SZ"` shape this module emits via
/// `chrono::DateTime::format`. Returns `None` for unparseable input — the
/// caller decides whether that is "stale" or "drop".
fn parse_session_timestamp(s: &str) -> Option<chrono::DateTime<chrono::Utc>> {
    chrono::DateTime::parse_from_rfc3339(s)
        .map(|dt| dt.with_timezone(&chrono::Utc))
        .ok()
        .or_else(|| {
            // Fallback for the "%Y-%m-%dT%H:%M:%SZ" format used in this module.
            chrono::NaiveDateTime::parse_from_str(s, "%Y-%m-%dT%H:%M:%SZ")
                .ok()
                .map(|ndt| {
                    chrono::DateTime::<chrono::Utc>::from_naive_utc_and_offset(ndt, chrono::Utc)
                })
        })
}

/// Get the most recent session ID from `.claude.json` or by file modification time.
///
/// `since` (optional) filters out sessions whose `last_modified` is at or
/// before the supplied threshold. Both branches honour the filter:
///
/// - The `.claude.json` `lastSessionId` shortcut falls through (instead of
///   early-returning) when its session's mtime is `<= since`. Records with
///   unparseable timestamps are also treated as stale so the mtime fallback
///   can still find a fresher session.
/// - The mtime-sorted fallback drops sessions whose `last_modified` is `<=
///   since` (or unparseable when `since` is `Some`).
pub fn get_latest_session_id(
    config_dir: &Path,
    project_path: &str,
    since: Option<chrono::DateTime<chrono::Utc>>,
) -> Option<TranscriptSession> {
    // Try reading .claude.json for lastSessionId
    let claude_json = PathBuf::from(project_path).join(".claude.json");
    if let Ok(content) = fs::read_to_string(&claude_json) {
        if let Ok(json) = serde_json::from_str::<HashMap<String, serde_json::Value>>(&content) {
            if let Some(session_id) = json.get("lastSessionId").and_then(|v| v.as_str()) {
                debug!("Found lastSessionId from .claude.json: {}", session_id);
                // Verify the session file exists
                let session_file = session_transcript_path(config_dir, project_path, session_id);
                if session_file.exists() {
                    let metadata = fs::metadata(&session_file).ok();
                    let last_modified = metadata
                        .as_ref()
                        .and_then(|m| m.modified().ok())
                        .map(|t| {
                            // Millisecond precision: see comment in `list_sessions`.
                            chrono::DateTime::<chrono::Utc>::from(t)
                                .format("%Y-%m-%dT%H:%M:%S%.3fZ")
                                .to_string()
                        })
                        .unwrap_or_default();

                    // Honour `since`: if the shortcut record is not strictly
                    // newer than the threshold (or its timestamp is
                    // unparseable), fall through to the mtime fallback so
                    // it can find a fresher session. Treating unparseable
                    // timestamps as "stale enough to fall through" is safer
                    // than binding the wrong session.
                    let shortcut_is_stale = match since {
                        Some(threshold) => match parse_session_timestamp(&last_modified) {
                            Some(parsed) => parsed <= threshold,
                            None => true,
                        },
                        None => false,
                    };

                    if !shortcut_is_stale {
                        let content = fs::read_to_string(&session_file).unwrap_or_default();
                        let message_count = content
                            .lines()
                            .filter(|l| {
                                l.contains("\"type\":\"user\"")
                                    || l.contains("\"type\": \"user\"")
                                    || l.contains("\"type\":\"assistant\"")
                                    || l.contains("\"type\": \"assistant\"")
                            })
                            .count();
                        let has_plans = content.contains("\"planContent\"");
                        let first_message_preview = extract_first_user_preview(&content);
                        let started_at = extract_first_timestamp(&content);
                        let display_name =
                            generate_display_name(&first_message_preview, &last_modified);
                        let resume_name = extract_resume_name_from_path(&session_file);

                        return Some(TranscriptSession {
                            session_id: session_id.to_string(),
                            project_path: project_path.to_string(),
                            config_dir: config_dir.to_string_lossy().to_string(),
                            message_count,
                            last_modified,
                            started_at,
                            first_message_preview,
                            has_plans,
                            display_name,
                            // Real on-disk session — no override.
                            injected_location: None,
                            injected_activity: None,
                            injected_tab: None,
                            resume_name,
                        });
                    }
                }
            }
        }
    }

    // Fallback: return the most recently modified session that satisfies
    // the `since` filter. `list_sessions` already sorts newest-first, so
    // the first surviving entry is the freshest post-`since` session.
    match list_sessions(config_dir, project_path) {
        Ok(sessions) => {
            for session in sessions {
                if let Some(threshold) = since {
                    match parse_session_timestamp(&session.last_modified) {
                        Some(parsed) if parsed > threshold => return Some(session),
                        // Drop entries that don't parse — better to miss
                        // than to bind the wrong session.
                        _ => continue,
                    }
                } else {
                    return Some(session);
                }
            }
            None
        }
        _ => None,
    }
}

/// Check if a JSONL transcript belongs to a workflow-spawned session.
///
/// Runner-spawned sessions (workflow generation, summarization, auto-debug) are
/// identified by one marker: a `queue-operation` record within the first five
/// lines (all runner one-shot sessions).
///
/// Interactive sessions never have it in their first five records. They do
/// write it later: an interactive transcript appends `queue-operation` records
/// mid-file (an `enqueue`, later a `remove` or `dequeue`) for queued prompts
/// and task notifications, so only the first five lines are evidence.
///
/// `permissionMode: "bypassPermissions"` is NOT a marker, though supervisor
/// sessions carry it: an interactive session run with
/// `--dangerously-skip-permissions` carries it too (see the body).
fn is_workflow_session(content: &str) -> bool {
    for line in content.lines().take(5) {
        // queue-operation is the only reliable signal — runner-spawned one-shot
        // sessions always start with this record; interactive sessions never
        // have it in their first five records (they append `queue-operation`
        // records mid-file for queued prompts and task notifications).
        // Do NOT filter on bypassPermissions: users running Claude with
        // --dangerously-skip-permissions also have that in their permission-mode
        // record, and excluding them hides every interactive session.
        if line.contains("\"queue-operation\"") {
            return true;
        }
    }
    false
}

/// Strip XML/HTML tags from text (simple regex-free approach).
fn strip_xml_tags(text: &str) -> String {
    let mut result = String::with_capacity(text.len());
    let mut in_tag = false;
    for ch in text.chars() {
        if ch == '<' {
            in_tag = true;
        } else if ch == '>' {
            in_tag = false;
        } else if !in_tag {
            result.push(ch);
        }
    }
    result
}

/// What one raw transcript line says about the session's FIRST slash command
/// (run ledger, plan
/// `2026-10-23-session-duration-by-work-type-and-per-device-session-load` D3).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum FirstCommandObservation {
    /// Not the session's first operator prompt — a non-`user` record, a
    /// machine-authored one, a `tool_result`, or harness noise (a caveat, a
    /// system reminder). Keep looking.
    NotAPrompt,
    /// The first operator prompt is a `<command-name>/x</command-name>` block
    /// naming `x`. The RAW name (leading `/` kept) — the caller validates it
    /// (`run_record_emitter::valid_first_command`) and drops anything else.
    Command(String),
    /// The first operator prompt is not a slash command (or carries no
    /// readable name). Decided: the session has no first command.
    NotACommand,
}

/// Classify one raw transcript line for [`FirstCommandObservation`]. Reads only
/// the `<command-name>` tag — never `<command-args>` or prompt text, which
/// never leave this function.
pub(crate) fn first_command_of_line(line: &str) -> FirstCommandObservation {
    let line = line.trim();
    if line.is_empty() || !line.contains("\"user\"") {
        return FirstCommandObservation::NotAPrompt;
    }
    let Ok(record) = serde_json::from_str::<serde_json::Value>(line) else {
        return FirstCommandObservation::NotAPrompt;
    };
    if record.get("type").and_then(|t| t.as_str()) != Some("user")
        || is_machine_authored_user_record(&record)
    {
        return FirstCommandObservation::NotAPrompt;
    }
    let Some(content) = record.get("message").and_then(|m| m.get("content")) else {
        return FirstCommandObservation::NotAPrompt;
    };
    let text = if let Some(s) = content.as_str() {
        s.to_string()
    } else if let Some(arr) = content.as_array() {
        match arr
            .iter()
            .find(|b| b.get("type").and_then(|t| t.as_str()) == Some("text"))
            .and_then(|b| b.get("text"))
            .and_then(|t| t.as_str())
        {
            Some(t) => t.to_string(),
            // Only tool_result blocks — a tool round-trip, not a prompt.
            None => return FirstCommandObservation::NotAPrompt,
        }
    } else {
        return FirstCommandObservation::NotAPrompt;
    };
    let t = text.trim();
    if t.starts_with("<command-name>") || t.starts_with("<command-message>") {
        const OPEN: &str = "<command-name>";
        const CLOSE: &str = "</command-name>";
        let name = t
            .find(OPEN)
            .map(|i| i + OPEN.len())
            .and_then(|start| {
                let rest = t.get(start..)?;
                rest.find(CLOSE).and_then(|end| rest.get(..end))
            })
            .map(|n| n.trim().to_string());
        return match name {
            Some(n) if !n.is_empty() => FirstCommandObservation::Command(n),
            _ => FirstCommandObservation::NotACommand,
        };
    }
    if is_system_or_noise(t) {
        return FirstCommandObservation::NotAPrompt;
    }
    FirstCommandObservation::NotACommand
}

/// Check if a user message is system-generated or uninformative.
fn is_system_or_noise(text: &str) -> bool {
    let t = text.trim();
    t.is_empty()
        || t.starts_with("<local-command-caveat>")
        || t.starts_with("<command-name>")
        || t.starts_with("<command-message>")
        || t.starts_with("<command-args>")
        || t.starts_with("[Request interrupted")
        || t.starts_with("<system-reminder>")
        || t.starts_with("<available-deferred-tools>")
        || t.starts_with("<task-notification>")
}

/// Common generic prefixes that should be stripped to reveal the actual content.
const GENERIC_PREFIXES: &[&str] = &[
    "Implement the following plan:",
    "Implement this plan:",
    "Please implement the following:",
    "Please implement:",
    "Execute the following plan:",
    "Here is my plan:",
];

/// Generate a human-readable display name from the session's first user message.
///
/// Strips XML/HTML tags, markdown heading markers, and generic prefixes, then
/// truncates to ~50 chars at a word boundary. Falls back to a date-based name
/// for short or uninformative messages (slash commands, "continue", etc.).
#[expect(
    clippy::string_slice,
    reason = "legacy str byte slice — migrate to str::get / char_indices / str_utils::truncate_str; plan 2026-09-14-runner-str-byte-slice-class-has-no-lint-gate"
)]
fn generate_display_name(first_preview: &Option<String>, last_modified: &str) -> String {
    if let Some(preview) = first_preview {
        // Strip ANSI FIRST: an escape run left in place survives `strip_xml_tags`
        // and the 50-char truncation below, which can even cut a CSI sequence in
        // half. See `sanitize_title`.
        let preview = crate::terminal::strip_ansi(preview);
        // Strip XML tags and clean up
        let stripped = strip_xml_tags(&preview);
        let trimmed = stripped.trim();

        // Skip short/uninformative messages
        if trimmed.len() >= 8 && !trimmed.starts_with('/') {
            // Strip generic prefixes
            let after_prefix = strip_generic_prefix(trimmed);

            // Strip markdown heading markers and find first meaningful line
            let first_line = after_prefix
                .lines()
                .map(|l| l.trim().trim_start_matches('#').trim())
                .find(|l| l.len() >= 5)
                .unwrap_or(after_prefix);

            // Strip "..." suffix from the preview if present
            let clean = first_line.trim_end_matches("...");
            if clean.len() <= 50 {
                return first_line.to_string();
            }
            // Find a word boundary near 50 chars
            let truncated = truncate_str(&clean, 50);
            if let Some(last_space) = truncated.rfind(' ') {
                if last_space > 20 {
                    return format!("{}...", &clean[..last_space]);
                }
            }
            // No good word boundary — truncate at char boundary
            let mut end = 50.min(clean.len());
            while end > 0 && !clean.is_char_boundary(end) {
                end -= 1;
            }
            return format!("{}...", &clean[..end]);
        }
    }

    // Fallback: date-based name. Accepts both the legacy second-precision
    // and the current millisecond-precision (`%.3f`) formats — see the
    // formatter comment in `list_sessions`.
    if !last_modified.is_empty() {
        let iso = last_modified.trim_end_matches('Z');
        let parsed = chrono::NaiveDateTime::parse_from_str(iso, "%Y-%m-%dT%H:%M:%S%.3f")
            .or_else(|_| chrono::NaiveDateTime::parse_from_str(iso, "%Y-%m-%dT%H:%M:%S"));
        if let Ok(dt) = parsed {
            return format!("Session {}", dt.format("%b %-d, %H:%M"));
        }
    }

    "Untitled session".to_string()
}

/// Strip known generic prefixes to get to the actual meaningful content.
#[expect(
    clippy::string_slice,
    reason = "legacy str byte slice — migrate to str::get / char_indices / str_utils::truncate_str; plan 2026-09-14-runner-str-byte-slice-class-has-no-lint-gate"
)]
fn strip_generic_prefix(text: &str) -> &str {
    let lower = text.to_lowercase();
    for prefix in GENERIC_PREFIXES {
        if lower.starts_with(&prefix.to_lowercase()) {
            return text[prefix.len()..].trim();
        }
    }
    text
}

/// Extract the timestamp from the first record in a JSONL transcript.
fn extract_first_timestamp(content: &str) -> Option<String> {
    for line in content.lines().take(10) {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        if let Ok(record) = serde_json::from_str::<serde_json::Value>(line) {
            if let Some(ts) = record.get("timestamp").and_then(|t| t.as_str()) {
                if !ts.is_empty() {
                    return Some(ts.to_string());
                }
            }
        }
    }
    None
}

/// Extract a preview from the first meaningful user message in a JSONL transcript.
///
/// Scans user records, skipping system-generated content (caveats, command
/// markup, interruption notices) to find the actual user prompt. Returns
/// up to ~80 characters of the first meaningful message.
#[expect(
    clippy::string_slice,
    reason = "legacy str byte slice — migrate to str::get / char_indices / str_utils::truncate_str; plan 2026-09-14-runner-str-byte-slice-class-has-no-lint-gate"
)]
fn extract_first_user_preview(content: &str) -> Option<String> {
    // Scan up to 50 lines to find a meaningful user message (system caveats
    // and command records can consume the first 5-10 lines).
    for line in content.lines().take(50) {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        // Quick check before parsing JSON
        if !line.contains("\"type\":\"user\"") && !line.contains("\"type\": \"user\"") {
            continue;
        }
        if let Ok(record) = serde_json::from_str::<serde_json::Value>(line) {
            if record.get("type").and_then(|t| t.as_str()) == Some("user") {
                if let Some(content_val) = record.get("message").and_then(|m| m.get("content")) {
                    let text = if let Some(s) = content_val.as_str() {
                        s.to_string()
                    } else if let Some(arr) = content_val.as_array() {
                        arr.iter()
                            .filter_map(|block| {
                                if block.get("type").and_then(|t| t.as_str()) == Some("text") {
                                    block.get("text").and_then(|t| t.as_str()).map(String::from)
                                } else {
                                    None
                                }
                            })
                            .next()
                            .unwrap_or_default()
                    } else {
                        continue;
                    };

                    // Skip system-generated and noise messages
                    if is_system_or_noise(&text) {
                        continue;
                    }

                    // Strip XML tags that might be in the message
                    let cleaned = strip_xml_tags(&text);
                    let trimmed = cleaned.trim();
                    if trimmed.is_empty() {
                        continue;
                    }

                    let preview = if trimmed.len() > 80 {
                        let mut end = 80;
                        while end > 0 && !trimmed.is_char_boundary(end) {
                            end -= 1;
                        }
                        format!("{}...", &trimmed[..end])
                    } else {
                        trimmed.to_string()
                    };
                    return Some(preview);
                }
            }
        }
    }
    None
}

// ── Session Digests (for frozen detection) ───────────────────────────────────

/// Read the tail of a JSONL session file to produce a lightweight digest.
///
/// Reads the last ~4KB of the file ([`read_tail_lossy`]) to extract the last
/// user and assistant messages without parsing the entire transcript.
#[expect(
    clippy::string_slice,
    reason = "legacy str byte slice — migrate to str::get / char_indices / str_utils::truncate_str; plan 2026-09-14-runner-str-byte-slice-class-has-no-lint-gate"
)]
pub fn session_digest(
    config_dir: &Path,
    project_path: &str,
    session_id: &str,
    first_preview: &Option<String>,
) -> Result<SessionDigest, String> {
    let file_path = session_transcript_in(config_dir, project_path, session_id);

    if !file_path.exists() {
        return Err(format!("Session file not found: {:?}", file_path));
    }

    // Read last ~4KB for efficiency (enough for 2-3 messages), through the one
    // bounded tail reader: lossy, and the partial first line of a mid-file
    // window dropped.
    let content = read_tail_lossy(&file_path, 4096)
        .ok_or_else(|| format!("Failed to read the tail of {:?}", file_path))?;

    let last_modified = fs::metadata(&file_path)
        .ok()
        .and_then(|m| m.modified().ok())
        .map(|t| {
            // Millisecond precision: see comment in `list_sessions`.
            chrono::DateTime::<chrono::Utc>::from(t)
                .format("%Y-%m-%dT%H:%M:%S%.3fZ")
                .to_string()
        })
        .unwrap_or_default();

    // Parse lines from the tail to find the last user and assistant messages
    let mut last_msg_type = String::new();
    let mut last_msg_timestamp = String::new();
    let mut last_msg_preview = String::new();
    let mut last_assistant_had_tool_use = false;
    let mut last_assistant_preview = String::new();

    for line in content.lines() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }

        let record: serde_json::Value = match serde_json::from_str(line) {
            Ok(v) => v,
            Err(_) => continue,
        };

        let record_type = record
            .get("type")
            .and_then(|t| t.as_str())
            .unwrap_or_default();

        match record_type {
            "user" => {
                if let Some(msg) = parse_user_record(&record) {
                    if !is_system_or_noise(&msg.text) {
                        last_msg_type = "user".to_string();
                        last_msg_timestamp = msg.timestamp.clone();
                        let preview_text = if msg.text.len() > 200 {
                            let mut end = 200;
                            while end > 0 && !msg.text.is_char_boundary(end) {
                                end -= 1;
                            }
                            format!("{}...", &msg.text[..end])
                        } else {
                            msg.text.clone()
                        };
                        last_msg_preview = preview_text;
                    }
                }
            }
            "assistant" => {
                if let Some(msg) = parse_assistant_record(&record) {
                    last_msg_type = "assistant".to_string();
                    last_msg_timestamp = msg.timestamp.clone();
                    last_assistant_had_tool_use = msg.has_tool_use;
                    let preview_text = if msg.text.len() > 200 {
                        let mut end = 200;
                        while end > 0 && !msg.text.is_char_boundary(end) {
                            end -= 1;
                        }
                        format!("{}...", &msg.text[..end])
                    } else {
                        msg.text.clone()
                    };
                    last_msg_preview = preview_text.clone();
                    last_assistant_preview = preview_text;
                }
            }
            _ => {}
        }
    }

    // Frozen heuristic:
    // 1. Last modified within 4 hours but at least 5 minutes ago (too recent = likely still active)
    // 2. Last message is assistant with tool_use (mid-task) OR last message is user (no response)
    let likely_frozen = {
        let age_secs = fs::metadata(&file_path)
            .and_then(|m| m.modified())
            .ok()
            .and_then(|modified| {
                std::time::SystemTime::now()
                    .duration_since(modified)
                    .ok()
                    .map(|d| d.as_secs())
            })
            .unwrap_or(u64::MAX);

        let is_in_frozen_window = (5 * 60..4 * 3600).contains(&age_secs);

        is_in_frozen_window
            && ((last_msg_type == "assistant" && last_assistant_had_tool_use)
                || last_msg_type == "user")
    };

    // Build work summary hint
    let task_part = first_preview.as_deref().unwrap_or("Unknown task");
    let last_part = if last_assistant_preview.is_empty() {
        "No assistant output".to_string()
    } else {
        let truncated = if last_assistant_preview.len() > 100 {
            let mut end = 100;
            while end > 0 && !last_assistant_preview.is_char_boundary(end) {
                end -= 1;
            }
            format!("{}...", &last_assistant_preview[..end])
        } else {
            last_assistant_preview.clone()
        };
        truncated
    };
    let work_summary_hint = format!("Task: {} — Last: {}", task_part, last_part);

    Ok(SessionDigest {
        session_id: session_id.to_string(),
        config_dir: config_dir.to_string_lossy().to_string(),
        project_path: project_path.to_string(),
        last_message_type: last_msg_type,
        last_message_timestamp: if last_msg_timestamp.is_empty() {
            last_modified
        } else {
            last_msg_timestamp
        },
        last_message_preview: last_msg_preview,
        last_assistant_had_tool_use,
        likely_frozen,
        work_summary_hint,
    })
}

/// Compute digests for a batch of sessions.
pub fn session_digests_batch(sessions: &[TranscriptSession]) -> Vec<SessionDigest> {
    sessions
        .iter()
        .filter_map(|s| {
            session_digest(
                Path::new(&s.config_dir),
                &s.project_path,
                &s.session_id,
                &s.first_message_preview,
            )
            .ok()
        })
        .collect()
}

// ── External Claude Process Detection ────────────────────────────────────────

/// A Claude Code process running outside this Runner instance.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ExternalClaudeProcess {
    pub pid: u32,
    pub working_directory: Option<String>,
}

/// Whether `text` mentions any program a CLI profile claims
/// ([`qontinui_runner_lib::cli_profile::all_programs`]) — the substring test the
/// external-process scan uses on a `node` command line, where the CLI shows up
/// as its script path rather than as the process image.
fn mentions_ai_cli_program(text: &str) -> bool {
    qontinui_runner_lib::cli_profile::all_programs().any(|program| text.contains(program))
}

/// Try to extract a project working directory from an AI-CLI command line.
/// Looks for common patterns in the command line arguments.
fn extract_workdir_from_cmdline(cmdline: &str) -> Option<String> {
    // Look for --project or -p flag
    for (i, part) in cmdline.split_whitespace().enumerate() {
        if part == "--project" || part == "-p" {
            return cmdline.split_whitespace().nth(i + 1).map(|s| s.to_string());
        }
    }
    // Look for a path-like argument that's not a flag, the node binary, or
    // the AI CLI's own script path.
    for part in cmdline.split_whitespace().rev() {
        if !part.starts_with('-')
            && !part.contains("node")
            && !mentions_ai_cli_program(part)
            && (part.contains('/') || part.contains('\\'))
            && !part.contains("node_modules")
        {
            return Some(part.to_string());
        }
    }
    None
}

/// Budget for the external-process enumeration.
///
/// Sized against the observed TAIL, not the median. This is the same
/// `Get-CimInstance Win32_Process` call that wedged the runner from
/// `process_tree::snapshot_process_table`, and this repo's own CLAUDE.md
/// records `:9876/health` on this machine class sampling between 296ms and
/// **10120ms** — so the previous 8s budget sat INSIDE the realistic tail and
/// would have killed healthy enumerations on a loaded box, turning a slow
/// answer into a degraded one. 30s is ~3x the observed tail while still
/// guaranteeing the thread comes back.
const EXTERNAL_PROCESS_SCAN_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);

/// Outcome of one external-process enumeration.
///
/// A tri-state because the two-state version could not tell "there are no
/// external Claude processes" from "the enumeration never answered". The
/// caller rendered the second as the first: `success: true`, `"Found 0
/// external Claude processes"`, an empty list — indistinguishable from a
/// genuine empty result, on the one screen an operator uses to decide whether
/// a stray session is still running.
#[derive(Debug, Clone)]
pub enum ExternalClaudeScan {
    /// The enumeration ran to completion; the list is authoritative (it may
    /// legitimately be empty).
    Complete(Vec<ExternalClaudeProcess>),
    /// The enumeration was killed at its budget, could not be spawned, or
    /// exited non-zero. **Nothing is known** about external processes.
    Degraded { reason: String },
}

/// Enumerate external Claude processes, keeping "could not tell" distinct
/// from "none found".
///
/// Reads the runner's shared in-process process table
/// ([`crate::process_capture::process_table::node_claude_processes`]) — no
/// child process. The PowerShell/WMI (Windows) or `ps aux` (Unix)
/// enumeration in [`scan_external_claude_processes_via_probe`] runs only when
/// that read fails, and only while the provider's fallback circuit is closed.
pub fn scan_external_claude_processes(exclude_pids: &[u32]) -> ExternalClaudeScan {
    use crate::process_capture::process_table::{self, FallbackRun};

    let why = match process_table::node_claude_processes() {
        Ok(found) => {
            return ExternalClaudeScan::Complete(
                found
                    .into_iter()
                    .filter(|(pid, _)| !exclude_pids.contains(pid))
                    .map(|(pid, cmdline)| ExternalClaudeProcess {
                        pid,
                        working_directory: extract_workdir_from_cmdline(&cmdline),
                    })
                    .collect(),
            )
        }
        Err(why) => why,
    };
    match process_table::run_fallback_blocking(
        "external claude scan",
        || scan_external_claude_processes_via_probe(exclude_pids),
        |scan| matches!(scan, ExternalClaudeScan::Complete(_)),
    ) {
        FallbackRun::Ran(scan) => scan,
        FallbackRun::Skipped {
            reopens: Some(until),
        } => ExternalClaudeScan::Degraded {
            reason: format!(
                "the in-process read failed ({why}) and the enumeration fallback is skipped \
                 after a failed attempt, until {until}"
            ),
        },
        FallbackRun::Skipped { reopens: None } => ExternalClaudeScan::Degraded {
            reason: format!(
                "the in-process read failed ({why}) and the enumeration fallback was not run: \
                 another fallback attempt is in flight"
            ),
        },
    }
}

/// The external-process enumeration by subprocess — the fallback for
/// [`scan_external_claude_processes`].
fn scan_external_claude_processes_via_probe(exclude_pids: &[u32]) -> ExternalClaudeScan {
    let exclude_set: std::collections::HashSet<u32> = exclude_pids.iter().copied().collect();
    let mut results = Vec::new();

    #[cfg(target_os = "windows")]
    {
        // Use PowerShell to get Claude Code processes with their PIDs and command lines
        // Note: Win32_Process doesn't expose CWD directly, so we extract the
        // CLAUDE_CONFIG_DIR or project path from the command line as a proxy.
        // Bounded: this is the SAME `Get-CimInstance Win32_Process` call that
        // wedged the runner from `process_tree::snapshot_process_table` — a
        // degraded WMI provider hangs it exactly as reliably here, and the
        // frontend can re-invoke this Tauri command at will.
        // The `-match` alternation names every profile's program; each is
        // regex-escaped for PowerShell and single-quote-safe (no profile
        // program contains a quote, and `'` is doubled regardless).
        let programs = qontinui_runner_lib::cli_profile::all_programs()
            .map(|p| regex::escape(p).replace('\'', "''"))
            .collect::<Vec<_>>()
            .join("|");
        let query = format!(
            r#"Get-CimInstance Win32_Process | Where-Object {{ $_.Name -eq 'node.exe' -and $_.CommandLine -match '(?:{programs})' }} | Select-Object ProcessId, CommandLine | ForEach-Object {{ "$($_.ProcessId)|$($_.CommandLine)" }}"#
        );
        let mut cmd = crate::process_helpers::no_window("powershell");
        cmd.args(["-NoProfile", "-Command", query.as_str()]);
        let output = crate::process_helpers::run_probe(
            cmd,
            EXTERNAL_PROCESS_SCAN_TIMEOUT,
            "transcript: WMI claude-process enumeration",
        );

        let raw = match output {
            crate::process_helpers::ProbeOutcome::Captured(raw) => raw,
            crate::process_helpers::ProbeOutcome::Degraded(reason) => {
                return ExternalClaudeScan::Degraded {
                    reason: format!("Get-CimInstance Win32_Process degraded: {reason:?}"),
                }
            }
        };
        {
            let stdout = String::from_utf8_lossy(&raw);
            for line in stdout.lines() {
                let parts: Vec<&str> = line.splitn(2, '|').collect();
                if let Some(pid_str) = parts.first() {
                    if let Ok(pid) = pid_str.trim().parse::<u32>() {
                        if !exclude_set.contains(&pid) {
                            // Try to extract a meaningful working directory from the command line
                            let cmdline = parts.get(1).map(|s| s.trim()).unwrap_or("");
                            let working_dir = extract_workdir_from_cmdline(cmdline);
                            results.push(ExternalClaudeProcess {
                                pid,
                                working_directory: working_dir,
                            });
                        }
                    }
                }
            }
        }
    }

    #[cfg(not(target_os = "windows"))]
    {
        // On Unix, use ps + grep
        let mut cmd = crate::process_helpers::no_window("ps");
        cmd.args(["aux"]);
        let output = crate::process_helpers::run_probe(
            cmd,
            EXTERNAL_PROCESS_SCAN_TIMEOUT,
            "transcript: ps aux",
        );

        let raw = match output {
            crate::process_helpers::ProbeOutcome::Captured(raw) => raw,
            crate::process_helpers::ProbeOutcome::Degraded(reason) => {
                return ExternalClaudeScan::Degraded {
                    reason: format!("ps aux degraded: {reason:?}"),
                }
            }
        };
        {
            let stdout = String::from_utf8_lossy(&raw);
            for line in stdout.lines() {
                if mentions_ai_cli_program(line) && line.contains("node") {
                    let fields: Vec<&str> = line.split_whitespace().collect();
                    if let Some(pid_str) = fields.get(1) {
                        if let Ok(pid) = pid_str.parse::<u32>() {
                            if !exclude_set.contains(&pid) {
                                results.push(ExternalClaudeProcess {
                                    pid,
                                    working_directory: None,
                                });
                            }
                        }
                    }
                }
            }
        }
    }

    ExternalClaudeScan::Complete(results)
}

#[cfg(test)]
mod tests {
    // ── First slash command (run ledger, plan 2026-10-23 D3) ───────────────

    fn user_line(content: serde_json::Value) -> String {
        serde_json::json!({"type": "user", "uuid": "u1", "message": {"role": "user", "content": content}})
            .to_string()
    }

    #[test]
    fn first_command_reads_the_command_name_and_never_the_args() {
        let line = user_line(serde_json::json!(
            "<command-message>vet-imp is running…</command-message>\n<command-name>/vet-imp</command-name>\n<command-args>plans/secret-plan.md --token abc</command-args>"
        ));
        let obs = first_command_of_line(&line);
        assert_eq!(
            obs,
            FirstCommandObservation::Command("/vet-imp".to_string())
        );
        // Validated by the run ledger: the leading slash is stripped, the args
        // are never part of what was extracted.
        let FirstCommandObservation::Command(raw) = obs else {
            unreachable!()
        };
        assert_eq!(
            crate::session::run_record_emitter::valid_first_command(&raw).as_deref(),
            Some("vet-imp")
        );
        assert!(!raw.contains("secret") && !raw.contains("token"));
    }

    #[test]
    fn first_command_array_content_and_name_first_layout() {
        let line = user_line(serde_json::json!([
            {"type": "text", "text": "<command-name>/implement-phase</command-name>\n<command-args>x</command-args>"}
        ]));
        assert_eq!(
            first_command_of_line(&line),
            FirstCommandObservation::Command("/implement-phase".to_string())
        );
    }

    #[test]
    fn first_command_plain_prompt_is_decided_not_a_command() {
        let line = user_line(serde_json::json!("please fix the failing test"));
        assert_eq!(
            first_command_of_line(&line),
            FirstCommandObservation::NotACommand
        );
        // An unreadable name is decided too — never guessed.
        let broken = user_line(serde_json::json!("<command-name>/vet-imp"));
        assert_eq!(
            first_command_of_line(&broken),
            FirstCommandObservation::NotACommand
        );
    }

    #[test]
    fn first_command_skips_noise_meta_and_non_user_records() {
        let caveat = user_line(serde_json::json!(
            "<local-command-caveat>Caveat…</local-command-caveat>"
        ));
        assert_eq!(
            first_command_of_line(&caveat),
            FirstCommandObservation::NotAPrompt
        );
        let meta = serde_json::json!({"type": "user", "isMeta": true, "uuid": "u",
            "message": {"content": "<command-name>/x</command-name>"}})
        .to_string();
        assert_eq!(
            first_command_of_line(&meta),
            FirstCommandObservation::NotAPrompt
        );
        let tool_result = user_line(serde_json::json!([{"type": "tool_result", "content": "ok"}]));
        assert_eq!(
            first_command_of_line(&tool_result),
            FirstCommandObservation::NotAPrompt
        );
        let assistant =
            serde_json::json!({"type": "assistant", "message": {"content": "user"}}).to_string();
        assert_eq!(
            first_command_of_line(&assistant),
            FirstCommandObservation::NotAPrompt
        );
        assert_eq!(
            first_command_of_line("not json \"user\""),
            FirstCommandObservation::NotAPrompt
        );
    }

    #[test]
    fn first_command_invalid_names_are_dropped_by_validation() {
        for raw in ["/Vet-Imp", "/vet imp", "/../../etc", "/a;rm -rf"] {
            let line = user_line(serde_json::json!(format!(
                "<command-name>{raw}</command-name>"
            )));
            let FirstCommandObservation::Command(n) = first_command_of_line(&line) else {
                panic!("{raw}: expected a raw command");
            };
            assert_eq!(
                crate::session::run_record_emitter::valid_first_command(&n),
                None,
                "{raw} must be dropped, not truncated"
            );
        }
    }

    use super::*;

    /// The external-claude scan is answered by the shared in-process process
    /// table (plan 2026-10-28-…-continuation-cap, Phase 5) — the read the
    /// scan uses succeeds here, so the subprocess enumeration is not needed —
    /// and its answer is authoritative (`Complete`), never `Degraded`.
    #[test]
    fn transcript_external_claude_scan_is_answered_in_process() {
        let read = crate::process_capture::process_table::node_claude_processes();
        assert!(read.is_ok(), "the in-process read failed: {read:?}");
        let excluded: Vec<u32> = read.unwrap().into_iter().map(|(pid, _)| pid).collect();
        match scan_external_claude_processes(&excluded) {
            ExternalClaudeScan::Complete(found) => assert!(
                found.iter().all(|p| !excluded.contains(&p.pid)),
                "excluded pids must not be reported: {found:?}"
            ),
            ExternalClaudeScan::Degraded { reason } => panic!("degraded: {reason}"),
        }
    }

    /// Write an (empty) transcript for `(cwd, session_id)` under `config_dir`.
    fn write_transcript(config_dir: &Path, cwd: &str, session_id: &str) {
        let path = session_transcript_path(config_dir, cwd, session_id);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, "{}\n").unwrap();
    }

    /// The dir returned is the one holding THIS session's transcript for THIS
    /// cwd: the first such dir in search order, and `None` when none holds it
    /// (another session's or another cwd's transcript does not count).
    #[test]
    fn config_dir_holding_transcript_returns_the_dir_that_holds_it() {
        let a = tempfile::tempdir().unwrap();
        let b = tempfile::tempdir().unwrap();
        let c = tempfile::tempdir().unwrap();
        let cwd = "/work/proj";
        let id = "11111111-2222-3333-4444-555555555555";
        write_transcript(a.path(), cwd, "99999999-2222-3333-4444-555555555555");
        write_transcript(a.path(), "/work/other", id);
        write_transcript(b.path(), cwd, id);
        write_transcript(c.path(), cwd, id);
        let dirs = vec![
            a.path().to_path_buf(),
            b.path().to_path_buf(),
            c.path().to_path_buf(),
        ];
        assert_eq!(
            config_dir_holding_transcript(&dirs, cwd, id),
            Some(b.path().to_path_buf())
        );
        assert_eq!(config_dir_holding_transcript(&dirs[..1], cwd, id), None);
    }

    /// The `--resume` search covers the sweep plus the caller's dir, appended
    /// once: absent from the sweep it is added last, already in it the list is
    /// the sweep unchanged, and with no dir it is the sweep.
    #[test]
    fn transcript_search_dirs_appends_the_extra_dir_only_when_the_sweep_lacks_it() {
        let swept = vec![PathBuf::from("/acct/a"), PathBuf::from("/acct/b")];
        assert_eq!(
            search_dirs_with(swept.clone(), Some("/acct/extra")),
            vec![
                PathBuf::from("/acct/a"),
                PathBuf::from("/acct/b"),
                PathBuf::from("/acct/extra"),
            ]
        );
        assert_eq!(search_dirs_with(swept.clone(), Some("/acct/b")), swept);
        assert_eq!(search_dirs_with(swept.clone(), None), swept);
    }

    const RESUME_CWD: &str = "/work/proj";
    const RESUME_ID: &str = "0a1b2c3d-1111-2222-3333-444455556666";

    fn dir_string(dir: &tempfile::TempDir) -> String {
        dir.path().to_string_lossy().to_string()
    }

    fn decide(
        search_dirs: &[PathBuf],
        ambient_dir: Option<&Path>,
        no_choice_dir: Option<&str>,
        live: &[&str],
        ambient_live: bool,
    ) -> ResumeAccount {
        decide_resume_account(
            &ResumeAccountProbe {
                search_dirs,
                project_path: RESUME_CWD,
                session_id: RESUME_ID,
                ambient_dir,
                no_choice_dir,
            },
            |dir| live.contains(&dir),
            || ambient_live,
        )
    }

    /// The resume runs under the account whose dir holds the transcript, even
    /// when a different live account (the caller's own pick) is searched first.
    #[test]
    fn resume_is_pinned_to_the_transcripts_account_not_the_callers_pick() {
        let pick = tempfile::tempdir().unwrap();
        let owner = tempfile::tempdir().unwrap();
        write_transcript(owner.path(), RESUME_CWD, RESUME_ID);
        let (pick_s, owner_s) = (dir_string(&pick), dir_string(&owner));
        let dirs = vec![pick.path().to_path_buf(), owner.path().to_path_buf()];
        assert_eq!(
            decide(&dirs, None, None, &[&pick_s, &owner_s], false),
            ResumeAccount::Pinned(owner_s)
        );
    }

    /// No dir holds the transcript → not resumable.
    #[test]
    fn no_transcript_anywhere_is_not_resumable() {
        let a = tempfile::tempdir().unwrap();
        let a_s = dir_string(&a);
        let dirs = vec![a.path().to_path_buf()];
        assert!(matches!(
            decide(&dirs, Some(a.path()), None, &[&a_s], true),
            ResumeAccount::NotResumable { .. }
        ));
    }

    /// The transcript's roster account fails the credential check → not
    /// resumable; the resume is not attempted under a dead account.
    #[test]
    fn a_transcript_account_without_credentials_is_not_resumable() {
        let owner = tempfile::tempdir().unwrap();
        write_transcript(owner.path(), RESUME_CWD, RESUME_ID);
        let dirs = vec![owner.path().to_path_buf()];
        match decide(&dirs, None, None, &[], true) {
            ResumeAccount::NotResumable { reason } => assert!(
                reason.contains("no valid credentials"),
                "reason names the credential failure: {reason}"
            ),
            other => panic!("expected not resumable, got {other:?}"),
        }
    }

    /// **The ambient default resumes unpinned only on the Keychain-style
    /// check.** A transcript under the default location whose dir holds no
    /// live `.credentials.json` resumes with no account set when the ambient
    /// check passes (the macOS Keychain case), and is not resumable when it
    /// fails, or when a spawn with no account would resolve to a different dir.
    #[test]
    fn a_transcript_under_the_ambient_default_resumes_unpinned_on_the_ambient_check() {
        let ambient = tempfile::tempdir().unwrap();
        let other = tempfile::tempdir().unwrap();
        write_transcript(ambient.path(), RESUME_CWD, RESUME_ID);
        let (ambient_s, other_s) = (dir_string(&ambient), dir_string(&other));
        let dirs = vec![ambient.path().to_path_buf()];

        assert_eq!(
            decide(&dirs, Some(ambient.path()), None, &[], true),
            ResumeAccount::Ambient
        );
        assert_eq!(
            decide(&dirs, Some(ambient.path()), Some(&ambient_s), &[], true),
            ResumeAccount::Ambient
        );
        assert!(matches!(
            decide(&dirs, Some(ambient.path()), None, &[], false),
            ResumeAccount::NotResumable { .. }
        ));
        assert!(matches!(
            decide(
                &dirs,
                Some(ambient.path()),
                Some(&other_s),
                &[&other_s],
                true
            ),
            ResumeAccount::NotResumable { .. }
        ));
    }

    /// **A transcript under the ambient default with FILE credentials is not
    /// pinned while a spawn with no account lands on that same dir** (or on
    /// nothing): pinning `~/.claude` would move the child's global config to
    /// `$CLAUDE_CONFIG_DIR/.claude.json`. It resumes as Ambient — on the file
    /// check alone, whatever the Keychain-style check says, including when the
    /// no-choice resolution spells the ambient dir differently. Only when the
    /// no-choice resolution would land ELSEWHERE is it pinned, since the pin
    /// is then the only way to keep the resume on the transcript's account.
    #[test]
    fn a_transcript_under_the_ambient_default_with_file_credentials_is_pinned_only_when_no_choice_lands_elsewhere(
    ) {
        let ambient = tempfile::tempdir().unwrap();
        let other = tempfile::tempdir().unwrap();
        write_transcript(ambient.path(), RESUME_CWD, RESUME_ID);
        let (ambient_s, other_s) = (dir_string(&ambient), dir_string(&other));
        // The ambient dir spelled through a `..` segment: one dir, two spellings.
        let ambient_respelled = format!(
            "{ambient_s}/../{}",
            ambient.path().file_name().unwrap().to_string_lossy()
        );
        let dirs = vec![ambient.path().to_path_buf()];

        assert_eq!(
            decide(&dirs, Some(ambient.path()), None, &[&ambient_s], false),
            ResumeAccount::Ambient
        );
        assert_eq!(
            decide(
                &dirs,
                Some(ambient.path()),
                Some(&ambient_respelled),
                &[&ambient_s],
                false
            ),
            ResumeAccount::Ambient
        );
        assert_eq!(
            decide(
                &dirs,
                Some(ambient.path()),
                Some(&other_s),
                &[&ambient_s],
                true
            ),
            ResumeAccount::Pinned(ambient_s.clone())
        );
        assert_eq!(
            decide(
                &dirs,
                Some(ambient.path()),
                Some(&other_s),
                &[&ambient_s],
                false
            ),
            ResumeAccount::Pinned(ambient_s)
        );
    }

    /// Path equality across spellings: separators and a trailing separator do
    /// not make two dirs of one account.
    #[test]
    fn same_dir_sees_through_separators_and_a_trailing_separator() {
        assert!(same_dir(
            Path::new(r"C:\Users\x\.claude"),
            Path::new("C:/Users/x/.claude")
        ));
        assert!(same_dir(
            Path::new("/home/x/.claude/"),
            Path::new("/home/x/.claude")
        ));
        assert!(!same_dir(
            Path::new("/home/x/.claude"),
            Path::new("/home/x/.claude-work")
        ));
    }

    /// An ambient child (no resolved dir) runs — and federates — under the
    /// ambient dir it inherits — a `.claude-<name>` ambient names that account, not a skip —
    /// while a resolved dir always wins, and only with neither is there none.
    #[test]
    fn an_ambient_child_federates_under_the_ambient_dir_it_inherits() {
        let ambient = PathBuf::from("/home/u/.claude-work");
        assert_eq!(
            child_config_dir_with(None, Some(ambient.clone())),
            Some("/home/u/.claude-work".to_string())
        );
        assert_eq!(
            crate::claude_session::federation::derive_account_name(
                &child_config_dir_with(None, Some(ambient.clone())).unwrap()
            ),
            "work"
        );
        assert_eq!(
            child_config_dir_with(Some("/acct/.claude-picked"), Some(ambient)),
            Some("/acct/.claude-picked".to_string())
        );
        assert_eq!(child_config_dir_with(None, None), None);
    }

    /// The carrier a resume launches with: a pin rides as `Pinned`, an ambient
    /// resume as no account plus the inherit flag, not-resumable as its reason.
    #[test]
    fn a_resume_decision_maps_onto_the_session_account_carrier() {
        use crate::ai_provider::AccountChoice;
        assert_eq!(
            ResumeAccount::Pinned("/acct/owner".into()).into_session_account(),
            Ok((Some(AccountChoice::Pinned("/acct/owner".into())), false))
        );
        assert_eq!(
            ResumeAccount::Ambient.into_session_account(),
            Ok((None, true))
        );
        assert_eq!(
            ResumeAccount::NotResumable {
                reason: "gone".into()
            }
            .into_session_account(),
            Err("gone".to_string())
        );
    }

    /// Transcript-sourced titles can carry raw SGR/OSC escapes (a `/rename`
    /// pasted from colored output, or a summary derived from one). Nothing
    /// downstream renders a terminal, so the escape shows up as literal
    /// garbage in the label — and in every UI-Bridge element `text`.
    #[test]
    fn titles_are_stripped_of_ansi_escapes() {
        // The escapes are spelled `\u001b` INSIDE the JSON, which is how a real
        // transcript carries them — JSON forbids a raw control character in a
        // string, so a literal ESC here would fail the parse and the test would
        // pass for the wrong reason.
        let renamed =
            "{\"type\":\"custom-title\",\"customTitle\":\"\\u001b[1;32mgreen\\u001b[0m build\"}";
        let name = extract_resume_name(renamed).expect("custom-title wins");
        assert_eq!(name, "green build");
        assert!(!name.contains('\u{1b}'));

        let summarized =
            "{\"type\":\"summary\",\"summary\":\"\\u001b[31mfix\\u001b[0m the runner\"}";
        let name = extract_resume_name(summarized).expect("summary fallback");
        assert_eq!(name, "fix the runner");
        assert!(!name.contains('\u{1b}'));

        // A title that is NOTHING but escapes has no name left — it must fall
        // through to the next source, not surface as an empty label.
        assert_eq!(
            extract_resume_name("{\"type\":\"custom-title\",\"customTitle\":\"\\u001b[0m\"}"),
            None
        );
    }

    /// Claude writes `{"type":"ai-title","aiTitle":"…"}` records that main
    /// never read. They sit between the operator's explicit `/rename` and the
    /// incidental auto `summary` in the precedence chain.
    #[test]
    fn a_head_custom_title_outranks_a_head_ai_title_in_a_large_transcript() {
        // The bounded production path reads a 64 KB TAIL and a 40-line HEAD. A
        // transcript larger than the tail window whose only `/rename` landed near
        // the head is invisible to the tail scan, so the head slice has to honour
        // the same precedence — otherwise an `ai-title` beside it wins and the
        // operator's explicit name loses to a generated one.
        let dir = std::env::temp_dir().join(format!(
            "qontinui-transcript-precedence-{}",
            uuid::Uuid::new_v4()
        ));
        std::fs::create_dir_all(&dir).expect("temp dir");
        let path = dir.join("session.jsonl");

        let mut content = String::new();
        content.push_str(
            "{\"type\":\"custom-title\",\"customTitle\":\"operator name\"}
",
        );
        content.push_str(
            "{\"type\":\"ai-title\",\"aiTitle\":\"generated name\",\"sessionId\":\"s\"}
",
        );
        // Push both records out of the 64 KB tail window.
        let filler = "{\"type\":\"assistant\",\"pad\":\"".to_string()
            + &"x".repeat(512)
            + "\"}
";
        while content.len() < 96 * 1024 {
            content.push_str(&filler);
        }
        std::fs::write(&path, &content).expect("write transcript");

        assert_eq!(
            extract_resume_name_from_path(&path).as_deref(),
            Some("operator name"),
            "a head custom-title must outrank a head ai-title once both are outside the tail window"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn ai_title_ranks_between_custom_title_and_summary() {
        const AI: &str =
            "{\"type\":\"ai-title\",\"aiTitle\":\"Add data attributes to reflection toggle button\",\"sessionId\":\"5f92f974\"}";
        const SUMMARY: &str = "{\"type\":\"summary\",\"summary\":\"auto summary\"}";
        const RENAMED: &str = "{\"type\":\"custom-title\",\"customTitle\":\"operator name\"}";

        // Only an ai-title → it is the name.
        assert_eq!(
            extract_resume_name(AI).as_deref(),
            Some("Add data attributes to reflection toggle button")
        );

        // ai-title beats summary, in either file order.
        let both = format!("{SUMMARY}\n{AI}");
        assert_eq!(
            extract_resume_name(&both).as_deref(),
            Some("Add data attributes to reflection toggle button")
        );
        let both_reversed = format!("{AI}\n{SUMMARY}");
        assert_eq!(
            extract_resume_name(&both_reversed).as_deref(),
            Some("Add data attributes to reflection toggle button")
        );

        // A `/rename` outranks a generated title, in either file order.
        let all = format!("{RENAMED}\n{AI}\n{SUMMARY}");
        assert_eq!(extract_resume_name(&all).as_deref(), Some("operator name"));
        let all_reversed = format!("{SUMMARY}\n{AI}\n{RENAMED}");
        assert_eq!(
            extract_resume_name(&all_reversed).as_deref(),
            Some("operator name")
        );

        // The LAST ai-title wins, as with custom-title.
        let retitled = format!(
            "{AI}\n{}",
            "{\"type\":\"ai-title\",\"aiTitle\":\"second thoughts\"}"
        );
        assert_eq!(
            extract_resume_name(&retitled).as_deref(),
            Some("second thoughts")
        );
    }

    /// `aiTitle` goes through the same [`sanitize_title`] as every other title
    /// source — no second ANSI scanner, and an all-escape title falls through
    /// rather than surfacing as an empty label.
    #[test]
    fn ai_titles_are_stripped_of_ansi_escapes() {
        let content =
            "{\"type\":\"ai-title\",\"aiTitle\":\"\\u001b[1;36mFix\\u001b[0m the command bar\"}";
        let name = extract_resume_name(content).expect("ai-title is a title source");
        assert_eq!(name, "Fix the command bar");
        assert!(!name.contains('\u{1b}'));

        // Nothing but escapes → no name left, so the summary below it is used.
        let escapes_only = "{\"type\":\"ai-title\",\"aiTitle\":\"\\u001b[0m\"}\n{\"type\":\"summary\",\"summary\":\"real summary\"}";
        assert_eq!(
            extract_resume_name(escapes_only).as_deref(),
            Some("real summary")
        );
    }

    /// The first-message preview is the other title source, and it truncates at
    /// 50 chars — long enough to slice a CSI sequence in half if the strip runs
    /// after rather than before.
    #[test]
    fn display_name_preview_is_stripped_of_ansi_escapes() {
        let preview =
            Some("\u{1b}[1mrefactor the terminal session lifecycle store\u{1b}[0m".to_string());
        let name = generate_display_name(&preview, "");
        assert!(!name.contains('\u{1b}'), "got {name:?}");
        assert!(
            name.starts_with("refactor the terminal session"),
            "got {name:?}"
        );
    }

    /// Claude Code's rule: every UTF-16 unit that is not ASCII `[A-Za-z0-9]`
    /// becomes `-`. Rows are real on-disk shapes (dotted home dirs, `.claude-*`
    /// scratch dirs, underscores, spaces, a Windows drive, non-ASCII).
    #[test]
    fn test_encode_project_path() {
        let cases = [
            // The arming case: `.` maps (the old encoder kept it).
            ("/home/u/.qontinui/x_y", "-home-u--qontinui-x-y"),
            (
                "/home/spinak/.qontinui/scratch/.claude-erik/claude-1000/scratchpad",
                "-home-spinak--qontinui-scratch--claude-erik-claude-1000-scratchpad",
            ),
            ("/home/u/qontinui_parent", "-home-u-qontinui-parent"),
            ("/home/u/my proj", "-home-u-my-proj"),
            (r"C:\Users\x\proj", "C--Users-x-proj"),
            (
                "C:/Users/jspin/Documents/qontinui_parent",
                "C--Users-jspin-Documents-qontinui-parent",
            ),
            (
                r"C:\Users\jspin\Documents\qontinui_parent",
                "C--Users-jspin-Documents-qontinui-parent",
            ),
            // One BMP non-ASCII char is one unit → one `-`.
            ("/home/u/café", "-home-u-caf-"),
            // A non-BMP char is a surrogate pair → two `-`.
            ("/home/u/😀", "-home-u---"),
            // Trailing separators are dropped; a bare root is kept.
            ("/home/u/proj/", "-home-u-proj"),
            (r"C:\Users\x\proj\", "C--Users-x-proj"),
            ("/", "-"),
            (r"C:\", "C--"),
        ];
        for (cwd, want) in cases {
            assert_eq!(encode_project_path(cwd), want, "cwd {cwd:?}");
        }
    }

    /// Over 200 sanitized chars, Claude Code writes `<first 200>-<hash>`; the
    /// hash is not ours to compute, so the resolver finds the dir by prefix
    /// and (with a session id) by the transcript it holds.
    #[test]
    fn long_project_path_resolves_by_prefix_scan() {
        let temp = tempfile::tempdir().unwrap();
        let config_dir = temp.path().join("cfg");
        let cwd = format!("/home/u/{}", "a".repeat(250));
        let encoded = encode_project_path(&cwd);
        assert!(encoded.len() > MAX_PROJECT_DIR_NAME);
        let prefix = encoded.get(..MAX_PROJECT_DIR_NAME).unwrap();

        // A sibling sharing the prefix but holding a different session.
        let other = config_dir
            .join("projects")
            .join(format!("{prefix}-1111aaaa"));
        fs::create_dir_all(&other).unwrap();
        fs::write(other.join("other.jsonl"), minimal_user_jsonl()).unwrap();
        let real = config_dir
            .join("projects")
            .join(format!("{prefix}-2222bbbb"));
        fs::create_dir_all(&real).unwrap();
        fs::write(real.join("sess.jsonl"), minimal_user_jsonl()).unwrap();

        assert_eq!(
            session_transcript_path(&config_dir, &cwd, "sess"),
            real.join("sess.jsonl")
        );
        assert_eq!(
            session_transcript_path(&config_dir, &cwd, "other"),
            other.join("other.jsonl")
        );
        // Unknown session: the untruncated (non-existent) path, as before.
        assert!(!session_transcript_path(&config_dir, &cwd, "nope").exists());
        assert_eq!(read_session(&config_dir, &cwd, "sess").unwrap().len(), 1);
    }

    /// Without a session id, a single prefix match is the dir; among several,
    /// the one whose transcripts record this cwd wins.
    #[test]
    fn long_project_path_lists_the_dir_recording_its_cwd() {
        let temp = tempfile::tempdir().unwrap();
        let config_dir = temp.path().join("cfg");
        let base = format!("/home/u/{}", "b".repeat(250));
        let cwd = format!("{base}/one");
        let sibling_cwd = format!("{base}/two");
        let prefix = encode_project_path(&cwd)
            .get(..MAX_PROJECT_DIR_NAME)
            .unwrap()
            .to_string();
        for (hash, c, sid) in [("aaaa", &sibling_cwd, "s2"), ("bbbb", &cwd, "s1")] {
            let dir = config_dir.join("projects").join(format!("{prefix}-{hash}"));
            fs::create_dir_all(&dir).unwrap();
            let rec = serde_json::json!({
                "type": "user", "uuid": "u1", "cwd": c,
                "timestamp": "2026-01-01T00:00:00Z",
                "message": {"role": "user", "content": "hello"},
            });
            fs::write(dir.join(format!("{sid}.jsonl")), rec.to_string()).unwrap();
        }
        let ids: Vec<String> = list_sessions(&config_dir, &cwd)
            .unwrap()
            .into_iter()
            .map(|s| s.session_id)
            .collect();
        assert_eq!(ids, vec!["s1".to_string()]);
    }

    /// Regression: a session whose cwd has a `.` (`~/.qontinui/…`) is read from
    /// the dir Claude Code actually wrote, not one the encoder invented.
    #[test]
    fn read_session_finds_a_dotted_cwd_transcript() {
        let temp = tempfile::tempdir().unwrap();
        let config_dir = temp.path().join(".claude-erik");
        let cwd = "/home/u/.qontinui/scratch/x_y";
        let dir = config_dir
            .join("projects")
            .join("-home-u--qontinui-scratch-x-y");
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("sess.jsonl"), minimal_user_jsonl()).unwrap();

        let msgs = read_session(&config_dir, cwd, "sess").unwrap();
        assert_eq!(msgs.len(), 1);
        assert_eq!(
            read_user_prompts(&config_dir, cwd, "sess", None)
                .unwrap()
                .prompts
                .len(),
            1
        );
    }

    #[test]
    fn same_cwd_ignores_trailing_and_mixed_separators() {
        assert!(same_cwd("/home/u/proj", "/home/u/proj/"));
        assert!(same_cwd(r"C:\Users\x\proj", "C:/Users/x/proj"));
        assert!(!same_cwd("/home/u/proj", "/home/u/proj2"));
    }

    /// A long-name dir sharing the 200-char prefix but recording a DIFFERENT
    /// cwd is not this project's dir, even when it is the only candidate.
    #[test]
    fn long_project_path_ignores_a_lone_sibling_dir() {
        let temp = tempfile::tempdir().unwrap();
        let config_dir = temp.path().join("cfg");
        let base = format!("/home/u/{}", "c".repeat(250));
        let cwd = format!("{base}/one");
        let prefix = encode_project_path(&cwd)
            .get(..MAX_PROJECT_DIR_NAME)
            .unwrap()
            .to_string();
        let dir = config_dir.join("projects").join(format!("{prefix}-aaaa"));
        fs::create_dir_all(&dir).unwrap();
        let rec = serde_json::json!({
            "type": "user", "uuid": "u1", "cwd": format!("{base}/two"),
            "timestamp": "2026-01-01T00:00:00Z",
            "message": {"role": "user", "content": "hello"},
        });
        fs::write(dir.join("s2.jsonl"), rec.to_string()).unwrap();
        let listed = list_sessions(&config_dir, &cwd).unwrap_or_default();
        assert!(
            listed.is_empty(),
            "listed a sibling cwd's sessions: {listed:?}"
        );
    }

    /// A migrated session leaves a frozen copy at the SAME encoded path in its
    /// old config dir. The newest copy wins across config dirs, whichever dir
    /// a caller's loop reaches first.
    #[test]
    fn newest_copy_wins_over_a_frozen_copy_in_another_config_dir() {
        let temp = tempfile::tempdir().unwrap();
        let old_cfg = temp.path().join("old");
        let new_cfg = temp.path().join("new");
        let stale = old_cfg.join("projects").join("-proj");
        let live = new_cfg.join("projects").join("-proj");
        fs::create_dir_all(&stale).unwrap();
        fs::create_dir_all(&live).unwrap();
        fs::write(stale.join("sess.jsonl"), minimal_user_jsonl()).unwrap();
        let older = std::time::SystemTime::now() - std::time::Duration::from_secs(3600);
        fs::File::options()
            .write(true)
            .open(stale.join("sess.jsonl"))
            .unwrap()
            .set_modified(older)
            .unwrap();
        fs::write(live.join("sess.jsonl"), minimal_user_jsonl()).unwrap();

        for order in [
            [old_cfg.clone(), new_cfg.clone()],
            [new_cfg.clone(), old_cfg.clone()],
        ] {
            assert_eq!(
                newest_copy_among(&order, "sess"),
                Some(live.join("sess.jsonl"))
            );
        }
        // A listed dir appearing twice is swept once and changes nothing.
        assert_eq!(
            newest_copy_among(&[old_cfg.clone(), old_cfg.clone()], "sess"),
            Some(stale.join("sess.jsonl"))
        );
        assert_eq!(newest_copy_among(&[old_cfg], "absent"), None);
    }

    /// The many-session lookup is an optimisation of the one-session sweep, so
    /// it must answer every session as that sweep does: one copy, several copies
    /// of different ages, none, one behind a link, and one that only a recorded
    /// dir outside the discovered set holds.
    #[test]
    fn the_finder_answers_every_session_as_the_single_sweep_does() {
        let temp = tempfile::tempdir().unwrap();
        let cfg = |name: &str| temp.path().join(name);
        let now = SystemTime::now();
        let put = |config_dir: &Path, project: &str, id: &str, age_secs: u64| {
            let dir = config_dir.join("projects").join(project);
            fs::create_dir_all(&dir).unwrap();
            let path = dir.join(format!("{id}.jsonl"));
            fs::write(&path, minimal_user_jsonl()).unwrap();
            fs::File::options()
                .write(true)
                .open(&path)
                .unwrap()
                .set_modified(now - std::time::Duration::from_secs(age_secs))
                .unwrap();
        };
        put(&cfg("a"), "-one", "single", 10);
        put(&cfg("a"), "-one", "migrated", 500);
        put(&cfg("b"), "-one", "migrated", 20);
        put(&cfg("a"), "-one", "moved", 40);
        put(&cfg("a"), "-two", "moved", 30);
        put(&cfg("outside"), "-one", "outside-only", 5);
        put(&cfg("outside"), "-one", "single", 1);
        let mut held = vec!["single", "migrated", "moved", "outside-only"];
        // None of these is a session's transcript.
        let not_held = ["folder", "stray", "dangling", "absent"];
        fs::create_dir_all(cfg("b").join("projects/-one/folder.jsonl")).unwrap();
        fs::write(cfg("b").join("projects/stray.jsonl"), "").unwrap();
        #[cfg(unix)]
        {
            let link = |to: PathBuf, from: &str| {
                std::os::unix::fs::symlink(to, cfg("b").join("projects").join(from)).unwrap();
            };
            put(&cfg("elsewhere"), "-far", "in-a-linked-folder", 60);
            put(&cfg("elsewhere"), "-far", "target", 60);
            let far = cfg("elsewhere").join("projects/-far");
            link(far.clone(), "-linked");
            link(far.join("target.jsonl"), "-one/linked.jsonl");
            link(far.join("deleted.jsonl"), "-one/dangling.jsonl");
            held.extend(["in-a-linked-folder", "linked"]);
        }

        let discovered = vec![cfg("a"), cfg("b"), cfg("never-ran")];
        let finder = TranscriptFinder::over(discovered.clone());
        let mut found = HashSet::new();
        for also_in in [None, Some(cfg("outside")), Some(cfg("a"))] {
            let mut dirs = discovered.clone();
            dirs.extend(also_in.clone());
            for id in held.iter().copied().chain(not_held) {
                let one = newest_copy_among(&dirs, id);
                found.extend(one.is_some().then_some(id));
                assert_eq!(finder.newest_copy(also_in.as_deref(), id), one, "{id}");
            }
        }
        assert_eq!(found, HashSet::from_iter(held), "the fixture is wrong");
    }

    #[test]
    fn a_name_is_read_again_only_when_the_transcript_changed() {
        use std::io::Write;
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("session.jsonl");
        let renamed =
            |to: &str| format!("{{\"type\":\"custom-title\",\"customTitle\":\"{to}\"}}\n");
        let name = || resume_or_preview_name_from_path(&path);
        fs::write(&path, renamed("first")).unwrap();
        assert_eq!(name().as_deref(), Some("first"));

        // As long as before and with the same time, it counts as unchanged.
        let written = fs::metadata(&path).unwrap().modified().unwrap();
        fs::write(&path, renamed("other")).unwrap();
        let file = fs::File::options().append(true).open(&path).unwrap();
        file.set_modified(written).unwrap();
        assert_eq!(name().as_deref(), Some("first"), "read again");

        // A later time alone is a change, and so is another length.
        let later = written + std::time::Duration::from_secs(1);
        file.set_modified(later).unwrap();
        assert_eq!(name().as_deref(), Some("other"));
        (&file).write_all(renamed("third").as_bytes()).unwrap();
        file.set_modified(later).unwrap();
        assert_eq!(name().as_deref(), Some("third"));
    }

    /// One listing serves the whole request: a file that appears after the
    /// first lookup is not seen, because nothing is listed again.
    #[test]
    fn the_finder_lists_each_config_dir_once() {
        let temp = tempfile::tempdir().unwrap();
        let project = temp.path().join("projects").join("-one");
        fs::create_dir_all(&project).unwrap();
        fs::write(project.join("first.jsonl"), minimal_user_jsonl()).unwrap();
        let finder = TranscriptFinder::over(vec![temp.path().to_path_buf()]);
        assert_eq!(finder.newest_copy(None, "absent"), None);
        fs::write(project.join("later.jsonl"), minimal_user_jsonl()).unwrap();
        assert_eq!(finder.newest_copy(None, "later"), None, "listed again");
        assert_eq!(
            finder.newest_copy(None, "first"),
            Some(project.join("first.jsonl"))
        );
    }

    /// When the computed dir misses but the session id is known, the readers
    /// fall back to the by-id sweep of the config dir.
    #[test]
    fn read_session_falls_back_to_by_id_sweep() {
        let temp = tempfile::tempdir().unwrap();
        let config_dir = temp.path().join("cfg");
        let dir = config_dir.join("projects").join("-somewhere-else");
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("sess.jsonl"), minimal_user_jsonl()).unwrap();

        assert_eq!(
            newest_copy_among(std::slice::from_ref(&config_dir), "sess"),
            Some(dir.join("sess.jsonl"))
        );
        assert_eq!(
            newest_copy_among(std::slice::from_ref(&config_dir), "nope"),
            None
        );
        assert_eq!(
            read_session(&config_dir, "/moved/cwd", "sess")
                .unwrap()
                .len(),
            1
        );
    }

    #[test]
    fn test_parse_user_record_text() {
        let record = serde_json::json!({
            "type": "user",
            "uuid": "test-uuid",
            "timestamp": "2025-01-01T00:00:00Z",
            "message": {
                "role": "user",
                "content": "Hello world"
            }
        });
        let msg = parse_user_record(&record).unwrap();
        assert_eq!(msg.text, "Hello world");
        assert_eq!(msg.msg_type, "user");
    }

    #[test]
    fn test_parse_user_record_array_content() {
        let record = serde_json::json!({
            "type": "user",
            "uuid": "test-uuid",
            "timestamp": "2025-01-01T00:00:00Z",
            "message": {
                "role": "user",
                "content": [
                    {"type": "text", "text": "Hello"},
                    {"type": "tool_result", "tool_use_id": "x", "content": "result"}
                ]
            }
        });
        let msg = parse_user_record(&record).unwrap();
        assert_eq!(msg.text, "Hello");
    }

    #[test]
    fn test_parse_user_record_tool_result_only() {
        let record = serde_json::json!({
            "type": "user",
            "uuid": "test-uuid",
            "timestamp": "2025-01-01T00:00:00Z",
            "message": {
                "role": "user",
                "content": [
                    {"type": "tool_result", "tool_use_id": "x", "content": "result"}
                ]
            }
        });
        assert!(parse_user_record(&record).is_none());
    }

    #[test]
    fn test_parse_assistant_record() {
        let record = serde_json::json!({
            "type": "assistant",
            "uuid": "test-uuid",
            "timestamp": "2025-01-01T00:00:00Z",
            "message": {
                "model": "claude-opus-4-6",
                "role": "assistant",
                "content": [
                    {"type": "thinking", "thinking": "..."},
                    {"type": "text", "text": "Here is my response"},
                    {"type": "tool_use", "id": "t1", "name": "Read", "input": {}}
                ]
            }
        });
        let msg = parse_assistant_record(&record).unwrap();
        assert_eq!(msg.text, "Here is my response");
        assert_eq!(msg.model, Some("claude-opus-4-6".to_string()));
        assert!(msg.has_tool_use);
    }

    #[test]
    fn test_extract_text_from_messages() {
        let messages = vec![
            TranscriptMessage {
                uuid: "1".to_string(),
                msg_type: "user".to_string(),
                timestamp: "2025-01-01T00:00:00Z".to_string(),
                text: "Build a calculator".to_string(),
                plan_content: None,
                model: None,
                has_tool_use: false,
            },
            TranscriptMessage {
                uuid: "2".to_string(),
                msg_type: "assistant".to_string(),
                timestamp: "2025-01-01T00:00:01Z".to_string(),
                text: "I'll create a calculator app.".to_string(),
                plan_content: None,
                model: Some("claude-opus-4-6".to_string()),
                has_tool_use: true,
            },
        ];
        let text = extract_text_from_messages(&messages);
        assert!(text.contains("## User"));
        assert!(text.contains("Build a calculator"));
        assert!(text.contains("## Assistant"));
        assert!(text.contains("I'll create a calculator app."));
    }

    #[test]
    fn test_extract_first_user_preview() {
        let content = r#"{"type":"system","uuid":"s1","timestamp":"2025-01-01T00:00:00Z"}
{"type":"user","uuid":"u1","timestamp":"2025-01-01T00:00:01Z","message":{"role":"user","content":"Fix the login bug so that users can authenticate properly"}}
{"type":"assistant","uuid":"a1","timestamp":"2025-01-01T00:00:02Z","message":{"role":"assistant","content":[{"type":"text","text":"I'll fix it."}]}}"#;
        let preview = extract_first_user_preview(content);
        assert_eq!(
            preview,
            Some("Fix the login bug so that users can authenticate properly".to_string())
        );
    }

    #[test]
    fn test_extract_first_user_preview_truncates() {
        let long_msg = "a".repeat(120);
        let content = format!(
            r#"{{"type":"user","uuid":"u1","timestamp":"2025-01-01T00:00:00Z","message":{{"role":"user","content":"{}"}}}}"#,
            long_msg
        );
        let preview = extract_first_user_preview(&content).unwrap();
        assert!(preview.len() <= 84); // 80 chars + "..."
        assert!(preview.ends_with("..."));
    }

    #[test]
    fn test_generate_display_name_from_message() {
        let preview = Some("Fix the login bug so users can log in".to_string());
        let name = generate_display_name(&preview, "2025-03-07T14:30:00Z");
        assert_eq!(name, "Fix the login bug so users can log in");
    }

    #[test]
    fn test_generate_display_name_truncates_long() {
        let preview =
            Some("Refactor the entire authentication system to use OAuth2 with PKCE flow and add refresh token rotation".to_string());
        let name = generate_display_name(&preview, "2025-03-07T14:30:00Z");
        assert!(name.len() <= 55); // ~50 chars + "..."
        assert!(name.ends_with("..."));
    }

    #[test]
    fn test_generate_display_name_fallback_to_date() {
        let name = generate_display_name(&Some("/commit".to_string()), "2025-03-07T14:30:00Z");
        assert!(name.starts_with("Session "));
    }

    #[test]
    fn test_generate_display_name_fallback_no_message() {
        let name = generate_display_name(&None, "2025-03-07T14:30:00Z");
        assert!(name.starts_with("Session "));
    }

    #[test]
    fn test_generate_display_name_strips_generic_prefix() {
        let preview = Some(
            "Implement the following plan:\n\n# UI Bridge Integration\n\nSome details..."
                .to_string(),
        );
        let name = generate_display_name(&preview, "2025-03-07T14:30:00Z");
        assert_eq!(name, "UI Bridge Integration");
    }

    // ── Resume-name extraction tests (previous-sessions listing) ─────────────

    #[test]
    fn extract_resume_name_single_rename() {
        let content = "\
{\"type\":\"summary\",\"summary\":\"Auto title\"}
{\"type\":\"user\",\"uuid\":\"u1\",\"message\":{\"role\":\"user\",\"content\":\"hi\"}}
{\"type\":\"custom-title\",\"customTitle\":\"My renamed session\",\"sessionId\":\"abc\"}";
        assert_eq!(
            extract_resume_name(content).as_deref(),
            Some("My renamed session")
        );
    }

    #[test]
    fn extract_resume_name_multiple_renames_last_wins() {
        let content = "\
{\"type\":\"custom-title\",\"customTitle\":\"First name\",\"sessionId\":\"abc\"}
{\"type\":\"assistant\",\"uuid\":\"a1\",\"message\":{\"role\":\"assistant\",\"content\":[{\"type\":\"text\",\"text\":\"ok\"}]}}
{\"type\":\"custom-title\",\"customTitle\":\"Second name\",\"sessionId\":\"abc\"}
{\"type\":\"custom-title\",\"customTitle\":\"Final name\",\"sessionId\":\"abc\"}";
        assert_eq!(
            extract_resume_name(content).as_deref(),
            Some("Final name"),
            "the LAST custom-title is the current resume name"
        );
    }

    #[test]
    fn extract_resume_name_summary_fallback_when_no_custom_title() {
        let content = "\
{\"type\":\"summary\",\"summary\":\"Fix the login bug\"}
{\"type\":\"user\",\"uuid\":\"u1\",\"message\":{\"role\":\"user\",\"content\":\"go\"}}";
        assert_eq!(
            extract_resume_name(content).as_deref(),
            Some("Fix the login bug")
        );
    }

    #[test]
    fn extract_resume_name_custom_title_beats_later_summary() {
        // A custom-title anywhere wins over a summary, even a later one.
        let content = "\
{\"type\":\"custom-title\",\"customTitle\":\"Renamed\",\"sessionId\":\"abc\"}
{\"type\":\"summary\",\"summary\":\"Some auto summary\"}";
        assert_eq!(extract_resume_name(content).as_deref(), Some("Renamed"));
    }

    #[test]
    fn extract_resume_name_none_when_neither() {
        let content = "\
{\"type\":\"user\",\"uuid\":\"u1\",\"message\":{\"role\":\"user\",\"content\":\"hi\"}}
{\"type\":\"assistant\",\"uuid\":\"a1\",\"message\":{\"role\":\"assistant\",\"content\":[{\"type\":\"text\",\"text\":\"ok\"}]}}";
        assert_eq!(extract_resume_name(content), None);
    }

    #[test]
    fn extract_resume_name_from_path_reads_tail_custom_title() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("sess.jsonl");
        // A summary near the head, a lot of filler, then the rename at the end.
        let mut content = String::from("{\"type\":\"summary\",\"summary\":\"Auto\"}\n");
        for i in 0..500 {
            content.push_str(&format!(
                "{{\"type\":\"assistant\",\"uuid\":\"a{i}\",\"message\":{{\"role\":\"assistant\",\"content\":[{{\"type\":\"text\",\"text\":\"line {i}\"}}]}}}}\n"
            ));
        }
        content.push_str(
            "{\"type\":\"custom-title\",\"customTitle\":\"Tail rename\",\"sessionId\":\"z\"}\n",
        );
        std::fs::write(&path, content).unwrap();
        assert_eq!(
            extract_resume_name_from_path(&path).as_deref(),
            Some("Tail rename")
        );
    }

    #[test]
    fn extract_resume_name_from_path_summary_head_fallback() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("sess.jsonl");
        let content = "\
{\"type\":\"summary\",\"summary\":\"Head summary title\"}
{\"type\":\"user\",\"uuid\":\"u1\",\"message\":{\"role\":\"user\",\"content\":\"go\"}}
";
        std::fs::write(&path, content).unwrap();
        assert_eq!(
            extract_resume_name_from_path(&path).as_deref(),
            Some("Head summary title")
        );
    }

    #[test]
    fn test_find_transcript_config_dirs() {
        // This test just verifies it doesn't panic — results depend on the machine
        let dirs = find_transcript_config_dirs(&qontinui_runner_lib::cli_profile::claude::PROFILE);
        // On the dev machine, we should find at least one
        // (but don't assert that in CI)
        let _ = dirs;

        // A profile whose sessions do not live in per-account config dirs has
        // none: the sweep would hand it Claude's.
        let mut home_dir = qontinui_runner_lib::cli_profile::claude::PROFILE.clone();
        home_dir.account_isolation = qontinui_types::cli_session::AccountIsolation::HomeDir;
        assert!(find_transcript_config_dirs(&home_dir).is_empty());
    }

    // ── Touched-File Extraction tests (Phase 1.5) ────────────────────────────

    #[test]
    fn test_extract_touched_files_single_edit() {
        // Real-shape JSONL fixture with one `Edit` tool_use.
        let record = serde_json::json!({
            "type": "assistant",
            "uuid": "asst-1",
            "timestamp": "2026-05-09T12:34:56.789Z",
            "message": {
                "model": "claude-opus-4-7",
                "role": "assistant",
                "content": [
                    {"type": "text", "text": "I'll edit the file."},
                    {
                        "type": "tool_use",
                        "id": "tool-1",
                        "name": "Edit",
                        "input": {
                            "file_path": "D:/qontinui-root/foo.rs",
                            "old_string": "fn old()",
                            "new_string": "fn new()"
                        }
                    }
                ]
            }
        });
        let touched = extract_touched_files_from_assistant_record("sess-A", &record);
        assert_eq!(touched.len(), 1);
        assert_eq!(touched[0].session_id, "sess-A");
        assert_eq!(touched[0].file_path, "D:/qontinui-root/foo.rs");
        assert_eq!(touched[0].tool, ToolKind::Edit);
        // Timestamp parsed from ISO-8601 is non-zero and matches what
        // chrono produces — exact value is brittle across leap-second
        // tables, so just bound it. The fixture is mid-2026.
        let ms = touched[0].recorded_at_ms;
        let approx_2026_min = 1_700_000_000_000u64; // late 2023
        let approx_2030_max = 1_900_000_000_000u64; // 2030
        assert!(
            ms > approx_2026_min && ms < approx_2030_max,
            "expected mid-2020s timestamp ms, got {}",
            ms
        );
    }

    #[test]
    fn test_extract_touched_files_unknown_tool_skipped() {
        let record = serde_json::json!({
            "type": "assistant",
            "uuid": "asst-2",
            "timestamp": "2026-05-09T12:34:56Z",
            "message": {
                "role": "assistant",
                "content": [
                    {
                        "type": "tool_use",
                        "id": "tool-2",
                        "name": "Read",
                        "input": {"file_path": "/should/not/track.rs"}
                    }
                ]
            }
        });
        let touched = extract_touched_files_from_assistant_record("sess-B", &record);
        assert!(
            touched.is_empty(),
            "Read tool must NOT produce a TouchedFile"
        );
    }

    #[test]
    fn test_extract_touched_files_missing_file_path_silent() {
        let record = serde_json::json!({
            "type": "assistant",
            "uuid": "asst-3",
            "timestamp": "2026-05-09T12:34:56Z",
            "message": {
                "role": "assistant",
                "content": [
                    {
                        "type": "tool_use",
                        "id": "tool-3",
                        "name": "Edit",
                        "input": {
                            "old_string": "x",
                            "new_string": "y"
                            // file_path missing
                        }
                    }
                ]
            }
        });
        let touched = extract_touched_files_from_assistant_record("sess-C", &record);
        assert!(
            touched.is_empty(),
            "Missing file_path must produce empty result, not error"
        );
    }

    #[test]
    fn test_parse_line_malformed_json_returns_err() {
        let bad = r#"{"type": "assistant", "broken": "#;
        let result = parse_line_for_touched_files("sess-D", bad);
        assert!(matches!(result, Err(ParseError::MalformedJson(_))));
    }

    #[test]
    fn test_extract_touched_files_multiedit_one_per_call() {
        // MultiEdit with 5 inner edits to the same file → 1 TouchedFile.
        let record = serde_json::json!({
            "type": "assistant",
            "uuid": "asst-4",
            "timestamp": "2026-05-09T12:34:56Z",
            "message": {
                "role": "assistant",
                "content": [
                    {
                        "type": "tool_use",
                        "id": "tool-4",
                        "name": "MultiEdit",
                        "input": {
                            "file_path": "/tmp/multi.rs",
                            "edits": [
                                {"old_string": "a", "new_string": "1"},
                                {"old_string": "b", "new_string": "2"},
                                {"old_string": "c", "new_string": "3"},
                                {"old_string": "d", "new_string": "4"},
                                {"old_string": "e", "new_string": "5"}
                            ]
                        }
                    }
                ]
            }
        });
        let touched = extract_touched_files_from_assistant_record("sess-E", &record);
        assert_eq!(touched.len(), 1);
        assert_eq!(touched[0].file_path, "/tmp/multi.rs");
        assert_eq!(touched[0].tool, ToolKind::MultiEdit);
    }

    #[test]
    fn test_extract_touched_files_mixed_blocks() {
        // Read + Edit blocks → exactly 1 TouchedFile (the Edit).
        let record = serde_json::json!({
            "type": "assistant",
            "uuid": "asst-5",
            "timestamp": "2026-05-09T12:34:56Z",
            "message": {
                "role": "assistant",
                "content": [
                    {
                        "type": "tool_use",
                        "id": "tool-5a",
                        "name": "Read",
                        "input": {"file_path": "/skip/me.rs"}
                    },
                    {
                        "type": "tool_use",
                        "id": "tool-5b",
                        "name": "Edit",
                        "input": {
                            "file_path": "/keep/me.rs",
                            "old_string": "x",
                            "new_string": "y"
                        }
                    }
                ]
            }
        });
        let touched = extract_touched_files_from_assistant_record("sess-F", &record);
        assert_eq!(touched.len(), 1);
        assert_eq!(touched[0].file_path, "/keep/me.rs");
        assert_eq!(touched[0].tool, ToolKind::Edit);
    }

    #[test]
    fn test_parse_line_for_touched_files_non_assistant_returns_empty() {
        // user records produce no touched files even if they reference paths.
        let line = r#"{"type":"user","uuid":"u1","timestamp":"2026-05-09T00:00:00Z","message":{"role":"user","content":"please edit foo.rs"}}"#;
        let result = parse_line_for_touched_files("sess-G", line).unwrap();
        assert!(result.is_empty());
    }

    #[test]
    fn test_parse_line_for_touched_files_empty_line_ok() {
        // Trailing/empty lines must not error.
        assert!(parse_line_for_touched_files("sess-H", "")
            .unwrap()
            .is_empty());
        assert!(parse_line_for_touched_files("sess-H", "   ")
            .unwrap()
            .is_empty());
    }

    #[test]
    fn test_parse_line_for_touched_files_full_pipeline_write() {
        // End-to-end: full JSONL line → TouchedFile.
        let line = r#"{"type":"assistant","uuid":"a-9","timestamp":"2026-05-09T01:02:03Z","message":{"model":"claude-opus-4-7","role":"assistant","content":[{"type":"tool_use","id":"t","name":"Write","input":{"file_path":"/new/file.rs","content":"fn main(){}"}}]}}"#;
        let touched = parse_line_for_touched_files("sess-I", line).unwrap();
        assert_eq!(touched.len(), 1);
        assert_eq!(touched[0].tool, ToolKind::Write);
        assert_eq!(touched[0].file_path, "/new/file.rs");
        assert_eq!(touched[0].session_id, "sess-I");
    }

    // ── Agent-log extraction (Phase 2) ───────────────────────────────────────

    #[test]
    fn test_parse_line_for_agent_log_assistant_and_tool_use_in_order() {
        // An assistant record carrying a text block followed by a tool_use
        // block yields both observations in document order.
        let line = r#"{"type":"assistant","uuid":"a-1","timestamp":"2026-05-09T01:02:03Z","message":{"role":"assistant","content":[{"type":"text","text":"Reading the file now."},{"type":"tool_use","id":"t","name":"Read","input":{"file_path":"/a/b.rs"}}]}}"#;
        let obs = parse_line_for_agent_log(line);
        assert_eq!(
            obs,
            vec![
                AgentLogObs::Assistant {
                    text: "Reading the file now.".to_string()
                },
                AgentLogObs::ToolUse {
                    tool: "Read".to_string(),
                    input: Some(r#"{"file_path":"/a/b.rs"}"#.to_string()),
                },
            ]
        );
    }

    #[test]
    fn test_parse_line_for_agent_log_skips_user_lines() {
        // A `user` record (and other non-assistant noise) produces no
        // observations — the watcher only streams assistant activity.
        let user = r#"{"type":"user","uuid":"u1","timestamp":"2026-05-09T00:00:01Z","message":{"role":"user","content":"hi"}}"#;
        assert!(parse_line_for_agent_log(user).is_empty());

        // Empty / malformed lines are tolerated (no panic, no output).
        assert!(parse_line_for_agent_log("").is_empty());
        assert!(parse_line_for_agent_log("   ").is_empty());
        assert!(parse_line_for_agent_log("{not json").is_empty());
    }

    #[test]
    fn test_parse_line_for_agent_log_skips_thinking_and_empty_text() {
        // `thinking` blocks and blank text blocks are skipped; a tool_use with
        // no input emits a ToolUse with `input: None`.
        let line = r#"{"type":"assistant","uuid":"a-2","timestamp":"2026-05-09T01:02:03Z","message":{"role":"assistant","content":[{"type":"thinking","thinking":"hmm"},{"type":"text","text":"   "},{"type":"tool_use","id":"t","name":"TodoWrite"}]}}"#;
        let obs = parse_line_for_agent_log(line);
        assert_eq!(
            obs,
            vec![AgentLogObs::ToolUse {
                tool: "TodoWrite".to_string(),
                input: None,
            }]
        );
    }

    #[test]
    fn test_truncate_for_log_caps_oversized_text() {
        let big = "x".repeat(AGENT_LOG_TEXT_CAP + 100);
        let out = truncate_for_log(&big);
        assert!(out.len() < big.len());
        assert!(out.ends_with("…[truncated]"));
        // Small text is passed through verbatim.
        assert_eq!(truncate_for_log("small"), "small");
    }

    // ── get_latest_session_id `since` filter (Phase 1.5) ─────────────────────
    //
    // These cover the two new behaviours added by
    // `plans/traffic-light-session-id-followups.md` Phase 1:
    // - the mtime-sorted fallback drops sessions whose mtime is `<= since`
    // - the `.claude.json` shortcut falls through (instead of early-returning)
    //   when its session's mtime is `<= since`

    /// One JSONL record with a single user message — enough for `list_sessions`
    /// to consider the session non-empty (`message_count == 1`) and produce a
    /// real `TranscriptSession`. Workflow-marker free.
    pub(super) fn minimal_user_jsonl() -> &'static str {
        r#"{"type":"user","uuid":"u1","timestamp":"2026-01-01T00:00:00Z","message":{"role":"user","content":"hello"}}"#
    }

    /// Write a synthetic JSONL session at `<config_dir>/projects/<encoded>/<id>.jsonl`
    /// and force its mtime via `filetime::set_file_mtime`. Returns the file path.
    pub(super) fn write_session_with_mtime(
        config_dir: &Path,
        project_path: &str,
        session_id: &str,
        mtime: chrono::DateTime<chrono::Utc>,
    ) -> PathBuf {
        let encoded = encode_project_path(project_path);
        let project_dir = config_dir.join("projects").join(&encoded);
        std::fs::create_dir_all(&project_dir).unwrap();
        let file_path = project_dir.join(format!("{}.jsonl", session_id));
        std::fs::write(&file_path, minimal_user_jsonl()).unwrap();

        // Preserve sub-second precision — the clock-skew boundary test needs
        // mtime resolution finer than 1 second.
        let ft =
            filetime::FileTime::from_unix_time(mtime.timestamp(), mtime.timestamp_subsec_nanos());
        filetime::set_file_mtime(&file_path, ft).unwrap();
        file_path
    }

    /// Clear cached entries that may shadow our fixture mtimes. The shared
    /// `SESSION_CACHE` is process-wide and other tests in this binary touch
    /// it; if a stale entry lingers under our tempdir's prefix, `list_sessions`
    /// can return a cached `TranscriptSession` whose `last_modified` doesn't
    /// match the freshly-set fixture mtime.
    pub(super) fn clear_cache_under(prefix: &Path) {
        let mut cache = SESSION_CACHE.lock().unwrap_or_else(|e| e.into_inner());
        cache.retain(|p, _| !p.starts_with(prefix));
    }

    // ── Item 3a: the process-global cache lock must not span the walk ────
    //
    // Deterministic, not timing-based: the walk itself calls `walk_probe()`
    // once per transcript, and the probe asks a SEPARATE thread to `try_lock`
    // `SESSION_CACHE` at that instant. Holding the lock across the walk (the
    // pre-2026-08-23 shape) makes every one of those attempts fail.

    static PROBE_ATTEMPTS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    static PROBE_ACQUIRED: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

    fn try_lock_from_another_thread() {
        use std::sync::atomic::Ordering;
        PROBE_ATTEMPTS.fetch_add(1, Ordering::SeqCst);
        // A different thread, so this is a real cross-thread acquisition and
        // not same-thread reentrancy.
        //
        // Retried briefly: other tests in this binary take the lock for
        // microseconds (cache get/put) and can collide with a single attempt.
        // The walk thread is blocked on this `join`, so a lock held ACROSS the
        // walk is never released and every retry still fails — the property
        // stays deterministic.
        let got = std::thread::spawn(|| {
            (0..50).any(|_| {
                let ok = SESSION_CACHE.try_lock().is_ok();
                if !ok {
                    std::thread::sleep(std::time::Duration::from_millis(1));
                }
                ok
            })
        })
        .join()
        .unwrap_or(false);
        if got {
            PROBE_ACQUIRED.fetch_add(1, Ordering::SeqCst);
        }
    }

    #[test]
    fn the_session_cache_lock_is_not_held_across_the_directory_walk() {
        use std::sync::atomic::Ordering;

        let temp = tempfile::tempdir().unwrap();
        let config_dir = temp.path().to_path_buf();
        let project_dir = temp.path().join("walk_project");
        std::fs::create_dir_all(&project_dir).unwrap();
        let project_path = project_dir.to_string_lossy().to_string();

        let t = chrono::DateTime::<chrono::Utc>::from_timestamp(1_700_000_000, 0).unwrap();
        for i in 0..12 {
            write_session_with_mtime(&config_dir, &project_path, &format!("walk-{i}"), t);
        }
        clear_cache_under(temp.path());

        PROBE_ATTEMPTS.store(0, Ordering::SeqCst);
        PROBE_ACQUIRED.store(0, Ordering::SeqCst);
        WALK_PROBE.with(|p| p.set(Some(try_lock_from_another_thread)));

        let sessions = list_sessions(&config_dir, &project_path).expect("walk succeeded");

        WALK_PROBE.with(|p| p.set(None));

        assert_eq!(
            sessions.len(),
            12,
            "the walk must still return every session"
        );
        let attempts = PROBE_ATTEMPTS.load(Ordering::SeqCst);
        let acquired = PROBE_ACQUIRED.load(Ordering::SeqCst);
        assert_eq!(attempts, 12, "the walk must have been probed once per file");
        assert_eq!(
            acquired, attempts,
            "SESSION_CACHE was unavailable to another thread during the walk \
             ({acquired}/{attempts} acquisitions) — the lock is being held across the file IO"
        );
    }

    #[test]
    fn get_latest_session_id_filters_by_since() {
        let temp = tempfile::tempdir().unwrap();
        let config_dir = temp.path().to_path_buf();
        // Use a project path that won't have a real .claude.json sitting on
        // disk — the lookup below would otherwise read the user's actual
        // workspace `.claude.json` and pick a foreign session.
        let project_path = temp
            .path()
            .join("fake_project")
            .to_string_lossy()
            .to_string();
        std::fs::create_dir_all(temp.path().join("fake_project")).unwrap();

        let before = chrono::DateTime::<chrono::Utc>::from_timestamp(1_700_000_000, 0).unwrap();
        let after = chrono::DateTime::<chrono::Utc>::from_timestamp(1_700_001_000, 0).unwrap();
        let since = chrono::DateTime::<chrono::Utc>::from_timestamp(1_700_000_500, 0).unwrap();

        let _ = write_session_with_mtime(&config_dir, &project_path, "old-session", before);
        let _ = write_session_with_mtime(&config_dir, &project_path, "new-session", after);
        clear_cache_under(temp.path());

        // No filter → freshest wins.
        let latest = get_latest_session_id(&config_dir, &project_path, None).unwrap();
        assert_eq!(latest.session_id, "new-session");

        // Filter excludes old-session, keeps new-session.
        let filtered = get_latest_session_id(&config_dir, &project_path, Some(since)).unwrap();
        assert_eq!(filtered.session_id, "new-session");

        // Filter excludes BOTH → None.
        let strict = chrono::DateTime::<chrono::Utc>::from_timestamp(1_700_002_000, 0).unwrap();
        assert!(get_latest_session_id(&config_dir, &project_path, Some(strict)).is_none());
    }

    #[test]
    fn get_latest_session_id_skips_claude_json_when_stale() {
        let temp = tempfile::tempdir().unwrap();
        let config_dir = temp.path().to_path_buf();
        let project_dir = temp.path().join("fake_project");
        std::fs::create_dir_all(&project_dir).unwrap();
        let project_path = project_dir.to_string_lossy().to_string();

        let before = chrono::DateTime::<chrono::Utc>::from_timestamp(1_700_000_000, 0).unwrap();
        let after = chrono::DateTime::<chrono::Utc>::from_timestamp(1_700_001_000, 0).unwrap();
        let since = chrono::DateTime::<chrono::Utc>::from_timestamp(1_700_000_500, 0).unwrap();

        let _ = write_session_with_mtime(&config_dir, &project_path, "old-session", before);
        let _ = write_session_with_mtime(&config_dir, &project_path, "new-session", after);
        clear_cache_under(temp.path());

        // Point .claude.json's lastSessionId at the OLDER (pre-since) session
        // — this is the shadowing case the plan calls out.
        let claude_json = project_dir.join(".claude.json");
        std::fs::write(
            &claude_json,
            serde_json::json!({ "lastSessionId": "old-session" }).to_string(),
        )
        .unwrap();

        // Without `since` → shortcut wins, returns old-session as-is.
        let no_filter = get_latest_session_id(&config_dir, &project_path, None).unwrap();
        assert_eq!(
            no_filter.session_id, "old-session",
            "without `since`, .claude.json shortcut should win"
        );

        // With `since` past old-session's mtime → shortcut falls through,
        // mtime fallback returns new-session.
        let filtered = get_latest_session_id(&config_dir, &project_path, Some(since)).unwrap();
        assert_eq!(
            filtered.session_id, "new-session",
            ".claude.json shortcut must NOT shadow a fresher session when stale"
        );
    }

    /// Regression: a hook spawn at `t = T.345` (millis) and a Claude write at
    /// `t = T.789` BOTH truncate to the same wall-clock second `T`. With
    /// second-precision timestamps, the strict `parsed > since` filter would
    /// drop the legitimate fresh session. With millisecond-precision
    /// timestamps the filter accepts it.
    ///
    /// Verifies the formatter at `list_sessions` emits `%.3fZ` so that the
    /// JSONL mtime, parsed back, retains enough precision to win the strict
    /// `>` comparison against `Date.now()`-derived spawn timestamps.
    #[test]
    fn get_latest_session_id_clock_skew_boundary() {
        let temp = tempfile::tempdir().unwrap();
        let config_dir = temp.path().to_path_buf();
        let project_dir = temp.path().join("fake_project");
        std::fs::create_dir_all(&project_dir).unwrap();
        let project_path = project_dir.to_string_lossy().to_string();

        // Spawn at .345s, JSONL mtime at .789s of the same wall-clock second.
        let spawn =
            chrono::DateTime::<chrono::Utc>::from_timestamp_millis(1_700_000_000_345).unwrap();
        let mtime =
            chrono::DateTime::<chrono::Utc>::from_timestamp_millis(1_700_000_000_789).unwrap();

        let _ = write_session_with_mtime(&config_dir, &project_path, "fresh-session", mtime);
        clear_cache_under(temp.path());

        let result = get_latest_session_id(&config_dir, &project_path, Some(spawn));
        assert!(
            result.is_some(),
            "session whose mtime is in the same second as `since` (789ms vs 345ms) \
             must NOT be dropped — that's the common hook-spawn case"
        );
        assert_eq!(result.unwrap().session_id, "fresh-session");
    }

    // ── Machine-authored `user` records ──────────────────────────────────
    //
    // These are the records a TEXT-only filter cannot catch: a slash-command
    // expansion or a post-`/compact` continuation is indistinguishable from a
    // long pasted prompt except by these flags, and the flags do not survive
    // into `TranscriptMessage`.

    fn user_record(extra: serde_json::Value) -> serde_json::Value {
        let mut v = serde_json::json!({
            "type": "user",
            "uuid": "u1",
            "timestamp": "2026-08-26T14:03:11.000Z",
            "message": { "role": "user", "content": "hello" }
        });
        if let (Some(obj), Some(add)) = (v.as_object_mut(), extra.as_object()) {
            for (k, val) in add {
                obj.insert(k.clone(), val.clone());
            }
        }
        v
    }

    #[test]
    fn a_plain_user_record_is_operator_authored() {
        assert!(!is_machine_authored_user_record(&user_record(
            serde_json::json!({})
        )));
    }

    #[test]
    fn explicit_false_flags_are_operator_authored() {
        assert!(!is_machine_authored_user_record(&user_record(
            serde_json::json!({"isMeta": false, "isCompactSummary": false, "isSidechain": false})
        )));
    }

    #[test]
    fn is_meta_marks_a_slash_command_expansion() {
        assert!(is_machine_authored_user_record(&user_record(
            serde_json::json!({"isMeta": true})
        )));
    }

    #[test]
    fn is_compact_summary_marks_a_continuation() {
        assert!(is_machine_authored_user_record(&user_record(
            serde_json::json!({"isCompactSummary": true})
        )));
    }

    #[test]
    fn is_sidechain_marks_a_subagent_turn() {
        assert!(is_machine_authored_user_record(&user_record(
            serde_json::json!({"isSidechain": true})
        )));
    }

    #[test]
    fn a_non_bool_flag_does_not_count_as_machine_authored() {
        // Defensive: a string "true" is not the flag, and must not be read as
        // one — dropping a real prompt is the worse failure of the two.
        assert!(!is_machine_authored_user_record(&user_record(
            serde_json::json!({"isMeta": "true"})
        )));
    }

    #[test]
    fn read_user_prompts_keeps_operator_turns_and_drops_machine_ones() {
        let temp = tempfile::tempdir().unwrap();
        let config_dir = temp.path().join("cfg");
        let project_path = r"D:\some\project";
        let dir = config_dir
            .join("projects")
            .join(encode_project_path(project_path));
        fs::create_dir_all(&dir).unwrap();
        let lines = [
            r#"{"type":"user","uuid":"a","timestamp":"t1","message":{"role":"user","content":"real prompt"}}"#,
            r##"{"type":"user","uuid":"b","timestamp":"t2","isMeta":true,"message":{"role":"user","content":"# Skill body ..."}}"##,
            r#"{"type":"user","uuid":"c","timestamp":"t3","isCompactSummary":true,"message":{"role":"user","content":"This session is being continued..."}}"#,
            r#"{"type":"assistant","uuid":"d","timestamp":"t4","message":{"role":"assistant","content":[{"type":"text","text":"an answer"}]}}"#,
            r#"{"type":"user","uuid":"e","timestamp":"t5","message":{"role":"user","content":[{"type":"tool_result","content":"output"}]}}"#,
            r#"{"type":"user","uuid":"f","timestamp":"t6","message":{"role":"user","content":"second prompt"}}"#,
        ];
        fs::write(
            dir.join("sess.jsonl"),
            lines.join(
                "
",
            ),
        )
        .unwrap();

        let out = read_user_prompts(&config_dir, project_path, "sess", None).unwrap();
        assert!(!out.unchanged);
        let ids: Vec<&str> = out.prompts.iter().map(|p| p.uuid.as_str()).collect();
        assert_eq!(
            ids,
            vec!["a", "f"],
            "only operator-authored user turns with text survive"
        );
        assert_eq!(out.prompts[0].text, "real prompt");
    }

    #[test]
    fn read_user_prompts_short_circuits_on_unchanged_mtime() {
        let temp = tempfile::tempdir().unwrap();
        let config_dir = temp.path().join("cfg");
        let project_path = r"D:\some\project";
        let dir = config_dir
            .join("projects")
            .join(encode_project_path(project_path));
        fs::create_dir_all(&dir).unwrap();
        fs::write(
            dir.join("sess.jsonl"),
            r#"{"type":"user","uuid":"a","timestamp":"t1","message":{"role":"user","content":"hi"}}"#,
        )
        .unwrap();

        let first = read_user_prompts(&config_dir, project_path, "sess", None).unwrap();
        assert_eq!(first.prompts.len(), 1);

        let second =
            read_user_prompts(&config_dir, project_path, "sess", Some(first.mtime_ms)).unwrap();
        assert!(second.unchanged, "same mtime must skip the parse");
        assert!(
            second.prompts.is_empty(),
            "an unchanged read carries no body"
        );
    }

    #[test]
    fn read_user_prompts_errors_when_the_transcript_is_absent() {
        let temp = tempfile::tempdir().unwrap();
        // Absence must be an Err the caller reports as unavailable, never an
        // empty prompt list — "no prompts" and "no transcript" differ.
        assert!(read_user_prompts(temp.path(), r"D:\nope", "missing", None).is_err());
    }
}
