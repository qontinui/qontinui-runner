//! The tabs of this runner and the session each of them belongs to.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use session_lifecycle::closing::Ms;
use uuid::Uuid;

use super::coord::{home, Home};
use super::{state, Here};
use crate::session::session_lifecycle_store::TerminalSessionRecord;
use crate::terminal::session::TerminalSession;
use crate::terminal::TerminalManager;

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
    /// The tabs whose session has ended and in whose shell somebody typed since.
    taken_over: HashSet<String>,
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
    let mut taken_over = HashSet::new();
    let tabs = sessions
        .into_iter()
        .filter_map(|(id, session)| {
            let open = here.store.latest_open_on_terminal(&id, "");
            let record = open.or_else(|| {
                let left_over = ended.get(id.as_str())?;
                if still_its_tab(left_over.closed_at, session.last_input_at_ms()) {
                    return Some((*left_over).clone());
                }
                taken_over.insert(id.clone());
                None
            })?;
            Some(Tab {
                home: home(here, &record),
                mirror: is_mirror(&here.manager, &id),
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
    Ok(Seen {
        tabs,
        remembered,
        taken_over,
    })
}

/// Does the tab `id` show a session of another computer?
pub(super) fn is_mirror(manager: &TerminalManager, id: &str) -> bool {
    manager.remote_identity(id).is_some() || manager.remote_pane(id).is_some()
}

/// The tab with the session in it that coord keeps under `named`; several when
/// it was opened more than once.
pub(super) fn tabs_with(here: &Here, seen: &Seen, named: Uuid) -> Vec<String> {
    let registrar = here.registrar.as_ref();
    let registered = registrar.and_then(|r| r.task_run_id_for(&named));
    let mut panes = here.manager.sessions_snapshot();
    panes.retain(|(id, pane)| {
        InTab {
            now: seen.tabs.iter().find(|tab| tab.id == *id).map(|tab| {
                let row = tab.home.subject.map(|about| about.session_id);
                (tab.claude_session_id(), row)
            }),
            opened_for: pane.pinned_session_id(),
            panes_row: pane.coord_session_id(),
            taken_over: seen.taken_over.contains(id),
        }
        .holds(named, registered.as_deref())
    });
    panes.into_iter().map(|(id, _)| id).collect()
}

/// What a tab says about the session in it.
struct InTab<'a> {
    /// The session it belongs to now, with coord's row of it.
    now: Option<(&'a str, Option<Uuid>)>,
    /// The session it was opened for, and the row coord got for the tab then.
    opened_for: &'a str,
    panes_row: Option<Uuid>,
    /// Its session has ended, and somebody works in the shell that was left.
    taken_over: bool,
}

impl InTab<'_> {
    /// Does coord's row `named` mean the session in this tab? `registered`: the
    /// session this runner registered under that row. The row the tab was opened
    /// with counts only while the same session is in it: another one may run
    /// there by now.
    fn holds(&self, named: Uuid, registered: Option<&str>) -> bool {
        let opened_with_it = self.panes_row == Some(named);
        match self.now {
            Some((session, row)) => {
                row == Some(named)
                    || registered == Some(session)
                    || (opened_with_it && session == self.opened_for)
            }
            None => opened_with_it && !self.taken_over,
        }
    }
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

    #[test]
    fn a_session_is_looked_for_where_it_is_now() {
        let [first, second, other] = [1, 2, 3].map(Uuid::from_u128);
        // Opened for one session. Another one runs there now.
        let tab = InTab {
            now: Some(("second", Some(second))),
            opened_for: "first",
            panes_row: Some(first),
            taken_over: false,
        };
        assert!(tab.holds(second, None));
        assert!(tab.holds(other, Some("second")));
        assert!(!tab.holds(first, None));
        assert!(!tab.holds(first, Some("first")));

        let still = InTab {
            now: Some(("first", None)),
            ..tab
        };
        assert!(still.holds(first, None));
        let a_shell = InTab { now: None, ..tab };
        assert!(a_shell.holds(first, None));
        assert!(!a_shell.holds(other, Some("first")));
        // Whoever works in it did not order its end.
        let theirs = InTab {
            taken_over: true,
            ..a_shell
        };
        assert!(!theirs.holds(first, None));
    }
}
