//! A person ends one tab they name: "Close anyway" in the window, and the same
//! order from the web page. Nothing is waited for, the rule is not asked, and the
//! session need not have finished.
//!
//! `/exit` is typed when Claude Code is idle at an empty prompt, so that it writes
//! its transcript to the end. Where that is not possible, or does not end it, the
//! tab goes the way its X takes it, and leaves what the X leaves: the session's
//! record says that it was closed on purpose, so that a restart does not bring it
//! back, and coord's rows of the session are closed.

mod as_seen;

use std::future::Future;
use std::sync::Arc;
use std::time::Duration;

use chrono::Utc;
use qontinui_runner_lib::wedge_diagnostics::spawn_blocking_tracked;
use tauri::AppHandle;
use tokio::time::{sleep, Instant};
use tracing::{info, warn};
use uuid::Uuid;

pub(crate) use self::as_seen::AsSeen;
use super::events;
use super::recently_closed::{self, Gone};
use super::{pass, state, tabs, Here};
use crate::commands::terminal::record_close_for;
use crate::mcp::remote_terminal::end_slots;
use crate::session::in_flight::SessionInFlight;
use crate::session::session_lifecycle_store::run_ends::{RunEndHold, TabEnd};
use crate::session::session_lifecycle_store::{
    CloseOutcome, SessionLifecycleStore, TerminalSessionRecord, CLOSE_REASON_EXPLICIT,
};
use crate::terminal::close_authority::CloseAuthority;
use crate::terminal::graceful_exit::{
    pane_holds, probe_claude_under, ChildExemptions, ClaudeProbe, GracefulExitOutcome, PaneHolds,
    DEFAULT_DEADLINE,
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
    /// Another session is in the tab than the one the order means, or it has
    /// worked again since.
    SessionChanged,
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
/// order and stands in `runner_close_sites.txt`. `as_seen`: what the person had
/// before them.
pub(crate) async fn end_by_order(
    app: &AppHandle,
    named: Named,
    as_seen: AsSeen,
    order: Order,
) -> Reply {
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
        Named::Session(row) => tabs::tabs_with(&here, &seen, row),
    };
    let id = match &found[..] {
        [id] => id.clone(),
        [] => return refused(Refusal::NoTab),
        _ => return refused(Refusal::SeveralTabs),
    };
    let mut tabs = seen.tabs.into_iter();
    let tab = tabs.find(|tab| tab.id == id);
    let still = as_seen.still(&here, tab.as_ref()).await;
    let record = tab.map(|tab| tab.record);
    let session = record.as_ref().map(|r| r.claude_session_id.clone());
    // Read before the end: it goes with the tab.
    let row = here
        .manager
        .get(&id)
        .and_then(|pane| pane.coord_session_id());
    let answer = match still {
        Ok(()) => {
            end_with_its_session(&here.manager, &here.store, &id, session.as_deref(), order).await
        }
        Err(refusal) => Answer::Refused(refusal),
    };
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
///
/// Run it in a task of its own, as both its doors do. Dropped while it writes that
/// the session was closed on purpose, it would give up the hold on the run's end
/// before that write is through.
async fn end_with_its_session(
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
    if runs_another(&pane, session).await {
        return Answer::Refused(Refusal::SessionChanged);
    }
    let run = session.map(|session| RunHeld::of(manager, store, id, session, order));
    if order == Order::Anyway {
        // Before anything ends, as with the X: a runner that stops in between does
        // not bring the session back.
        if let Err(refusal) = write_on_purpose(manager, store, id, session).await {
            if let Some(run) = run {
                run.settle(None).await;
            }
            return Answer::Refused(refusal);
        }
    }
    let answer = end_the_tab(manager, &pane, id, order).await;
    let gone = answer.tab_is_gone().then(|| Utc::now().timestamp_millis());
    if gone.is_some() {
        // `/exit` alone may be refused, so there it is written only now. And while
        // Claude Code still ran, something may have opened the record again.
        let _ = write_on_purpose(manager, store, id, session).await;
    }
    if let Some(run) = run {
        run.settle(gone).await;
    }
    answer
}

/// Does Claude Code itself say that it runs another session in this tab than
/// `session`? What cannot be read says nothing, as in row 1 of the rule.
async fn runs_another(pane: &TerminalSession, session: Option<&str>) -> bool {
    let root = pane.child_pid().filter(|_| !pane.has_really_exited());
    let Some((root, session)) = root.zip(session) else {
        return false;
    };
    match pane_holds(root).await {
        Ok(PaneHolds::Claude(claude)) => {
            let runs = claude.record.ok().and_then(|record| record.session_id);
            runs.is_some_and(|runs| !runs.eq_ignore_ascii_case(session))
        }
        Ok(PaneHolds::NoClaude { .. }) | Err(_) => false,
    }
}

/// The end of a session's run, held from before the order writes anything until it
/// is known what became of the tab. So the run ends once, when it really ended,
/// or not at all.
struct RunHeld {
    store: Arc<SessionLifecycleStore>,
    manager: Arc<TerminalManager>,
    id: String,
    /// The session's record, where the order may close it before the tab is gone:
    /// the next start has to bring the session back if the tab does not go.
    before: Option<TerminalSessionRecord>,
    /// `None` once it is settled.
    hold: Option<RunEndHold>,
}

impl RunHeld {
    fn of(
        manager: &Arc<TerminalManager>,
        store: &Arc<SessionLifecycleStore>,
        id: &str,
        session: &str,
        order: Order,
    ) -> Self {
        let hold = store.hold_run_end(session, id);
        let before = (order == Order::Anyway)
            .then(|| store.get(&hold.session).filter(tabs::is_open))
            .flatten();
        RunHeld {
            store: store.clone(),
            manager: manager.clone(),
            id: id.to_string(),
            before,
            hold: Some(hold),
        }
    }

    /// `gone`: since when the tab is; `None` while it is there.
    fn ending(&mut self, gone: Option<i64>) -> Option<impl FnOnce() + Send + 'static> {
        let hold = self.hold.take()?;
        let store = self.store.clone();
        let tab = match gone {
            Some(at) => TabEnd::Gone { at },
            None => TabEnd::Stays {
                reopen: self.before.take().map(Box::new),
            },
        };
        Some(move || store.settle_run_end(hold, tab))
    }

    async fn settle(mut self, gone: Option<i64>) {
        if let Some(end) = self.ending(gone) {
            if let Err(e) = spawn_blocking_tracked(end).await {
                warn!(error = %e, "closing: what became of a session's run was not written down");
            }
        }
    }
}

/// The order was given up half-way. What became of the tab decides here, too; on a
/// thread of its own, because that writes files.
impl Drop for RunHeld {
    fn drop(&mut self) {
        if self.hold.is_none() {
            return;
        }
        let gone = self.manager.get(&self.id).is_none();
        if let Some(end) = self.ending(gone.then(|| Utc::now().timestamp_millis())) {
            std::thread::spawn(end);
        }
    }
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
    if pane.has_really_exited() {
        // Its Claude Code may have outlived the shell.
        return end_by_its_x(manager, id, pane.child_pid()).await;
    }
    match exit_by_order(manager, id, patience).await {
        Ok(GracefulExitOutcome::Exited { .. }) => Answer::Ended(Way::Exit),
        Ok(GracefulExitOutcome::CloseOutcomeUnknown { .. }) if manager.get(id).is_none() => {
            Answer::Ended(Way::Exit)
        }
        Ok(GracefulExitOutcome::NoLiveClaude) => {
            if order == Order::Exit {
                if let Err(why) = holds_nothing_else(pane).await {
                    return Answer::StillThere(Err(why));
                }
            }
            match take_away(manager, id).await {
                Ok(()) => Answer::Ended(Way::Empty),
                Err(why) => Answer::StillThere(Err(why)),
            }
        }
        // Somebody else took it away meanwhile.
        Err(_) if order == Order::Exit && manager.get(id).is_none() => {
            Answer::Refused(Refusal::NoTab)
        }
        typed if order == Order::Exit => Answer::StillThere(typed),
        typed => {
            info!(tab = %id, ?typed, "closing: /exit did not end it, so it goes by its X");
            end_by_its_x(manager, id, pane.child_pid()).await
        }
    }
}

/// Claude Code has left this tab. Is its shell empty, too? An error says what still
/// runs in it, or why nobody can tell.
async fn holds_nothing_else(pane: &TerminalSession) -> Result<(), String> {
    let Some(root) = pane.child_pid() else {
        return Err("what runs in its shell cannot be read".into());
    };
    match pane_holds(root).await? {
        PaneHolds::NoClaude { program: None } => Ok(()),
        PaneHolds::NoClaude {
            program: Some(program),
        } => Err(format!("{program} still runs in its shell")),
        PaneHolds::Claude(_) => Err("Claude Code runs in it again".into()),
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
    let is_there = manager.get(id).is_some();
    is_away(
        closed.map_err(|e| e.to_string()).and_then(|closed| closed),
        is_there,
    )
}

/// The manager also has no tab to show when its list cannot be read, and then the
/// close has failed for another reason than that the tab was gone already.
fn is_away(closed: Result<(), String>, is_there: bool) -> Result<(), String> {
    match closed {
        Ok(()) if is_there => Err("the tab is still there".to_string()),
        Err(why) if is_there || why.contains("poisoned") => Err(why),
        Ok(()) | Err(_) => Ok(()),
    }
}

/// A look at the processes that failed is made once more.
async fn look_twice<F: Future<Output = ClaudeProbe>>(look: impl Fn() -> F) -> ClaudeProbe {
    match look().await {
        ClaudeProbe::Unreadable(_) => {
            sleep(LOOK_EVERY).await;
            look().await
        }
        readable => readable,
    }
}

/// Take the tab away and see whether the Claude Code that ran under `root` went
/// with it.
async fn end_by_its_x(manager: &Arc<TerminalManager>, id: &str, root: Option<u32>) -> Answer {
    // By process id and start time: once the tab is gone they are nobody's children.
    let before = look_twice(|| probe_claude_under(root, Vec::new())).await;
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
            return Answer::Ended(match were_there.is_empty() {
                true => Way::Empty,
                false => Way::Killed,
            });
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
    let inputs = format!("{answer:?}");
    let by = Some(state::with(|s| {
        s.ended_by_order(&record.claude_session_id, inputs, at)
    }));
    events::deliver(here).await;
    recently_closed::add(here, vec![Gone { record, by, at }]).await;
}

#[cfg(test)]
pub(crate) mod tests;
