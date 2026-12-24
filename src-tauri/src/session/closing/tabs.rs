//! The tabs of this runner and the session each of them belongs to.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use session_lifecycle::closing::Ms;

use super::coord::{home, Home};
use super::{state, Here};
use crate::session::session_lifecycle_store::TerminalSessionRecord;
use crate::terminal::session::TerminalSession;

/// A tab and the session that belongs to it.
#[derive(Clone)]
pub(super) struct Tab {
    pub id: String,
    pub session: Arc<TerminalSession>,
    pub record: TerminalSessionRecord,
    pub home: Home,
    /// It shows a session of another computer.
    pub mirror: bool,
}

impl Tab {
    pub fn claude_session_id(&self) -> &str {
        &self.record.claude_session_id
    }

    /// The process the tab runs. `None` once that has ended.
    pub fn root(&self) -> Option<u32> {
        self.session
            .child_pid()
            .filter(|_| !self.session.has_really_exited())
    }

    /// Its session is still there as far as the runner knows. Not so for a tab
    /// that was left over when its session ended.
    pub fn is_open(&self) -> bool {
        is_open(&self.record)
    }
}

pub(super) fn is_open(record: &TerminalSessionRecord) -> bool {
    record.state == "open"
}

/// Everything one pass starts from, read at one moment.
pub(super) struct Seen {
    /// The oldest tab first. Tabs without a session are left out.
    pub tabs: Vec<Tab>,
    /// Every session the closer remembers, with its record if there still is
    /// one.
    pub remembered: Vec<(String, Option<TerminalSessionRecord>)>,
}

/// Blocks: the records are behind a lock, and finding the organisation of a
/// session may read the credential store.
pub(super) fn see(here: &Here) -> Result<Seen, String> {
    let sessions = here.manager.sessions_snapshot();
    let (ids, wanted) = state::with(|s| {
        s.saw(sessions.iter().map(|(id, _)| id.clone()));
        let ids: HashSet<&str> = sessions.iter().map(|(id, _)| id.as_str()).collect();
        let wanted: HashSet<String> = s.memory.sessions.keys().cloned().collect();
        (ids, wanted)
    });
    let records = here
        .store
        .records_where_checked(|record| {
            wanted.contains(&record.claude_session_id)
                || (!is_open(record) && ids.contains(record.terminal_id.as_str()))
        })
        .map_err(|_| "the records of the sessions could not be read".to_string())?;
    let mut ended: HashMap<&str, &TerminalSessionRecord> = HashMap::new();
    for record in records.iter().filter(|record| !is_open(record)) {
        let newest = ended.entry(&record.terminal_id).or_insert(record);
        if record.closed_at > newest.closed_at {
            *newest = record;
        }
    }
    let tabs = sessions
        .into_iter()
        .filter_map(|(id, session)| {
            let open = here.store.latest_open_on_terminal(&id, "");
            let record = open.or_else(|| {
                let left_over = ended.get(id.as_str())?;
                still_its_tab(left_over.closed_at, session.last_input_at_ms())
                    .then(|| (*left_over).clone())
            })?;
            Some(Tab {
                home: home(here, &record),
                mirror: here.manager.remote_identity(&id).is_some()
                    || here.manager.remote_pane(&id).is_some(),
                id,
                session,
                record,
            })
        })
        .collect();
    let record_of = |id: &String| records.iter().find(|r| r.claude_session_id == *id);
    let remembered = wanted
        .iter()
        .map(|id| (id.clone(), record_of(id).cloned()))
        .collect();
    Ok(Seen { tabs, remembered })
}

/// A tab whose session has ended is still that session's, until somebody types
/// in the shell that is left there. Then it is theirs.
fn still_its_tab(ended_at: Option<Ms>, last_input: Option<Ms>) -> bool {
    ended_at.is_some_and(|ended| last_input.is_none_or(|typed| typed <= ended))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_shell_somebody_went_on_using_is_not_a_left_over_tab() {
        assert!(still_its_tab(Some(100), None));
        assert!(still_its_tab(Some(100), Some(90)));
        assert!(!still_its_tab(Some(100), Some(101)));
        assert!(!still_its_tab(None, None));
    }
}
