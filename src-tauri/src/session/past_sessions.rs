//! Merged "previous sessions" model — the DISPLAY-only listing that surfaces
//! the real `--resume` name for every session the runner has seen (plan
//! `previous-sessions-listing`, phases P1–P3).
//!
//! [`PastSession`] is keyed on `claude_session_id` and merged newest-wins
//! across three sources:
//!
//! 1. **Registry** ([`SessionLifecycleStore::all_records`]) — fresh
//!    identity/layout for sessions inside the ~24 h retention window.
//! 2. **Snapshot history**
//!    ([`snapshot_history::read_all_snapshot_sessions`]) — DISPLAY-only reader
//!    that fills in ids OLDER than the registry retention (the append-only
//!    history keeps 14 days). Registry rows win over snapshot rows for the same
//!    id.
//! 3. **On-disk transcript** — the through-line `resume_name` (last `/rename`
//!    custom-title, else last `ai-title`, else auto summary, else
//!    first-message preview) plus a
//!    RE-COMPUTED `transcript_exists` / `restorable` probe. These two are never
//!    read from the snapshot (it does not persist them for pruned ids); they
//!    are re-derived from disk every call.
//!
//! This whole module is DISPLAY-only. It never drives restore — the snapshot
//! reader's invariant (restore must not read the history) is preserved.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::session::session_lifecycle_store::{SessionLifecycleStore, TerminalSessionRecord};
use crate::session::snapshot_history::{self, SnapshotSession};
use crate::terminal::transcript::{self, TranscriptFinder};

/// Single-linkage cohort gap: sessions whose `last_seen_at` are within this of
/// each other belong to the same cohort (a crash cohort renders as one group).
const COHORT_GAP_MS: i64 = 5 * 60 * 1000;

/// Which Claude account a session belongs to, derived from its `config_dir`
/// (`.claude-<x>` suffix). `wrapper` is the CLI launcher command — kept as a
/// recorded fact about the account, and NEVER used to build a resume line
/// (see [`crate::session::session_ledger::resume_command_for`]).
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PastSessionAccount {
    /// Account label (e.g. `"gmail"`), or `"unknown"` when the config dir has
    /// no `.claude-<x>` suffix.
    pub label: String,
    /// CLI wrapper command (`"clg"`/`"clh"`/…), or `"claude"` for an
    /// unrecognized/absent account.
    pub wrapper: String,
}

/// One row of the previous-sessions listing — the merged + enriched view of a
/// session across the registry, snapshot history, and on-disk transcript.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PastSession {
    /// Stable provider session id (`claude --resume <id>`).
    pub claude_session_id: String,
    /// The real `--resume` name (last `/rename` custom-title → last `ai-title`
    /// → auto summary → first-message preview → registry title →
    /// `"Session <date>"`).
    pub resume_name: String,
    /// Ready-to-run resume line, from the shared
    /// [`crate::session::session_ledger::resume_command_for`]:
    /// `cd "<dir>" && CLAUDE_CONFIG_DIR="<config>" claude --resume <id>`.
    /// `None` when the account is UNKNOWN (no recorded `config_dir` and no
    /// unique transcript holder) or there is no working dir — omitted rather
    /// than guessed.
    pub resume_command: Option<String>,
    /// The account a ONE-CLICK resume (a typed `--resume` in a new tab) runs
    /// under — the same resolved account as [`Self::resume_command`].
    /// `known: false` means the account is unknown and the UI must not resume
    /// under the default one.
    pub resume_account: crate::session::session_ledger::ResumeAccount,
    /// Account derived from `config_dir`.
    pub account: PastSessionAccount,
    /// Grid page the session's tile belonged to.
    pub page_id: String,
    /// Grid zone index (-1 = unassigned).
    pub zone_index: i32,
    /// `"open"` | `"closed"` — the registry record's terminal-hosting
    /// lifecycle (`TerminalSessionRecord::state`): NOT the work axis
    /// (`finished` / `finished_at`, which can be set on an `open` row) and NOT
    /// liveness — use `GET /restart-readiness` for a live census.
    pub state: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub close_reason: Option<String>,
    /// Runner terminal id that hosted the session (registry rows only).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub terminal_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub config_dir: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub working_dir: Option<String>,
    /// The directory a resume opens in — THE resume-dir rule
    /// ([`crate::session::session_ledger::resume_dir_of`]: the launch dir,
    /// else its worktree root), the same dir [`Self::resume_command`] `cd`s
    /// into. `None` when neither is known. Always serialized (`null`), so the
    /// one-click Resume reads the same dir the copy line uses.
    pub resume_dir: Option<String>,
    /// AI-CLI provider (`"claude"`, `"gemini"`).
    pub provider: String,
    /// Unix millis of the most recent liveness/touch (snapshot rows use
    /// `opened_at` as a proxy — they carry no `last_seen_at`).
    pub last_seen_at: i64,
    /// Unix millis the session was first opened.
    pub opened_at: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub closed_at: Option<i64>,
    /// Unix millis a provider hook confirmed a real session started (registry
    /// rows only; snapshot rows carry only the derived `confirmed` bool).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub confirmed_at: Option<i64>,
    /// Whether a provider hook confirmed a real session started here.
    pub confirmed: bool,
    /// Whether a transcript for this id exists on disk NOW — re-probed every
    /// call (never read from the snapshot).
    pub transcript_exists: bool,
    /// Whether this id is `--resume`-able NOW (`confirmed` AND
    /// `transcript_exists`) — re-computed from disk.
    pub restorable: bool,
    /// The RENDERED restore verdict for this row — see
    /// [`crate::session::session_lifecycle_store::describe_restore_status`].
    /// `"resumed"` | `"terminal-only"` | `"failed"` |
    /// `"pending (not yet confirmed)"` | `"failed (verification timed out)"` |
    /// `"not-restored"`.
    ///
    /// Projected here rather than left to the reader because the raw
    /// `restore_tier` is deliberately PESSIMISTIC: `mark_restore_pending`
    /// stamps `failed` the instant a resume is attempted, so any consumer
    /// reading the tier directly reports a terminal failure for a restore that
    /// is merely still in flight. `restore-health` already projects the same
    /// verdict from the same helper; this row carried neither field, so the
    /// previous-sessions panel could not tell an unfinished restore from a
    /// failed one at all.
    ///
    /// Snapshot-sourced rows carry no restore evidence (the snapshot schema has
    /// no tier/pending fields), so they render `"not-restored"` — "no restore
    /// was ever recorded", which is exactly what is known about them.
    pub restore_status: String,
    /// Synthetic id grouping sessions that share a dense `last_seen_at` band
    /// (single-linkage at [`COHORT_GAP_MS`]); the band's earliest timestamp.
    pub cohort_id: i64,
    /// Whether the operator marked this session's WORK finished.
    ///
    /// **Orthogonal to `state` and to `restorable`.** A `finished` session can
    /// still be `open`, and a `closed` one is usually NOT finished (it crashed,
    /// or the PTY exited mid-task). The Previous-sessions view hides finished
    /// rows by default and must not conflate the two axes — `state` answers
    /// *was it running*, this answers *is there anything left to do*.
    ///
    /// Snapshot-sourced rows carry no marker (the snapshot schema predates it),
    /// so they render `false` — "no finish was ever recorded", which is exactly
    /// what is known about them, and is the same posture `restore_status` takes
    /// for the same reason.
    pub finished: bool,
    /// Unix millis the session was marked finished (registry rows only).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub finished_at: Option<i64>,
    /// Free-text why, when one was given. Searchable in the panel.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub finish_reason: Option<String>,
}

impl PastSession {
    /// A "shell" is a phantom terminal that never ran a provider: no transcript
    /// on disk AND never confirmed. These are filtered out by default (see
    /// [`PastSessionsOpts::include_shells`]). A real-but-pruned session (whose
    /// transcript aged out) stays `confirmed` and is NOT treated as a shell.
    fn is_shell(&self) -> bool {
        !self.transcript_exists && !self.confirmed
    }
}

/// Options for [`build_past_sessions`]. All filters are optional; `None` /
/// default means "no filter".
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PastSessionsOpts {
    /// Keep only sessions whose `last_seen_at >= since_ms`.
    pub since_ms: Option<i64>,
    /// Keep only sessions on this grid page.
    pub page_id: Option<String>,
    /// Keep only sessions under this account label.
    pub account: Option<String>,
    /// Include phantom shell sessions (no transcript, never confirmed).
    /// Default `false` — they are noise in a "previous sessions" list.
    #[serde(default)]
    pub include_shells: bool,
    /// Cap the returned list (after sorting newest-first).
    pub limit: Option<usize>,
}

/// Map a `config_dir` to its account label + CLI wrapper. The mapping mirrors
/// the fleet's account roster (`gmail→clg`, `hotmail→clh`, `paktis→clp`,
/// `qontinui→clq`, `tiohorst→clt`); an unrecognized `.claude-<x>` keeps `<x>`
/// as the label with the generic `claude` wrapper, and a config dir with no
/// `.claude-<x>` suffix (or none at all) is `unknown`/`claude`.
pub(crate) fn account_from_config_dir(config_dir: Option<&str>) -> PastSessionAccount {
    // The mapping itself lives in the LIB crate
    // (`session_archive::discovery::account_label_for`) because the session
    // archive's identity key is `(claude_session_id, account_label)` and
    // `qontinui-pr session-archive-backfill` — a separate crate root — has to
    // produce byte-identical labels or every backfilled row forks away from the
    // one this registry names. One mapping, two callers.
    let (label, wrapper) =
        qontinui_runner_lib::session_archive::discovery::account_label_for(config_dir);
    PastSessionAccount { label, wrapper }
}

/// Locate the on-disk transcript for a session, if any.
///
/// Fast path: the exact encoded path under the RECORDED `config_dir` (the
/// account the session runs on). Otherwise the newest `<session_id>.jsonl`
/// under any Claude config dir on this machine — newest, not first-found, since
/// a migrated session leaves a frozen copy at the same encoded path in its old
/// account. That sweep needs no `working_dir`, so a session without one is
/// still found.
pub(crate) fn resolve_transcript_path(
    config_dir: Option<&str>,
    working_dir: Option<&str>,
    session_id: &str,
) -> Option<PathBuf> {
    recorded_transcript_path(config_dir, working_dir, session_id).or_else(|| {
        transcript::find_transcript_by_session_id(config_dir.map(Path::new), session_id)
    })
}

/// The fast path of [`resolve_transcript_path`]: the transcript at the exact
/// path the record names, when it is there.
fn recorded_transcript_path(
    config_dir: Option<&str>,
    working_dir: Option<&str>,
    session_id: &str,
) -> Option<PathBuf> {
    let path =
        transcript::session_transcript_path(Path::new(config_dir?), working_dir?, session_id);
    path.exists().then_some(path)
}

/// The config dir a past session resumes under —
/// [`crate::session::session_ledger::resolve_config_dir`] fed with the config
/// dirs whose transcript for the session exists. `config_dirs` is every one
/// `finder` knows; they are looked at only when the record carries no
/// `config_dir` of its own.
pub(crate) fn resume_config_dir(
    recorded: Option<&str>,
    working_dir: Option<&str>,
    session_id: &str,
    finder: &TranscriptFinder,
) -> Option<String> {
    let has_recorded = crate::session::session_ledger::has_usable_recorded_config_dir(recorded);
    let holders: Option<Vec<PathBuf>> = if has_recorded {
        None
    } else {
        working_dir.filter(|wd| !wd.trim().is_empty()).map(|wd| {
            finder
                .config_dirs()
                .iter()
                .filter(|dir| transcript::session_transcript_path(dir, wd, session_id).exists())
                .cloned()
                .collect()
        })
    };
    crate::session::session_ledger::resolve_config_dir(recorded, holders.as_deref())
}

/// THE resume line for one session, derived exactly as [`build_enriched`]
/// derives Previous sessions' — the resolved account
/// ([`resume_config_dir`]), the resume directory
/// ([`crate::session::session_ledger::resume_dir_of`] over the launch dir and
/// its worktree root), and
/// [`crate::session::session_ledger::resume_command_for`]. `None` whenever
/// that builder yields no line (an unknown account, an unsafe token, or a
/// `provider` whose conversation does not come back by id).
pub(crate) fn resume_command_for_record(
    provider: &str,
    config_dir: Option<&str>,
    working_dir: Option<&str>,
    session_id: &str,
) -> Option<String> {
    let finder = TranscriptFinder::on_this_machine();
    let resolved_config_dir = resume_config_dir(config_dir, working_dir, session_id, &finder);
    let worktree = working_dir
        .and_then(crate::session::session_ledger::worktree_root_of)
        .map(|p| p.to_string_lossy().replace('\\', "/"));
    crate::session::session_ledger::resume_command_for(
        provider,
        crate::session::session_ledger::resume_dir_of(working_dir, worktree.as_deref()),
        resolved_config_dir.as_deref(),
        session_id,
    )
}

/// Format a unix-millis timestamp into a short human date for the `"Session
/// <date>"` fallback name.
fn short_date(ts_ms: i64) -> String {
    chrono::DateTime::from_timestamp_millis(ts_ms)
        .map(|dt| dt.format("%b %-d, %H:%M").to_string())
        .unwrap_or_else(|| "unknown".to_string())
}

/// Shared enrichment: build a [`PastSession`] from the identity/layout tuple
/// common to both sources, probing the transcript on disk for the resume name
/// and restorability. `cohort_id` is left `0` here and assigned by
/// [`list_sources`].
#[allow(clippy::too_many_arguments)]
fn build_enriched(
    claude_session_id: String,
    config_dir: Option<String>,
    working_dir: Option<String>,
    page_id: String,
    zone_index: i32,
    state: String,
    close_reason: Option<String>,
    terminal_id: Option<String>,
    provider: String,
    last_seen_at: i64,
    opened_at: i64,
    closed_at: Option<i64>,
    confirmed_at: Option<i64>,
    confirmed: bool,
    title: Option<String>,
    restore_tier: Option<&str>,
    restore_pending_at: Option<i64>,
    // `Some((finished_at_ms, reason))` when the operator marked this session's
    // WORK finished; `None` when they did not — and `None` is also what every
    // SNAPSHOT-sourced row passes, because the snapshot schema predates the
    // marker and therefore knows nothing about it.
    //
    // Grouped into one parameter rather than appended as three more
    // positionals: this builder already takes 18, and three same-shaped
    // `Option`s in a row is exactly where a transposed argument stops being a
    // type error.
    finish: Option<(i64, Option<String>)>,
    finder: &TranscriptFinder,
) -> PastSession {
    // [`resolve_transcript_path`], answered from the listing's one `finder`.
    let transcript_path = recorded_transcript_path(
        config_dir.as_deref(),
        working_dir.as_deref(),
        &claude_session_id,
    )
    .or_else(|| finder.newest_copy(config_dir.as_deref().map(Path::new), &claude_session_id));
    let transcript_exists = transcript_path.is_some();
    let restorable = confirmed && transcript_exists;

    let account = account_from_config_dir(config_dir.as_deref());
    let resolved_config_dir = resume_config_dir(
        config_dir.as_deref(),
        working_dir.as_deref(),
        &claude_session_id,
        finder,
    );
    let worktree = working_dir
        .as_deref()
        .and_then(crate::session::session_ledger::worktree_root_of)
        .map(|p| p.to_string_lossy().replace('\\', "/"));
    let resume_dir =
        crate::session::session_ledger::resume_dir_of(working_dir.as_deref(), worktree.as_deref())
            .map(str::to_string);
    let resume_command = crate::session::session_ledger::resume_command_for(
        &provider,
        resume_dir.as_deref(),
        resolved_config_dir.as_deref(),
        &claude_session_id,
    );
    let resume_account =
        crate::session::session_ledger::resume_account_for(resolved_config_dir.as_deref());

    // resume name: on-disk resume/preview name → registry title → date default.
    let resume_name = transcript_path
        .as_deref()
        .and_then(transcript::resume_or_preview_name_from_path)
        .or_else(|| title.clone().filter(|t| !t.trim().is_empty()))
        .unwrap_or_else(|| format!("Session {}", short_date(last_seen_at)));

    PastSession {
        claude_session_id,
        resume_name,
        resume_command,
        resume_account,
        account,
        page_id,
        zone_index,
        state,
        close_reason,
        terminal_id,
        config_dir,
        working_dir,
        resume_dir,
        provider,
        last_seen_at,
        opened_at,
        closed_at,
        confirmed_at,
        confirmed,
        transcript_exists,
        restorable,
        restore_status: crate::session::session_lifecycle_store::describe_restore_status(
            restore_tier,
            restore_pending_at,
            chrono::Utc::now().timestamp_millis(),
        ),
        cohort_id: 0,
        finished: finish.is_some(),
        finished_at: finish.as_ref().map(|(at, _)| *at),
        finish_reason: finish.and_then(|(_, r)| r),
    }
}

fn past_from_record(rec: &TerminalSessionRecord, finder: &TranscriptFinder) -> PastSession {
    let confirmed = rec.confirmed_at.is_some();
    build_enriched(
        rec.claude_session_id.clone(),
        rec.config_dir.clone(),
        rec.working_dir.clone(),
        rec.page_id.clone(),
        rec.zone_index,
        rec.state.clone(),
        rec.close_reason.clone(),
        // Blank = unbound (a row held for an account choice): no terminal.
        Some(rec.terminal_id.clone()).filter(|t| !t.trim().is_empty()),
        rec.provider.clone(),
        rec.last_seen_at,
        rec.opened_at,
        rec.closed_at,
        rec.confirmed_at,
        confirmed,
        rec.title.clone(),
        rec.restore_tier.as_deref(),
        rec.restore_pending_at,
        rec.finished_at.map(|at| (at, rec.finish_reason.clone())),
        finder,
    )
}

fn past_from_snapshot(s: &SnapshotSession, finder: &TranscriptFinder) -> PastSession {
    build_enriched(
        s.claude_session_id.clone(),
        s.config_dir.clone(),
        s.working_dir.clone(),
        s.page_id.clone(),
        s.zone_index,
        s.state.clone(),
        s.close_reason.clone(),
        None, // snapshot carries no terminal_id
        s.provider.clone(),
        s.opened_at, // snapshot carries no last_seen_at — opened_at is the proxy
        s.opened_at,
        None, // no closed_at on the snapshot
        None, // no confirmed_at on the snapshot (only the derived bool below)
        s.confirmed,
        s.title.clone(),
        // The snapshot schema carries no restore evidence — "not-restored",
        // never a guessed tier.
        None,
        None,
        // The finish marker as of the snapshot (unfinished-resume phase 2).
        // Lines written before the field existed deserialize to `None`, which
        // renders `finished: false` — "no finish was recorded" — the honest
        // statement for them.
        s.finished_at.map(|at| (at, s.finish_reason.clone())),
        finder,
    )
}

/// What one session is listed from, before anything is read from disk for it:
/// its registry row, or the newest snapshot naming an id the registry has
/// pruned.
enum Source {
    Registry(Box<TerminalSessionRecord>),
    Snapshot(Box<SnapshotSession>),
}

impl Source {
    fn id(&self) -> &str {
        match self {
            Source::Registry(rec) => &rec.claude_session_id,
            Source::Snapshot(s) => &s.claude_session_id,
        }
    }

    /// The [`PastSession::last_seen_at`] this row gets.
    fn last_seen_at(&self) -> i64 {
        match self {
            Source::Registry(rec) => rec.last_seen_at,
            Source::Snapshot(s) => s.opened_at,
        }
    }

    fn page_id(&self) -> &str {
        match self {
            Source::Registry(rec) => &rec.page_id,
            Source::Snapshot(s) => &s.page_id,
        }
    }

    fn config_dir(&self) -> Option<&str> {
        match self {
            Source::Registry(rec) => rec.config_dir.as_deref(),
            Source::Snapshot(s) => s.config_dir.as_deref(),
        }
    }

    /// The disk half: find the transcript, read its name, resolve the account.
    fn enrich(&self, finder: &TranscriptFinder) -> PastSession {
        match self {
            Source::Registry(rec) => past_from_record(rec, finder),
            Source::Snapshot(s) => past_from_snapshot(s, finder),
        }
    }

    /// The filters that need no disk read.
    fn passes(&self, opts: &PastSessionsOpts) -> bool {
        opts.since_ms
            .is_none_or(|since| self.last_seen_at() >= since)
            && opts.page_id.as_deref().is_none_or(|p| self.page_id() == p)
            && opts
                .account
                .as_deref()
                .is_none_or(|a| account_from_config_dir(self.config_dir()).label == a)
    }
}

/// Cohort id per `last_seen_at`, by single-linkage clustering: in time order, a
/// gap of more than [`COHORT_GAP_MS`] to the previous session starts a new
/// cohort, and a cohort's id is its earliest timestamp.
fn cohort_ids(last_seen: impl IntoIterator<Item = i64>) -> HashMap<i64, i64> {
    let mut times: Vec<i64> = last_seen.into_iter().collect();
    times.sort_unstable();
    let mut cohort: Option<(i64, i64)> = None; // (its id, its newest time so far)
    times
        .into_iter()
        .map(|at| {
            let id = match cohort {
                Some((id, prev)) if at - prev <= COHORT_GAP_MS => id,
                _ => at,
            };
            cohort = Some((id, at));
            (at, id)
        })
        .collect()
}

/// Build the merged, enriched, filtered previous-sessions listing (newest
/// first). See [`list_sources`] for the order the work is done in.
pub fn build_past_sessions(
    store: &SessionLifecycleStore,
    snapshot_path: &Path,
    opts: &PastSessionsOpts,
) -> Vec<PastSession> {
    let finder = TranscriptFinder::on_this_machine();
    list_sources(
        snapshot_history::read_all_snapshot_sessions(snapshot_path),
        store.all_records(),
        opts,
        |source| source.enrich(&finder),
    )
}

/// The listing over both sources, reading the disk (`enrich`) only for the rows
/// it returns, plus the shells it has to look at to leave them out:
///
/// 1. **Merge** by id. A registry row wins over a snapshot row (the registry is
///    fresher for recent sessions; the snapshot fills in ids older than its
///    retention).
/// 2. **Cohorts**, across the FULL merged set, so a crash cohort groups the same
///    whichever `since_ms`/`page_id`/`account` filter is on.
/// 3. The filters that need no disk read, then newest first (ties by id).
/// 4. **Enrich** in that order until `limit` rows are in.
fn list_sources(
    snapshots: Vec<SnapshotSession>,
    records: Vec<TerminalSessionRecord>,
    opts: &PastSessionsOpts,
    mut enrich: impl FnMut(&Source) -> PastSession,
) -> Vec<PastSession> {
    let mut by_id: HashMap<String, Source> = HashMap::new();
    for source in snapshots
        .into_iter()
        .map(|s| Source::Snapshot(Box::new(s)))
        .chain(records.into_iter().map(|r| Source::Registry(Box::new(r))))
    {
        by_id.insert(source.id().to_string(), source);
    }
    let cohorts = cohort_ids(by_id.values().map(Source::last_seen_at));

    let mut sources: Vec<Source> = by_id.into_values().filter(|s| s.passes(opts)).collect();
    sources.sort_by(|a, b| {
        b.last_seen_at()
            .cmp(&a.last_seen_at())
            .then_with(|| a.id().cmp(b.id()))
    });
    sources
        .iter()
        .map(|source| {
            let mut session = enrich(source);
            session.cohort_id = cohorts[&source.last_seen_at()];
            session
        })
        .filter(|session| opts.include_shells || !session.is_shell())
        .take(opts.limit.unwrap_or(usize::MAX))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn account_mapping_covers_roster_and_fallbacks() {
        assert_eq!(
            account_from_config_dir(Some("C:/claude/.claude-gmail")).wrapper,
            "clg"
        );
        assert_eq!(
            account_from_config_dir(Some("C:/claude/.claude-tiohorst")).label,
            "tiohorst"
        );
        // Unknown suffix keeps its label but the generic wrapper.
        let other = account_from_config_dir(Some("C:/claude/.claude-weird"));
        assert_eq!(other.label, "weird");
        assert_eq!(other.wrapper, "claude");
        // No `.claude-<x>` suffix → unknown/claude.
        let none = account_from_config_dir(Some("C:/claude/.claude"));
        assert_eq!(none.label, "unknown");
        assert_eq!(account_from_config_dir(None).label, "unknown");
    }

    #[test]
    fn resume_command_names_the_config_dir_not_the_wrapper() {
        let ps = build_enriched(
            "sess-1".to_string(),
            Some("C:/claude/.claude-hotmail".to_string()),
            Some("D:/repo".to_string()),
            "default".to_string(),
            0,
            "closed".to_string(),
            None,
            None,
            "claude".to_string(),
            1_000,
            1_000,
            None,
            None,
            false,
            Some("Fix build".to_string()),
            None,
            None,
            None,
            &TranscriptFinder::on_this_machine(),
        );
        assert_eq!(
            ps.resume_command.as_deref(),
            Some("cd \"D:/repo\" && CLAUDE_CONFIG_DIR=\"C:/claude/.claude-hotmail\" claude --resume sess-1")
        );
        assert_eq!(
            ps.resume_account,
            crate::session::session_ledger::ResumeAccount {
                known: true,
                config_dir: Some("C:/claude/.claude-hotmail".to_string()),
            },
            "the one-click resume runs under the same account as the copy line"
        );
        assert_eq!(
            ps.resume_dir.as_deref(),
            Some("D:/repo"),
            "the one-click Resume opens in the dir the copy line cds into"
        );
        assert_eq!(ps.account.label, "hotmail");
        assert_eq!(ps.account.wrapper, "clh", "the wrapper is still recorded");
        // No transcript on disk → not restorable, title used as the name.
        assert!(!ps.transcript_exists);
        assert!(!ps.restorable);
        assert_eq!(ps.resume_name, "Fix build");
    }

    /// No recorded `config_dir` and no transcript anywhere ⇒ the account is
    /// unknown, so there is NO resume line — never a bare `claude --resume`
    /// that would run under the default account.
    #[test]
    fn resume_command_is_omitted_when_the_account_is_unknown() {
        let ps = build_enriched(
            "sess-unknown-acct".to_string(),
            None,
            Some("/no/such/project/for/this/test".to_string()),
            "default".to_string(),
            0,
            "closed".to_string(),
            None,
            None,
            "claude".to_string(),
            1_000,
            1_000,
            None,
            None,
            false,
            None,
            None,
            None,
            None,
            &TranscriptFinder::on_this_machine(),
        );
        assert_eq!(ps.resume_command, None);
        assert!(
            !ps.resume_account.known,
            "an unknown account is never resumed under the default"
        );
    }

    /// The raw `restore_tier` is stamped `failed` the moment a resume is
    /// ATTEMPTED, so a row rendering the tier verbatim tells the operator a
    /// restore failed while it is still in flight. The projected verdict is the
    /// honest one, and it is what the previous-sessions panel renders.
    #[test]
    fn restore_status_projects_the_pending_verdict_not_the_pessimistic_tier() {
        use crate::session::session_lifecycle_store::RESTORE_TIER_FAILED;
        let enriched = |tier: Option<&str>, pending: Option<i64>| {
            build_enriched(
                "sess-1".to_string(),
                None,
                None,
                "default".to_string(),
                0,
                "open".to_string(),
                None,
                None,
                "claude".to_string(),
                1_000,
                1_000,
                None,
                None,
                false,
                None,
                tier,
                pending,
                None,
                &TranscriptFinder::on_this_machine(),
            )
            .restore_status
        };
        // Attempt recorded, landing unproven — NOT a failure verdict. The
        // marker has to be FRESH: `describe_restore_status` ages one out after
        // `RESTORE_PENDING_TTL_MS`.
        assert_eq!(
            enriched(
                Some(RESTORE_TIER_FAILED),
                Some(chrono::Utc::now().timestamp_millis())
            ),
            "pending (not yet confirmed)"
        );
        // Marker cleared without an upgrade — the attempt really is over.
        assert_eq!(enriched(Some(RESTORE_TIER_FAILED), None), "failed");
        // Never restored is not a failed restore.
        assert_eq!(enriched(None, None), "not-restored");
    }

    #[test]
    fn cohort_grouping_splits_on_gap() {
        // Two tight bands separated by a > 5 min gap.
        let base = 1_700_000_000_000i64;
        let second = base + 10 * 60_000;
        let ids = cohort_ids([second + 30_000, base, second, base + 60_000, base]);
        assert_eq!(
            ids,
            HashMap::from([
                (base, base),
                (base + 60_000, base),     // within gap -> same cohort
                (second, second),          // beyond gap -> new cohort
                (second + 30_000, second), // ...which the next one joins
            ])
        );
        // Single linkage: a chain of small gaps is one cohort however long.
        let chain = cohort_ids((0..10).map(|i| base + i * COHORT_GAP_MS));
        assert!(chain.values().all(|id| *id == base), "{chain:?}");
        assert!(cohort_ids([]).is_empty());
    }

    fn snapshot_row(id: &str, opened_at: i64, page: &str, account: &str) -> SnapshotSession {
        serde_json::from_value(serde_json::json!({
            "claudeSessionId": id, "provider": "claude", "pageId": page, "zoneIndex": 0,
            "configDir": format!("/none/.claude-{account}"), "state": "closed",
            "confirmed": true, "openedAt": opened_at,
        }))
        .unwrap()
    }

    fn registry_row(id: &str, seen: i64, page: &str, account: &str) -> TerminalSessionRecord {
        serde_json::from_value(serde_json::json!({
            "claudeSessionId": id, "provider": "claude", "pageId": page, "zoneIndex": 0,
            "configDir": format!("/none/.claude-{account}"), "terminalId": "t", "state": "open",
            "confirmedAt": 1, "openedAt": 1, "lastSeenAt": seen,
        }))
        .unwrap()
    }

    /// A row without a disk read; ids starting with `shell` are phantoms.
    fn enriched(source: &Source) -> PastSession {
        let mut session = source.enrich(&TranscriptFinder::over(Vec::new()));
        session.confirmed = !source.id().starts_with("shell");
        session
    }

    fn ids(sessions: &[PastSession]) -> Vec<&str> {
        sessions
            .iter()
            .map(|s| s.claude_session_id.as_str())
            .collect()
    }

    /// What `list_sources` must equal: the listing as it was before the disk
    /// reads moved to the end. Every row is enriched, then grouped, filtered,
    /// ordered and cut.
    fn enrich_everything_first(
        snapshots: &[SnapshotSession],
        records: &[TerminalSessionRecord],
        opts: &PastSessionsOpts,
    ) -> Vec<PastSession> {
        let mut by_id: HashMap<String, PastSession> = HashMap::new();
        for source in snapshots
            .iter()
            .map(|s| Source::Snapshot(Box::new(s.clone())))
            .chain(
                records
                    .iter()
                    .map(|r| Source::Registry(Box::new(r.clone()))),
            )
        {
            by_id.insert(source.id().to_string(), enriched(&source));
        }
        let mut out: Vec<PastSession> = by_id.into_values().collect();
        out.sort_by_key(|s| s.last_seen_at);
        let (mut start, mut prev) = (0, None);
        for s in out.iter_mut() {
            if prev.is_none_or(|p| s.last_seen_at - p > COHORT_GAP_MS) {
                start = s.last_seen_at;
            }
            s.cohort_id = start;
            prev = Some(s.last_seen_at);
        }
        out.retain(|s| {
            (opts.include_shells || !s.is_shell())
                && opts.since_ms.is_none_or(|since| s.last_seen_at >= since)
                && opts.page_id.as_ref().is_none_or(|p| &s.page_id == p)
                && opts.account.as_ref().is_none_or(|a| &s.account.label == a)
        });
        out.sort_by(|a, b| {
            (b.last_seen_at, &a.claude_session_id).cmp(&(a.last_seen_at, &b.claude_session_id))
        });
        out.truncate(opts.limit.unwrap_or(usize::MAX));
        out
    }

    /// Reading the disk last changes what the listing costs, never what it says.
    #[test]
    fn the_listing_equals_enriching_every_row_first() {
        const MIN: i64 = 60_000;
        let pages = ["default", "two"];
        let accounts = ["gmail", "hera"];
        // Ids 0..24 come from snapshots and 16..40 from the registry, so eight
        // are in both; times repeat, and jump past the cohort gap now and then.
        let at = |i: i64| 1_000 * MIN + (i / 2) * 2 * MIN + (i / 7) * 9 * MIN;
        let name = |i: i64| match i % 5 {
            0 => format!("shell-{i:02}"),
            _ => format!("session-{i:02}"),
        };
        let pick = |of: [&'static str; 2], i: i64| of[usize::try_from(i % 2).unwrap()];
        let snapshots: Vec<_> = (0..24)
            .map(|i| snapshot_row(&name(i), at(i), pick(pages, i), pick(accounts, i / 3)))
            .collect();
        let records: Vec<_> = (16..40)
            .map(|i| registry_row(&name(i), at(i) + MIN, pick(pages, i), pick(accounts, i / 3)))
            .collect();

        let mut compared = 0;
        for include_shells in [false, true] {
            for since_ms in [None, Some(at(12)), Some(at(99))] {
                for page_id in [None, Some("two".to_string())] {
                    for account in [None, Some("hera".to_string())] {
                        for limit in [None, Some(0), Some(1), Some(5), Some(500)] {
                            let opts = PastSessionsOpts {
                                since_ms,
                                page_id: page_id.clone(),
                                account: account.clone(),
                                include_shells,
                                limit,
                            };
                            let want = enrich_everything_first(&snapshots, &records, &opts);
                            let got =
                                list_sources(snapshots.clone(), records.clone(), &opts, enriched);
                            let json = |rows: &[PastSession]| serde_json::to_value(rows).unwrap();
                            assert_eq!(json(&got), json(&want), "{opts:?}");
                            compared += want.len();
                        }
                    }
                }
            }
        }
        assert!(compared > 200, "only {compared} rows were compared");
    }

    /// Which copy of a session's transcript its row is read from, for each place
    /// one can be in, and which rows are phantoms.
    #[test]
    fn each_row_reads_the_transcript_the_single_lookup_finds() {
        let temp = tempfile::tempdir().unwrap();
        let home = |account: &str| temp.path().join(format!(".claude-{account}"));
        let now = std::time::SystemTime::now();
        // The transcript's own name says which copy was read.
        let put = |id: &str, account: &str, project: &str, age_secs: u64| {
            let dir = home(account).join("projects").join(project);
            std::fs::create_dir_all(&dir).unwrap();
            let path = dir.join(format!("{id}.jsonl"));
            let name = format!("{account}/{project}");
            let line = serde_json::json!({"type": "custom-title", "customTitle": name});
            std::fs::write(&path, format!("{line}\n")).unwrap();
            let file = std::fs::File::options().append(true).open(&path).unwrap();
            file.set_modified(now - std::time::Duration::from_secs(age_secs))
                .unwrap();
        };
        put("at-its-path", "gmail", "-work", 50);
        put("in-another-folder", "gmail", "-moved", 50);
        put("newest-of-two", "gmail", "-moved", 50);
        put("newest-of-two", "hera", "-moved", 5);
        put("own-path-before-a-newer-copy", "gmail", "-work", 50);
        put("own-path-before-a-newer-copy", "hera", "-work", 5);
        put("in-an-unknown-account", "away", "-moved", 5);
        put("without-an-account", "hera", "-work", 5);
        put("unconfirmed", "gmail", "-work", 5);

        // (id, account in the record, confirmed, what it is called, transcript)
        let rows = [
            ("at-its-path", "gmail", true, "gmail/-work", true),
            ("in-another-folder", "gmail", true, "gmail/-moved", true),
            ("newest-of-two", "gmail", true, "hera/-moved", true),
            (
                "own-path-before-a-newer-copy",
                "gmail",
                true,
                "gmail/-work",
                true,
            ),
            ("in-an-unknown-account", "away", true, "away/-moved", true),
            ("without-an-account", "", true, "hera/-work", true),
            ("unconfirmed", "gmail", false, "gmail/-work", true),
            ("deleted", "gmail", true, "title of deleted", false),
            ("shell", "gmail", false, "title of shell", false),
        ];
        let records: Vec<TerminalSessionRecord> = rows
            .iter()
            .enumerate()
            .map(|(i, (id, account, confirmed, _, _))| {
                serde_json::from_value(serde_json::json!({
                    "claudeSessionId": id, "provider": "claude", "pageId": "default",
                    "zoneIndex": 0, "terminalId": "t", "state": "closed", "openedAt": 1,
                    "workingDir": "/work", "title": format!("title of {id}"),
                    "configDir": (!account.is_empty()).then(|| home(account)),
                    "confirmedAt": confirmed.then_some(1),
                    "lastSeenAt": 1_000 - i64::try_from(i).unwrap(),
                }))
                .unwrap()
            })
            .collect();

        for include_shells in [false, true] {
            let opts = PastSessionsOpts {
                include_shells,
                ..Default::default()
            };
            let finder = TranscriptFinder::over(vec![home("gmail"), home("hera")]);
            let listed = list_sources(Vec::new(), records.clone(), &opts, |s| s.enrich(&finder));
            let got: Vec<_> = listed
                .iter()
                .map(|s| {
                    let id = s.claude_session_id.as_str();
                    let name = s.resume_name.as_str();
                    (id, name, s.transcript_exists, s.restorable)
                })
                .collect();
            let want: Vec<_> = rows
                .iter()
                .filter(|(_, _, confirmed, _, found)| include_shells || *confirmed || *found)
                .map(|(id, _, confirmed, name, found)| (*id, *name, *found, *confirmed && *found))
                .collect();
            assert_eq!(got, want);
        }
    }

    /// The registry is fresher than the snapshot history for an id in both.
    #[test]
    fn a_registry_row_wins_over_a_snapshot_row_of_the_same_session() {
        let rows = list_sources(
            vec![snapshot_row("s", 5, "old-page", "gmail")],
            vec![registry_row("s", 9, "new-page", "gmail")],
            &PastSessionsOpts::default(),
            enriched,
        );
        assert_eq!(ids(&rows), ["s"]);
        assert_eq!(rows[0].page_id, "new-page");
        assert_eq!(rows[0].last_seen_at, 9);
    }

    /// The cost of a listing is its disk reads, so a caller that asks for a few
    /// rows, or for one page's, must not pay for all of them.
    #[test]
    fn the_disk_is_read_only_for_the_rows_the_listing_returns() {
        let snapshots: Vec<_> = (0..200)
            .map(|i| {
                let id = if i == 198 {
                    "shell".into()
                } else {
                    format!("s{i:03}")
                };
                snapshot_row(&id, i, if i < 20 { "small" } else { "big" }, "gmail")
            })
            .collect();
        let read = |opts: PastSessionsOpts| {
            let mut read = 0;
            let rows = list_sources(snapshots.clone(), Vec::new(), &opts, |source| {
                read += 1;
                enriched(source)
            });
            (rows.len(), read)
        };
        // The newest two sessions are 199 and 197; 198 is a shell it had to look at.
        assert_eq!(
            read(PastSessionsOpts {
                limit: Some(2),
                ..Default::default()
            }),
            (2, 3)
        );
        assert_eq!(
            read(PastSessionsOpts {
                page_id: Some("small".to_string()),
                ..Default::default()
            }),
            (20, 20)
        );
        assert_eq!(read(PastSessionsOpts::default()), (199, 200));
    }

    #[test]
    fn a_snapshot_row_older_than_the_registry_keeps_its_finish_mark() {
        let snap: SnapshotSession = serde_json::from_value(serde_json::json!({
            "claudeSessionId": "s", "provider": "claude", "pageId": "default",
            "zoneIndex": 0, "state": "closed", "confirmed": true, "openedAt": 1,
            "finishedAt": 9_000, "finishReason": "dismissed",
        }))
        .unwrap();
        let finder = TranscriptFinder::on_this_machine();
        let p = past_from_snapshot(&snap, &finder);
        assert!(
            p.finished,
            "a >24h finished session must not read as unfinished"
        );
        assert_eq!(p.finished_at, Some(9_000));
        assert_eq!(p.finish_reason.as_deref(), Some("dismissed"));

        let legacy: SnapshotSession = serde_json::from_value(serde_json::json!({
            "claudeSessionId": "s", "provider": "claude", "pageId": "default",
            "zoneIndex": 0, "state": "closed", "confirmed": true, "openedAt": 1,
        }))
        .unwrap();
        assert!(!past_from_snapshot(&legacy, &finder).finished);
    }
}
