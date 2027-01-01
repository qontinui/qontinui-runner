//! The list over HTTP, for the runner's own window and for callers on this
//! computer without a web origin: `GET /runner-errors`, `GET
//! /runner-errors/{sig}`, `POST /runner-errors/{sig}/report` and `POST
//! /runner-errors/{sig}/issue-opened`.

use std::sync::{Arc, Mutex, PoisonError};

use axum::extract::Path;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use chrono::{DateTime, Duration, Utc};
use qontinui_runner_lib::wedge_diagnostics::spawn_blocking_tracked;
use serde::Serialize;
use tracing::level_filters::LevelFilter;

use super::capture::{Recorder, Trouble};
use super::fixes::MARKS;
use super::ledger::{Build, Entry, Ledger, LeftOut, Restarted, State};
use super::report;
use super::sender::{self, Declined, Hold, Sending};
use super::standing::{Known, Standing, Why};
use super::words;
use crate::mcp::types::ApiState;

/// The recorder looks at the queue every second; a slow disk can delay it.
const ALIVE_WITHIN: Duration = Duration::minutes(1);
const LOST_DAYS: Duration = Duration::days(7);
/// `/health` is read often, and what it says of the list can be this old.
const SNAPSHOT_EVERY: Duration = Duration::seconds(5);

/// For `/health`, which must not wait for the recorder's disk.
static SNAPSHOT: Mutex<Option<(DateTime<Utc>, Recording)>> = Mutex::new(None);

pub fn routes() -> Router<Arc<ApiState>> {
    Router::new()
        .route("/runner-errors", get(list_handler))
        .route("/runner-errors/{sig}", get(entry_handler))
        .route("/runner-errors/{sig}/report", post(report_handler))
        .route(
            "/runner-errors/{sig}/issue-opened",
            post(issue_opened_handler),
        )
}

/// Does this runner record what it logs?
#[derive(Debug, Clone, Default, Serialize)]
struct Recording {
    capturing: bool,
    /// Why this process does not keep the list.
    trouble: Option<Trouble>,
    recording_since: Option<DateTime<Utc>>,
    /// When it last looked at what was logged; `None`: not since it started.
    last_ran_at: Option<DateTime<Utc>>,
    /// Lines of the last seven days that found the queue full.
    dropped: u32,
    kinds: usize,
    last_error_at: Option<DateTime<Utc>>,
    /// Reported errors this build contains a fix for.
    fixes: usize,
    /// Reported, and not answered yet.
    unanswered: usize,
    last_report_at: Option<DateTime<Utc>>,
}

#[derive(Debug, Serialize)]
struct List {
    #[serde(flatten)]
    recording: Recording,
    version: &'static str,
    started_at: Option<DateTime<Utc>>,
    sending: Sending,
    /// What coord last said, and when that was.
    coord: Option<Known>,
    /// When and why the list was started anew.
    restarted: Option<Restarted>,
    /// Entries this version cannot read.
    left_out: Option<LeftOut>,
    /// The run before ended without a clean stop, and nothing said why.
    unclean_end: Option<DateTime<Utc>>,
    /// `null`: this runner has not checked its disks.
    critical_disks: Option<Vec<String>>,
    /// The newest first.
    entries: Vec<Item>,
}

#[derive(Debug, Serialize)]
struct Item {
    #[serde(flatten)]
    entry: Entry,
    state: State,
    /// Until when the last answer keeps it from being reported again.
    quiet_until: Option<DateTime<Utc>>,
    /// coord could not say where it stands.
    standing_unknown: bool,
    /// In plain words, see [`super::words`].
    part: Option<&'static str>,
    met: Option<&'static str>,
}

/// Where it stands with this build, now.
fn standing(list: &Ledger, entry: &Entry) -> Standing {
    entry.standing(list.coord.as_ref(), &Build::running(), MARKS, Utc::now())
}

impl Item {
    fn of(list: &Ledger, entry: &Entry) -> Self {
        let standing = standing(list, entry);
        Self {
            entry: entry.clone(),
            state: entry.state(&standing),
            standing_unknown: standing == Standing::Unknown,
            part: words::part(&entry.target),
            met: words::met(&entry.facts, entry.source),
            quiet_until: match standing {
                Standing::QuietUntil(at) => Some(at),
                _ => None,
            },
        }
    }
}

#[derive(Debug, Serialize)]
struct Details {
    #[serde(flatten)]
    item: Item,
    /// All that a report of it would send, or why there can be none.
    report: Result<serde_json::Value, String>,
}

impl Recording {
    fn now(recorder: Option<&Recorder>) -> Self {
        let of = |recorder| Self::of(recorder, Utc::now());
        recorder.map(of).unwrap_or_default().live()
    }

    fn of(recorder: &Recorder, now: DateTime<Utc>) -> Self {
        let list = recorder.list();
        let entries = list.entries();
        let open = |entry: &&Entry| standing(list, entry) == Standing::Open;
        Self {
            trouble: recorder.trouble(),
            recording_since: Some(list.since),
            dropped: dropped(list, now),
            kinds: entries.len(),
            last_error_at: entries.iter().map(|entry| entry.seen.last_seen).max(),
            fixes: MARKS.len(),
            unanswered: entries.iter().filter(open).count(),
            last_report_at: list.last_report_at(),
            ..Self::default()
        }
    }

    /// With what holds at this moment.
    fn live(self) -> Self {
        let passes = LevelFilter::current() >= LevelFilter::ERROR;
        self.at(passes, super::last_ran_at(), Utc::now())
    }

    fn at(self, passes: bool, last_ran_at: Option<DateTime<Utc>>, now: DateTime<Utc>) -> Self {
        let alive = last_ran_at.is_some_and(|at| now - at < ALIVE_WITHIN);
        Self {
            capturing: passes && alive && self.trouble.is_none(),
            last_ran_at,
            ..self
        }
    }
}

fn dropped(list: &Ledger, now: DateTime<Utc>) -> u32 {
    let before = (now - LOST_DAYS).date_naive();
    let days = list.lost.iter().filter(|(day, _)| **day > before);
    days.fold(0, |sum, (_, lines)| sum.saturating_add(*lines))
}

/// After each tick of the recorder.
pub fn publish(recorder: &Recorder, now: DateTime<Utc>) {
    let mut last = SNAPSHOT.lock().unwrap_or_else(PoisonError::into_inner);
    let is_new = |(at, _): &(DateTime<Utc>, _)| (now - *at).abs() < SNAPSHOT_EVERY;
    if !last.as_ref().is_some_and(is_new) {
        *last = Some((now, Recording::of(recorder, now)));
    }
}

async fn list_handler() -> Result<Json<List>, StatusCode> {
    let critical_disks = crate::agent_worktree::census::critical_disks();
    let read = move |recorder: Option<&Recorder>| {
        let list = recorder.map(Recorder::list);
        let items = |list: &Ledger| -> Vec<Item> {
            let entries = list.entries().iter();
            entries.map(|entry| Item::of(list, entry)).collect()
        };
        let mut entries = list.map(items).unwrap_or_default();
        entries.sort_by_key(|item| std::cmp::Reverse(item.entry.seen.last_seen));
        List {
            recording: Recording::now(recorder),
            version: env!("CARGO_PKG_VERSION"),
            started_at: super::started_at(),
            sending: sender::sending(),
            coord: list.and_then(|list| list.coord.clone()),
            restarted: list.and_then(|list| list.restarted.clone()),
            left_out: list.and_then(|list| list.left_out),
            unclean_end: list.and_then(|list| list.unclean_end),
            critical_disks,
            entries,
        }
    };
    let list = super::with_recorder(read).await;
    list.map(Json).ok_or(StatusCode::INTERNAL_SERVER_ERROR)
}

async fn entry_handler(Path(sig): Path<String>) -> Result<Json<Details>, StatusCode> {
    let details = move |recorder: Option<&Recorder>| {
        let list = recorder?.list();
        let entry = list.get(&sig)?;
        let why = match standing(list, entry) {
            Standing::Report(why) => why,
            _ => Why::Asked,
        };
        let report = match entry.last_tally() {
            Some(tally) => report::finding(list, entry, tally, &why, MARKS),
            None => Err("nothing of it may be sent".to_owned()),
        };
        let item = Item::of(list, entry);
        Some(Details { item, report })
    };
    match super::with_recorder(details).await {
        Some(details) => details.map(Json).ok_or(StatusCode::NOT_FOUND),
        None => Err(StatusCode::INTERNAL_SERVER_ERROR),
    }
}

/// Report it now. `409` with the reason when that cannot be.
async fn report_handler(Path(sig): Path<String>) -> Response {
    match sender::ask(sig).await {
        Ok(sent) => Json(sent).into_response(),
        Err(declined) => {
            let status = match declined {
                Declined::NotInTheList => StatusCode::NOT_FOUND,
                Declined::Failed(_) | Declined::Held(Hold::StatusUnread) => StatusCode::BAD_GATEWAY,
                _ => StatusCode::CONFLICT,
            };
            let body = serde_json::json!({ "declined": declined });
            (status, Json(body)).into_response()
        }
    }
}

/// The person has opened the form for a public issue about it.
async fn issue_opened_handler(Path(sig): Path<String>) -> StatusCode {
    let note = move || {
        let mut recorder = super::recorder();
        recorder.as_mut()?.change(|list| {
            let entry = list.get_mut(&sig)?;
            entry.issue_opened_at = Some(Utc::now());
            Some(())
        })?
    };
    match spawn_blocking_tracked(note).await {
        Ok(Some(())) => StatusCode::NO_CONTENT,
        Ok(None) => StatusCode::NOT_FOUND,
        Err(_) => StatusCode::INTERNAL_SERVER_ERROR,
    }
}

/// For `/health`: counts, and no text.
pub fn health_json() -> serde_json::Value {
    let last = SNAPSHOT.lock().unwrap_or_else(PoisonError::into_inner);
    let recording = last.as_ref().map(|(_, recording)| recording.clone());
    drop(last);
    let mut health = serde_json::json!(recording.unwrap_or_default().live());
    health["sending"] = serde_json::json!({ "hold": sender::sending().hold });
    health
}

#[cfg(test)]
mod tests {
    use super::*;

    fn now() -> DateTime<Utc> {
        "2026-12-20T12:00:00Z".parse().unwrap()
    }

    #[test]
    fn it_captures_while_errors_pass_the_filter_and_the_recorder_runs() {
        let capturing = |passes, seconds_ago: Option<i64>| {
            let ran = seconds_ago.map(|s| now() - Duration::seconds(s));
            Recording::default().at(passes, ran, now()).capturing
        };
        assert!(capturing(true, Some(59)));
        assert!(!capturing(true, Some(60)));
        assert!(!capturing(true, None));
        assert!(!capturing(false, Some(0)));
        let elsewhere = Recording {
            trouble: Some(Trouble::OtherProcess),
            ..Recording::default()
        };
        assert!(!elsewhere.at(true, Some(now()), now()).capturing);
    }

    #[test]
    fn seven_days_of_lost_lines_count() {
        let mut list = Ledger::new(now());
        for (days, lines) in [(0, 1), (6, 2), (7, 4)] {
            let day = (now() - Duration::days(days)).date_naive();
            list.lost.insert(day, lines);
        }
        assert_eq!(dropped(&list, now()), 3);
    }
}
