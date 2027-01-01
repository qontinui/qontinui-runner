//! Finished sessions close themselves (plan
//! `2026-12-23-finished-sessions-close-themselves`).
//!
//! Every 30 seconds one pass looks at every tab of this runner. Which of a
//! session's finish reports stands is settled first ([`standing`]); then what
//! still lives in its tab is read ([`facts`]), the one rule decides
//! (`session_lifecycle::closing`), and a tab that nothing holds is ended by a
//! typed `/exit` ([`closer`]). What does not close is on a list that says why
//! ([`view`]), and coord hears of it ([`events`]), so that a pile of finished
//! sessions is seen by somebody.
//!
//! Most of what would hold a tab is met before: a session that reports finished
//! is told at once what of its own is still open ([`finish_check`]).
//!
//! A person can end any tab ([`anyway`]). The rule is not asked then.
//!
//! The rule itself is not here: it is pure and lives in the kernel crate. This
//! module reads, acts and tells.

mod activity;
pub(crate) mod anyway;
mod as_it_was;
mod audit;
mod beside;
mod ci;
mod closer;
mod coord;
pub(crate) mod custody;
mod events;
mod exempt;
mod facts;
pub(crate) mod finish_check;
mod gates;
mod ledger;
mod memory;
pub(crate) mod on_request;
mod open_things;
mod pass;
pub(crate) mod pause;
mod recently_closed;
mod remind;
mod reports;
mod standing;
mod state;
pub(crate) mod switch;
mod tabs;
mod trees;
pub(crate) mod view;
mod within;

use std::sync::Arc;

use session_lifecycle::closing::{Ms, Read};
use tauri::{AppHandle, Manager};

pub(crate) use self::closer::GuardClose;
use self::exempt::Exemptions;
use self::tabs::Tab;
use self::view::{Closing, Computer, Counts, HandsOff, Overview};
use crate::claude_session::coord_register::AiCoordRegistrar;
use crate::session::session_lifecycle_store::SessionLifecycleStore;
use crate::session::SessionRegistry;
use crate::terminal::TerminalManager;

/// The parts of this runner the closer works with.
#[derive(Clone)]
struct Here {
    app: AppHandle,
    manager: Arc<TerminalManager>,
    store: Arc<SessionLifecycleStore>,
    /// Without it nothing can be said to coord.
    registrar: Option<Arc<AiCoordRegistrar>>,
    registry: Option<Arc<SessionRegistry>>,
}

impl Here {
    /// `None` while the runner is still starting, or already shutting down.
    fn of(app: &AppHandle) -> Option<Self> {
        let manager = app.try_state::<Arc<TerminalManager>>()?.inner().clone();
        if manager.is_shutting_down() {
            return None;
        }
        Some(Here {
            app: app.clone(),
            manager,
            store: app
                .try_state::<Arc<SessionLifecycleStore>>()?
                .inner()
                .clone(),
            registrar: app
                .try_state::<Arc<AiCoordRegistrar>>()
                .map(|s| s.inner().clone()),
            registry: app
                .try_state::<Arc<SessionRegistry>>()
                .map(|s| s.inner().clone()),
        })
    }
}

fn now() -> Ms {
    chrono::Utc::now().timestamp_millis()
}

/// The time a text like `2026-12-24T10:02:00.000Z` stands for.
fn in_ms(text: &str) -> Option<Ms> {
    let time = chrono::DateTime::parse_from_rfc3339(text).ok()?;
    Some(time.timestamp_millis())
}

/// One pass over every tab. Answers the Claude session ids of the tabs it tried
/// to close. The caller holds the lock that keeps two passes apart. `clock_ok`:
/// the clock has not jumped lately.
pub(crate) async fn pass(app: &AppHandle, clock_ok: bool) -> Vec<String> {
    match Here::of(app) {
        Some(here) => pass::over_all_tabs(&here, clock_ok).await,
        None => Vec::new(),
    }
}

/// The finished sessions that are still open on this computer, and whether it
/// closes them by itself. `None` while the runner is starting.
pub(crate) async fn overview(app: &AppHandle) -> Option<Overview> {
    let here = Here::of(app)?;
    // From the records as they are now, not from the last pass.
    let seen = pass::seen(&here).await?;
    let exemptions = Exemptions::read(&here).await;
    let hands_off = seen.tabs.iter().filter_map(|tab| {
        let id = tab.claude_session_id();
        HandsOff::of(&tab.id, id, exemptions.of(id))
    });
    let hands_off = hands_off.collect();
    let is_kept = |tab: &Tab| exemptions.of(tab.claude_session_id()) == Read::Known(true);
    let finished = seen.tabs.iter().filter(|tab| !tab.mirror && !is_kept(tab));
    let finished = finished.filter_map(|tab| {
        let finished_at = tab.record.finished_at?;
        Some((tab.claude_session_id(), finished_at))
    });
    // Read once: the list is about this pause, not about one that began since.
    let pause = state::with(|s| s.memory.pause.clone());
    let closed = match pause {
        Some(_) => recently_closed::read(&here).await,
        None => None,
    };
    let at = now();
    let device = crate::fleet::load_device_file().map(|device| device.device_id);
    let mut overview = state::with(|s| Overview {
        computer: Computer {
            device_id: device,
            hostname: crate::fleet::canonical_hostname(),
            build_id: env!("RUNNER_BUILD_ID"),
        },
        read_at: at,
        pass_at: s.last_pass,
        closing: Closing::of(
            switch::switch(pause.as_ref().map(memory::Pause::by)),
            pause.as_ref(),
            s.memory.let_go_on.as_ref(),
            closed.as_ref(),
            at,
        ),
        coord_readable: s.coord_readable,
        counts: Counts::of(finished, &s.rows, at),
        sessions: s.rows.values().cloned().collect(),
        hands_off,
    });
    overview.sessions.sort_by_key(|row| row.finished_at);
    let pages = crate::terminal::layout::page_labels().snapshot();
    for row in &mut overview.sessions {
        row.name_page(pages.pages());
    }
    Some(overview)
}
