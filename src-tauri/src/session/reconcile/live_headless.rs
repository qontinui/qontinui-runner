//! Which sessions a live headless process runs, so rung 3 does not guess one of
//! them for a pane: the transcript that process writes is not the pane's (one
//! process is one run, [`crate::session::run_record_emitter`]).

use std::collections::HashSet;

use crate::claude_session::SessionManager;
use crate::session::run_record_emitter::open_headless_runs;

/// Asked once per pass, after the pass's last await, so a session that started
/// while the transcripts were read is among the answers.
pub type LiveHeadless<'a> = &'a (dyn Fn() -> HashSet<String> + Send + Sync);

/// The run ledger's open runs and the session manager's live sessions. Each
/// misses some: the ledger holds no run started without consent, the manager no
/// child that is not a registered session. Takes one lock at a time.
pub fn live_headless_ids(sessions: Option<&SessionManager>) -> HashSet<String> {
    let mut ids: HashSet<String> = open_headless_runs().into_iter().collect();
    ids.extend(
        sessions
            .map(SessionManager::live_session_ids)
            .unwrap_or_default(),
    );
    ids
}

#[cfg(test)]
#[path = "live_headless_tests.rs"]
mod tests;
