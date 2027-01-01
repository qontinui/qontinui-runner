//! Is an error to be reported now? Decided from what coord last said about it,
//! what this build contains a fix for, and whether the error came back.
//!
//! Pure. Times are compared on coord's clock.

use chrono::{DateTime, Duration, Utc};
use qontinui_types::runner_error_triage::{Answer, OutcomeKind, Status, RUNNER_REPO};
use serde::{Deserialize, Serialize};

use super::fixes::{self, Mark};
use super::ledger::{Build, Entry, FixFailed, Tally};

/// An answered error that goes on is not reported again before this.
const QUIET: Duration = Duration::days(14);
/// A fix in coord or the web console is deployed this long after it landed.
const DEPLOYED_AFTER: Duration = Duration::days(1);

/// coord's last answer, and how far this computer's clock was off then.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Known {
    pub read_at: DateTime<Utc>,
    pub ahead_secs: i64,
    pub status: Status,
}

impl Known {
    pub fn new(status: Status, read_at: DateTime<Utc>) -> Self {
        Self {
            read_at,
            ahead_secs: (status.as_of - read_at).num_seconds(),
            status,
        }
    }

    /// A time of this computer on coord's clock.
    pub fn on_coords_clock(&self, at: DateTime<Utc>) -> DateTime<Utc> {
        at + Duration::seconds(self.ahead_secs)
    }

    pub fn on_our_clock(&self, at: DateTime<Utc>) -> DateTime<Utc> {
        at - Duration::seconds(self.ahead_secs)
    }
}

/// Why an error is reported.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Why {
    /// Nobody has answered it yet.
    New,
    /// This build contains the fix the last answer names.
    FixFailed(String),
    /// It goes on after the last answer.
    Again,
    /// Somebody pressed the button.
    Asked,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Standing {
    /// coord did not say, or was not read: nothing is sent.
    Unknown,
    /// Reported, and not answered yet.
    Open,
    /// The fix is on main and not known to be in this build.
    FixedLater,
    /// Seen again, and not reported before then.
    QuietUntil(DateTime<Utc>),
    /// Answered, and not seen since.
    Answered,
    /// Not seen since the fix is there: in this build, or from that time on in
    /// something the runner talks to.
    Fixed(Option<DateTime<Utc>>),
    /// To be reported, once it was seen often enough.
    Report(Why),
}

pub fn standing(
    entry: &Entry,
    known: Option<&Known>,
    build: &Build,
    marks: &[Mark],
    now: DateTime<Utc>,
) -> Standing {
    let Some((known, errors)) = known.and_then(|k| Some((k, k.status.errors.as_ref()?))) else {
        return Standing::Unknown;
    };
    // Reported since coord was last read.
    if entry.reported_at.is_some_and(|at| at > known.read_at) {
        return Standing::Open;
    }
    let error = errors.iter().find(|error| error.sig == entry.sig);
    match error {
        Some(error) if error.open => return Standing::Open,
        None if known.status.truncated => return Standing::Unknown,
        _ => {}
    }
    // coord forgets an answer after 60 days, this runner does not.
    let Some(answer) = error
        .and_then(|error| error.answer.as_ref())
        .or(entry.answer.as_ref())
    else {
        return Standing::Report(Why::New);
    };

    // A crash of an earlier build says nothing about what this one does.
    let ours = |tally: &&Tally| tally.build.id == build.id;
    let seen = entry.sendable.as_ref().filter(ours);
    let seen = seen.map(|tally| known.on_coords_clock(tally.last_seen));
    match fix(
        answer,
        &known.status,
        build,
        marks,
        entry.fix_failed.as_ref(),
    ) {
        // It was in this build from the first second on, so the time of the
        // answer does not matter.
        Fix::Here(fix) if seen.is_some() => return Standing::Report(Why::FixFailed(fix)),
        Fix::Here(_) => return Standing::Fixed(None),
        Fix::Later => return Standing::FixedLater,
        Fix::Unknown => return Standing::Unknown,
        Fix::DeployedAt(at) => {
            return match seen {
                Some(seen) if seen > at => Standing::Report(Why::Again),
                Some(seen) if seen > answer.at && known.on_coords_clock(now) < at => {
                    Standing::QuietUntil(known.on_our_clock(at))
                }
                _ => Standing::Fixed(Some(known.on_our_clock(at))),
            }
        }
        Fix::None => {}
    }
    let until = answer.at + QUIET;
    match seen {
        Some(seen) if seen > answer.at => {
            if known.on_coords_clock(now) < until {
                Standing::QuietUntil(known.on_our_clock(until))
            } else {
                Standing::Report(Why::Again)
            }
        }
        _ => Standing::Answered,
    }
}

enum Fix {
    /// In this build, by its name.
    Here(String),
    /// On main, and not known to be in this build.
    Later,
    /// In something the runner talks to, which runs it from then on.
    DeployedAt(DateTime<Utc>),
    /// coord could not read whether it landed.
    Unknown,
    /// None that could have changed anything yet.
    None,
}

fn fix(
    answer: &Answer,
    status: &Status,
    build: &Build,
    marks: &[Mark],
    failed: Option<&FixFailed>,
) -> Fix {
    if answer.outcome != Some(OutcomeKind::FixProposed) {
        return Fix::None;
    }
    // One build says only once that a fix did not work.
    let in_this_build = |name: &str| match failed {
        Some(failed) if failed.fix == name && failed.build_id == build.id => Fix::None,
        _ => Fix::Here(name.to_owned()),
    };
    if let Some(mark) = &answer.mark {
        let listed = status.marks_on_main.as_ref();
        return match listed.map(|names| names.contains(mark)).or(answer.landed) {
            _ if fixes::contains(marks, mark) => in_this_build(mark),
            Some(true) => Fix::Later,
            Some(false) => Fix::None,
            None => Fix::Unknown,
        };
    }
    let elsewhere = answer
        .repo
        .as_deref()
        .is_some_and(|repo| !repo.eq_ignore_ascii_case(RUNNER_REPO));
    if !elsewhere {
        return match (answer.already_landed, &answer.commit, answer.in_build) {
            (true, Some(commit), Some(true)) => in_this_build(commit),
            (true, ..) => Fix::Later,
            _ => Fix::None,
        };
    }
    match answer.landed_at {
        Some(at) if at > answer.at => Fix::DeployedAt(at + DEPLOYED_AFTER),
        _ => Fix::None,
    }
}

#[cfg(test)]
#[path = "standing_tests.rs"]
mod tests;
