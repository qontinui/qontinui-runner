//! A person ends one tab they name: "Close anyway" in the window, and the same
//! order from the web page. Nothing is waited for, the rule is not asked, and the
//! session need not have finished.
//!
//! `/exit` is typed when Claude Code is idle at an empty prompt, so that it writes
//! its transcript to the end. Where that is not possible, or does not end it, the
//! tab goes the way its X takes it, and leaves what the X leaves: the session's
//! record says that it was closed on purpose, so that a restart does not bring it
//! back, and coord's rows of the session are closed.

use std::sync::Arc;
use std::time::Duration;

use qontinui_runner_lib::wedge_diagnostics::spawn_blocking_tracked;
use tauri::AppHandle;
use tokio::time::{sleep, Instant};
use tracing::{info, warn};
use uuid::Uuid;

use super::events::{self, Message};
use super::recently_closed::{self, Gone};
use super::{pass, state, tabs, Here};
use crate::commands::terminal::record_close_for;
use crate::mcp::remote_terminal::end_slots;
use crate::session::closed_sessions::ClosedBy;
use crate::session::in_flight::SessionInFlight;
use crate::session::session_lifecycle_store::{
    CloseOutcome, SessionLifecycleStore, TerminalSessionRecord, CLOSE_REASON_EXPLICIT,
};
use crate::terminal::close_authority::CloseAuthority;
use crate::terminal::graceful_exit::{
    probe_claude_under, ChildExemptions, ClaudeProbe, GracefulExitOutcome, DEFAULT_DEADLINE,
};
use crate::terminal::session::TerminalSession;
use crate::terminal::TerminalManager;

/// How long `/exit` may take where the X comes after it. It needs a second.
const EXIT_WITHIN: Duration = Duration::from_secs(15);
/// How long Claude Code may take to go after its tab was taken away.
const GOES_WITHIN: Duration = Duration::from_secs(10);
const LOOK_EVERY: Duration = Duration::from_millis(500);
/// Whoever wants to move the session meanwhile hears that this holds it.
const HOLDER: &str = "persons-order";

/// How far the order goes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Order {
    /// `/exit` at an empty prompt. A session that cannot take it goes on.
    Exit,
    /// The same, and where that does not end it, the way of the tab's X.
    Anyway,
}

/// Which tab.
#[derive(Debug)]
pub(crate) enum Named {
    Tab(String),
    /// The one with this session in it, by coord's id of the session.
    Session(Uuid),
}

/// What came of the order.
#[derive(Debug)]
pub(crate) struct Reply {
    /// `None` when no tab was looked for or none was found.
    pub terminal_id: Option<String>,
    pub claude_session_id: Option<String>,
    pub answer: Answer,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Answer {
    /// Claude Code and the tab are gone, both read back.
    Ended(Way),
    /// Nothing was ended. What became of `/exit`, or why the tab stayed.
    StillThere(Result<GracefulExitOutcome, String>),
    /// The tab is gone, and these processes of its Claude Code are not.
    LivesOn(Vec<u32>),
    /// The tab is gone. Whether its Claude Code is, could not be read.
    Unread(String),
    Refused(Refusal),
}

/// How the tab ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Way {
    /// Claude Code took `/exit`.
    Exit,
    /// No Claude Code was running in it.
    Empty,
    /// As by its X, with what was running in it.
    Killed,
}

/// Why nothing was done.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Refusal {
    /// The runner is still starting, or stopping already.
    Starting,
    RecordsUnreadable,
    /// This runner has no such tab, or none with that session.
    NoTab,
    /// The session is open in more than one tab, and nobody said which.
    SeveralTabs,
    /// The tab shows a session of another computer. It ends there.
    OtherComputer,
    /// The session is being moved to another account or another tab.
    BeingMoved,
    /// Somebody else is ending the tab right now.
    UnderWay,
}

impl Answer {
    fn tab_is_gone(&self) -> bool {
        match self {
            Answer::Ended(_) | Answer::LivesOn(_) | Answer::Unread(_) => true,
            Answer::StillThere(_) | Answer::Refused(_) => false,
        }
    }
}

/// That a person ordered this one end. Only this module makes one, and it buys one
/// [`CloseAuthority`].
#[derive(Debug)]
pub(crate) struct PersonsOrder {
    _private: (),
}

/// Carry out a person's order about one tab. Every caller is a door of such an
/// order and stands in `runner_close_sites.txt`.
pub(crate) async fn end_by_order(app: &AppHandle, named: Named, order: Order) -> Reply {
    let refused = |refusal| Reply {
        terminal_id: None,
        claude_session_id: None,
        answer: Answer::Refused(refusal),
    };
    let Some(here) = Here::of(app) else {
        return refused(Refusal::Starting);
    };
    let Some(seen) = pass::seen(&here).await else {
        return refused(Refusal::RecordsUnreadable);
    };
    let found = match named {
        Named::Tab(id) => vec![id],
        Named::Session(row) => tabs::tabs_with(&here, &seen.tabs, row),
    };
    let id = match &found[..] {
        [id] => id.clone(),
        [] => return refused(Refusal::NoTab),
        _ => return refused(Refusal::SeveralTabs),
    };
    let mut tabs = seen.tabs.into_iter();
    let record = tabs.find(|tab| tab.id == id).map(|tab| tab.record);
    let session = record.as_ref().map(|r| r.claude_session_id.clone());
    // Read before the end: it goes with the tab.
    let row = here
        .manager
        .get(&id)
        .and_then(|pane| pane.coord_session_id());
    let answer = carry_out(&here.manager, &here.store, &id, session.as_deref(), order).await;
    info!(
        tab = %id,
        session = session.as_deref().unwrap_or("-"),
        ?order,
        ?answer,
        "closing: a person ordered the end of a tab"
    );
    if answer.tab_is_gone() {
        say_so(&here, row, record, &answer).await;
    }
    Reply {
        terminal_id: Some(id),
        claude_session_id: session,
        answer,
    }
}

/// End the tab `id` with the session it belongs to, if it belongs to one.
async fn carry_out(
    manager: &Arc<TerminalManager>,
    store: &Arc<SessionLifecycleStore>,
    id: &str,
    session: Option<&str>,
    order: Order,
) -> Answer {
    let Some(_ending) = end_slots().try_acquire(id) else {
        return Answer::Refused(Refusal::UnderWay);
    };
    let Some(pane) = manager.get(id) else {
        return Answer::Refused(Refusal::NoTab);
    };
    if tabs::is_mirror(manager, id) {
        return Answer::Refused(Refusal::OtherComputer);
    }
    // Held to the end, so that nobody begins to move it meanwhile.
    let claim = session.map(|session| SessionInFlight::claim(session, HOLDER));
    let Ok(_held) = claim.transpose() else {
        return Answer::Refused(Refusal::BeingMoved);
    };
    if order == Order::Anyway {
        // Before anything ends, as with the X: a runner that stops in between does
        // not bring the session back.
        if let Err(refusal) = write_on_purpose(manager, store, id, session).await {
            return Answer::Refused(refusal);
        }
    }
    let answer = end_the_tab(manager, &pane, id, order).await;
    if answer.tab_is_gone() {
        // `/exit` alone may be refused, so there it is written only now. And while
        // Claude Code still ran, something may have opened the record again.
        let _ = write_on_purpose(manager, store, id, session).await;
    }
    answer
}

/// Write on the session's record that it was closed on purpose. An error is why
/// the session must not be ended now.
async fn write_on_purpose(
    manager: &Arc<TerminalManager>,
    store: &Arc<SessionLifecycleStore>,
    id: &str,
    session: Option<&str>,
) -> Result<(), Refusal> {
    let Some(session) = session.map(str::to_string) else {
        return Ok(());
    };
    let (manager, store, id) = (manager.clone(), store.clone(), id.to_string());
    let written = spawn_blocking_tracked(move || {
        let closed = record_close_for(&manager, &store, &session, Some(&id), CLOSE_REASON_EXPLICIT);
        match closed {
            // The window says that the tab's process has ended as soon as it has.
            CloseOutcome::AlreadyClosed { .. } => store.closed_on_purpose(&session, &id),
            // Whoever moves the session would carry this close out later.
            CloseOutcome::HeldInFlight { .. } => {
                store.take_held_close(&session, &id);
            }
            _ => {}
        }
        closed
    });
    match written.await {
        Ok(CloseOutcome::HeldInFlight { .. }) => Err(Refusal::BeingMoved),
        // The tab was given to the next runner, and this one is stopping.
        Ok(CloseOutcome::TerminalHandedOff { .. }) => Err(Refusal::Starting),
        // The store itself says in the log what it could not close.
        Ok(_) => Ok(()),
        Err(e) => {
            warn!(error = %e, "closing: the end of a session was not written down");
            Ok(())
        }
    }
}

async fn end_the_tab(
    manager: &Arc<TerminalManager>,
    pane: &TerminalSession,
    id: &str,
    order: Order,
) -> Answer {
    let patience = match order {
        Order::Exit => DEFAULT_DEADLINE,
        Order::Anyway => EXIT_WITHIN,
    };
    let typed = match pane.has_really_exited() {
        true => Ok(GracefulExitOutcome::NoLiveClaude),
        false => exit_by_order(manager, id, patience).await,
    };
    match typed {
        Ok(GracefulExitOutcome::Exited { .. }) => Answer::Ended(Way::Exit),
        Ok(GracefulExitOutcome::CloseOutcomeUnknown { .. }) if manager.get(id).is_none() => {
            Answer::Ended(Way::Exit)
        }
        Ok(GracefulExitOutcome::NoLiveClaude) => match take_away(manager, id).await {
            Ok(()) => Answer::Ended(Way::Empty),
            Err(why) => Answer::StillThere(Err(why)),
        },
        typed if order == Order::Exit => Answer::StillThere(typed),
        typed => {
            info!(tab = %id, ?typed, "closing: /exit did not end it, so it goes by its X");
            end_by_its_x(manager, id, pane.child_pid()).await
        }
    }
}

/// Type `/exit` where Claude Code is idle at an empty prompt. Its own status record
/// says whether it is; nobody has read the transcript for this, so without that
/// record nothing is typed.
async fn exit_by_order(
    manager: &Arc<TerminalManager>,
    id: &str,
    patience: Duration,
) -> Result<GracefulExitOutcome, String> {
    let order = PersonsOrder { _private: () };
    manager
        .graceful_exit(
            id,
            patience,
            Some(CloseAuthority::for_a_persons_order(order)),
            ChildExemptions::of_an_idle_session(false),
        )
        .await
}

/// Take the tab away with everything that runs in it. An error says why it is
/// still there.
async fn take_away(manager: &Arc<TerminalManager>, id: &str) -> Result<(), String> {
    let close = {
        let (manager, id) = (manager.clone(), id.to_string());
        move || manager.close(&id)
    };
    let closed = spawn_blocking_tracked(close).await;
    if manager.get(id).is_none() {
        return Ok(());
    }
    match closed.map_err(|e| e.to_string()).and_then(|closed| closed) {
        Ok(()) => Err("the tab is still there".to_string()),
        Err(why) => Err(why),
    }
}

/// Take the tab away and see whether the Claude Code that ran under `root` went
/// with it.
async fn end_by_its_x(manager: &Arc<TerminalManager>, id: &str, root: Option<u32>) -> Answer {
    // By process id and start time: once the tab is gone they are nobody's children.
    let before = probe_claude_under(root, Vec::new()).await;
    if let Err(why) = take_away(manager, id).await {
        return Answer::StillThere(Err(why));
    }
    let were_there = match before {
        ClaudeProbe::Readable(pane) => pane.subtree_claude,
        ClaudeProbe::Unreadable(why) => return Answer::Unread(why),
    };
    let until = Instant::now() + GOES_WITHIN;
    loop {
        let left = match probe_claude_under(root, were_there.clone()).await {
            ClaudeProbe::Readable(pane) => {
                let left = pane.subtree_claude.iter().chain(&pane.tracked_alive);
                let mut left: Vec<u32> = left.map(|process| process.pid).collect();
                left.sort_unstable();
                left.dedup();
                Answer::LivesOn(left)
            }
            ClaudeProbe::Unreadable(why) => Answer::Unread(why),
        };
        if left == Answer::LivesOn(Vec::new()) {
            return Answer::Ended(Way::Killed);
        }
        if Instant::now() >= until {
            return left;
        }
        sleep(LOOK_EVERY).await;
    }
}

/// The tab is gone: `row`, coord's row of the tab itself, is closed as by the X,
/// coord hears who ended a finished session, and the session is listed as closed.
async fn say_so(
    here: &Here,
    row: Option<Uuid>,
    record: Option<TerminalSessionRecord>,
    answer: &Answer,
) {
    if let Some((registry, row)) = here.registry.clone().zip(row) {
        let closed = spawn_blocking_tracked(move || registry.close_by_id(row)).await;
        if let Ok(Err(e)) = closed {
            warn!(%row, error = %e, "closing: coord's row of an ended tab was not closed");
        }
    }
    let Some(record) = record else {
        return;
    };
    let at = super::now();
    let said = state::with(|s| s.ended_by_order(&record.claude_session_id, at));
    let messages = said.into_iter().map(|(about, event)| Message {
        about: Some(about),
        event,
        inputs: format!("{answer:?}"),
        at,
    });
    events::send(here, messages.collect()).await;
    pass::save().await;
    let by = Some(ClosedBy::Person);
    recently_closed::add(here, vec![Gone { record, by, at }]).await;
}

#[cfg(test)]
mod tests;
