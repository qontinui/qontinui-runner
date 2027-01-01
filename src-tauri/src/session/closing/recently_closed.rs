//! The list a person finds a closed session on, to open it again: every finished
//! session whose tab is gone, with what ended it and the last thing it said.
//!
//! What this runner ends itself goes on the list at once ([`add`]). For the rest
//! every pass compares the runner's records with the list ([`fill_up`]). So a
//! session is there whoever ended it and whether or not coord knows it, also one
//! that did not survive a restart, and a line that could not be written comes
//! with the next pass.
//!
//! The window writes a line itself for a tab that somebody closes there. When
//! Claude Code had left the tab before, or runs where the window lists no
//! transcripts, that line does not say where to open the session again or what it
//! said last. The pass completes it.

use std::cmp::Reverse;
use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use qontinui_runner_lib::looping_agent::turn_ending::UnreadReason;
use qontinui_runner_lib::wedge_diagnostics::spawn_blocking_tracked;
use session_lifecycle::closing::tell::Ended;
use session_lifecycle::closing::{Ms, MINUTE};
use tauri::Manager;
use tokio::sync::Semaphore;
use tracing::warn;

use super::activity;
use super::pass::{how_it_ended, last_stop};
use super::state::{self, State};
use super::tabs::{is_open, Seen};
use super::within::within;
use super::Here;
use crate::agent_worktree::custody::TranscriptCopy;
use crate::session::closed_sessions::{ClosedBy, ClosedSessions};
use crate::session::past_sessions::{resume_command_for_record, resume_config_dir};
use crate::session::session_ledger::display_name;
use crate::session::session_lifecycle_store::{SessionLifecycleStore, TerminalSessionRecord};
use crate::session::session_org_store::{SessionOrgOp, SessionOrgStore};
use crate::session::transcript_facts::{newest_copy, TAIL_DEEP};
use crate::terminal::transcript::{find_transcript_config_dirs, TranscriptFinder};
use crate::turn_ending_shadow::{read_turn_final_text_at, DEFAULT_READ_CAP_BYTES};
use qontinui_runner_lib::cli_profile::claude::PROFILE as CLAUDE;

/// How many go on the list in one pass: the last message of each is looked up.
const PER_PASS: usize = 50;
/// How long a pass waits for that, and for the comparison before it.
const LIMIT: Duration = Duration::from_secs(20);
static LINE: Semaphore = Semaphore::const_new(2);

/// A session that is no longer there.
#[derive(Debug, Clone)]
pub(super) struct Gone {
    pub record: TerminalSessionRecord,
    /// `None`: the window has written its line already, and that says it. Only what
    /// the line lacks is added.
    pub by: Option<ClosedBy>,
    /// When it closed. For a line that is there, the time in it.
    pub at: Ms,
}

/// `None` while the runner is starting.
fn the_list(here: &Here) -> Option<Arc<SessionOrgStore>> {
    let store = here.app.try_state::<Arc<SessionOrgStore>>()?;
    Some(store.inner().clone())
}

/// The list, to name a session from it. `None`: it could not be read.
pub(super) async fn read(here: &Here) -> Option<ClosedSessions> {
    let list = the_list(here)?;
    // Blocks while somebody writes the list.
    let read = spawn_blocking_tracked(move || list.closed_sessions()).await;
    read.ok().flatten()
}

/// Put every finished session on the list that is not there and has no tab any
/// more, and complete the lines the window wrote.
pub(super) async fn fill_up(here: &Here, seen: &Seen) {
    let Some(list) = the_list(here) else {
        return;
    };
    let records = here.store.clone();
    let tabs = seen.tabs.iter();
    let tabs: HashSet<String> = tabs.map(|tab| tab.claude_session_id().into()).collect();
    let missing = within(LIMIT, &LINE, move || {
        // A list that cannot be read takes nothing either.
        let listed = list.closed_sessions()?;
        let ended = ended(&records, &tabs);
        let (last_stop, now) = (last_stop(), super::now());
        Some(state::with(|s| missing(s, ended, &listed, last_stop, now)))
    });
    match missing.await {
        Ok(missing) => add(here, missing.unwrap_or_default()).await,
        Err(why) => warn!(%why, "closing: the closed sessions were not compared with the list"),
    }
}

/// The sessions that ended. One that still has its tab (`tabs`) is not gone yet.
fn ended(records: &SessionLifecycleStore, tabs: &HashSet<String>) -> Vec<TerminalSessionRecord> {
    let ended = |record: &TerminalSessionRecord| {
        !is_open(record) && !tabs.contains(&record.claude_session_id)
    };
    // The store itself says when it cannot be read. The next pass asks again.
    records.records_where_checked(ended).unwrap_or_default()
}

/// What the list lacks of the `ended` sessions, the newest first: the line of one
/// that had finished, and the rest of a line that is there. That is looked up once:
/// what the runner does not know now it will not know on the next pass.
fn missing(
    s: &mut State,
    ended: Vec<TerminalSessionRecord>,
    listed: &ClosedSessions,
    last_stop: Option<Ms>,
    now: Ms,
) -> Vec<Gone> {
    let known: HashSet<&str> = ended.iter().map(|r| r.claude_session_id.as_str()).collect();
    s.told_the_list.retain(|id, _| known.contains(id.as_str()));
    let incomplete = listed.incomplete();
    let lacking = ended.into_iter().filter_map(|record| {
        let id = record.claude_session_id.as_str();
        let (by, at) = what_ended(s, &record, last_stop);
        if record.finished_at.is_some() && listed.lacks(id, at, now) {
            let by = Some(by);
            return Some(Gone { record, by, at });
        }
        // Claude Code may have left long before somebody closed its tab. The time
        // of the line is the one that counts.
        let at = *incomplete.get(id)?;
        let told = s.told_the_list.get(id) == Some(&at);
        (!told).then_some(Gone {
            record,
            by: None,
            at,
        })
    });
    let mut missing: Vec<Gone> = lacking.collect();
    missing.sort_by_key(|gone| Reverse(gone.at));
    missing.truncate(PER_PASS);
    missing
}

/// What ended the session, and when.
fn what_ended(s: &State, record: &TerminalSessionRecord, last_stop: Option<Ms>) -> (ClosedBy, Ms) {
    // The record is closed later than the tab, and after a restart much later.
    // A session that was seen alive since the close has been opened again.
    let ours = s.memory.closes.iter().rfind(|closed| {
        closed.claude_session_id == record.claude_session_id
            && record.last_seen_at < closed.at + MINUTE
    });
    if let Some(closed) = ours {
        return (ClosedBy::Runner, closed.at);
    }
    let by = match how_it_ended(record, s.has_seen(&record.terminal_id), last_stop) {
        Ended::ByAPerson => ClosedBy::Person,
        Ended::ByARestart => ClosedBy::Restart,
        Ended::Exited => ClosedBy::Exited,
    };
    (by, record.closed_at.unwrap_or(record.last_seen_at))
}

/// Put sessions on the list that are no longer there.
pub(super) async fn add(here: &Here, gone: Vec<Gone>) {
    if gone.is_empty() {
        return;
    }
    let Some(list) = the_list(here) else {
        return;
    };
    let told = within(LIMIT, &LINE, move || {
        tell(&list, &find_transcript_config_dirs(&CLAUDE), gone)
    });
    match told.await.and_then(|told| told) {
        Ok(closes) => state::with(|s| s.told_the_list.extend(closes)),
        Err(why) => warn!(%why, "closing: a closed session is not on the list yet"),
    }
}

/// Answers the closes the list was told about, as [`State::told_the_list`] keeps
/// them.
fn tell(
    list: &SessionOrgStore,
    accounts: &[PathBuf],
    gone: Vec<Gone>,
) -> Result<Vec<(String, Ms)>, String> {
    let closes = gone.iter();
    let closes = closes.map(|gone| (gone.record.claude_session_id.clone(), gone.at));
    let closes = closes.collect();
    list.apply(&lines(accounts, gone))?;
    Ok(closes)
}

/// One line for each. Reads the transcripts under `accounts`; a session without
/// one that can be read is still found by its name. A tab in which no session ever
/// started gets no line: it has a record as well, with an id nobody used.
fn lines(accounts: &[PathBuf], gone: Vec<Gone>) -> Vec<SessionOrgOp> {
    let ids = gone
        .iter()
        .map(|gone| gone.record.claude_session_id.clone());
    let found = activity::find(accounts, &ids.collect());
    let finder = TranscriptFinder::on_this_machine();
    let line = |Gone { record, by, at }: Gone| {
        let id = &record.claude_session_id;
        let working_dir = record.working_dir.as_deref();
        let copies = found.of(id);
        if let Err(why) = &copies {
            warn!(session = %id, %why, "closing: a closed session is listed without its last message");
        }
        let unread = copies.is_err();
        let copies = copies.ok().filter(|copies| !copies.is_empty());
        let seen = record.confirmed_at.is_some() || record.finished_at.is_some();
        let started = seen || copies.is_some() || unread;
        // The list opens a session again with Claude Code. Of another CLI's session
        // it names neither a command nor a folder: with those Claude Code would be
        // asked for a conversation that it never had.
        let claudes = record.provider == qontinui_runner_lib::cli_profile::claude::ID;
        let name = || {
            display_name(
                record.session_name.as_deref(),
                record.name_source.as_deref(),
                record.title.as_deref(),
                id,
            )
        };
        let config_dir =
            || resume_config_dir(record.config_dir.as_deref(), working_dir, id, &finder);
        started.then(|| SessionOrgOp::RecordClosed {
            session_key: id.clone(),
            // A line that is there keeps the name the person saw.
            title: by.map(|_| name()).unwrap_or_default(),
            closed_at: at,
            resume_cmd: claudes
                .then(|| resume_command_for_record(record.config_dir.as_deref(), working_dir, id))
                .flatten(),
            closed_by: by,
            last_message: copies.and_then(last_message),
            working_dir: known(working_dir.filter(|_| claudes).map(str::to_string)),
            config_dir: claudes.then(|| known(config_dir())).flatten(),
        })
    };
    gone.into_iter().filter_map(line).collect()
}

/// An empty path on a record names no folder.
fn known(path: Option<String>) -> Option<String> {
    path.filter(|path| !path.trim().is_empty())
}

/// The newest text the session wrote.
fn last_message(copies: Vec<TranscriptCopy>) -> Option<String> {
    let copy = newest_copy(copies).ok()??;
    let read = |window| read_turn_final_text_at(&copy.path, window);
    let said = match read(DEFAULT_READ_CAP_BYTES) {
        Err(UnreadReason::TruncatedAtCap) => read(TAIL_DEEP),
        said => said,
    };
    Some(said.ok()?.text)
}

#[cfg(test)]
#[path = "recently_closed_tests.rs"]
mod tests;
