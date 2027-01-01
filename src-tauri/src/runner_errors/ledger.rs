//! What the runner remembers about its own errors: one [`Entry`] per error, in
//! one file per runner instance.
//!
//! Everything here is a plain change of a plain value, with the time passed in.
//! Who writes the file, and when, is the caller's.

use std::collections::{BTreeMap, BTreeSet};
use std::io;
use std::path::Path;

use chrono::{DateTime, Duration, NaiveDate, Utc};
use qontinui_types::runner_error_triage::Answer;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Deserializer, Serialize};
use serde_json::Value;
use uuid::Uuid;

use super::fixes::Mark;
use super::kind::{About, Class, Facts, Kind};
use super::standing::{standing, Known, Standing, Why};

const SCHEMA: u32 = 1;
/// Errors told apart per call; the rest share one entry per file.
const PER_CALL: usize = 5;
const ENTRIES_MAX: usize = 500;
/// A settled error not seen for this long no longer counts for its call.
const FREE_AFTER: Duration = Duration::days(7);
/// An `outside` error is reported once it was seen on this many days.
const OUTSIDE_DAYS: usize = 3;
/// Days remembered per tally.
const DAYS_MAX: usize = 60;
const SENT_PER_BURST: usize = 5;
const BURST: Duration = Duration::minutes(10);
const SENT_PER_DAY: usize = 40;
const RELATED_MAX: usize = 5;
/// One build sends a report coord refuses this often.
const TRIES: u32 = 2;
/// After so many attempts that did not reach coord, others go first.
const UNDELIVERED: u32 = 3;

/// How the runner met the error.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Source {
    Log,
    /// A panic the process survived.
    Panic,
    /// The crash file of an earlier process.
    Crash,
    Window,
}

/// The build that met an error.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Build {
    pub version: String,
    pub commit: String,
    pub id: String,
    /// Built from committed source, as its build script last saw it. Unknown
    /// counts as not clean.
    pub clean: bool,
}

impl Build {
    /// This process's own.
    pub fn running() -> Self {
        Self {
            version: env!("CARGO_PKG_VERSION").to_owned(),
            commit: env!("QONTINUI_GIT_COMMIT").to_owned(),
            id: env!("RUNNER_BUILD_ID").to_owned(),
            clean: env!("QONTINUI_GIT_DIRTY") == "false",
        }
    }
}

/// May this sighting go into a report?
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Sendable {
    Yes,
    /// Uncommitted source, or the Telemetry switch is off: not later either.
    Never,
    /// The switch has not been read yet: [`Ledger::telemetry_is`] decides.
    NotYetKnown,
}

/// One error, seen once.
#[derive(Debug, Clone)]
pub struct Sighting {
    pub source: Source,
    pub target: String,
    pub file: String,
    pub line: Option<u32>,
    /// Of a window error: places in the built files, innermost first.
    pub frames: Vec<String>,
    /// Shortened and without secrets, see [`super::kind::shortened`].
    pub text: String,
    pub about: Option<About>,
    pub kind: Kind,
    pub build: Build,
    pub at: DateTime<Utc>,
    pub sendable: Sendable,
}

/// How often, when, and by which build last.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Tally {
    pub count: u32,
    /// The newest [`DAYS_MAX`] days it was seen on.
    pub days: BTreeSet<NaiveDate>,
    pub first_seen: DateTime<Utc>,
    pub last_seen: DateTime<Utc>,
    /// Of the newest sighting, like the build.
    pub source: Source,
    pub line: Option<u32>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub frames: Vec<String>,
    pub build: Build,
}

impl Tally {
    fn new(sighting: &Sighting, at: DateTime<Utc>) -> Self {
        Self {
            count: 1,
            days: BTreeSet::from([at.date_naive()]),
            first_seen: at,
            last_seen: at,
            source: sighting.source,
            line: sighting.line,
            frames: sighting.frames.clone(),
            build: sighting.build.clone(),
        }
    }

    /// An older crash can be read after a newer error: the newest sighting
    /// says which build and place.
    fn join(&mut self, other: Self) {
        self.count = self.count.saturating_add(other.count);
        self.days.extend(other.days);
        while self.days.len() > DAYS_MAX {
            self.days.pop_first();
        }
        self.first_seen = self.first_seen.min(other.first_seen);
        if other.last_seen >= self.last_seen {
            self.last_seen = other.last_seen;
            self.source = other.source;
            self.line = other.line;
            self.frames = other.frames;
            self.build = other.build;
        }
    }

    fn add_to(self, place: &mut Option<Self>) {
        match place {
            Some(tally) => tally.join(self),
            None => *place = Some(self),
        }
    }

    fn times(&mut self) -> [&mut DateTime<Utc>; 2] {
        [&mut self.first_seen, &mut self.last_seen]
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Entry {
    pub sig: String,
    pub source: Source,
    /// Stays `defect` once one sighting was one.
    pub class: Class,
    /// The mark of the newest sighting.
    pub about: Option<About>,
    pub target: String,
    pub file: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub frames: Vec<String>,
    pub facts: Facts,
    /// It stands for all further errors of its file.
    #[serde(default)]
    pub more: bool,
    /// The newest wording.
    pub text: String,
    pub seen: Tally,
    /// What may go into the next report. Empty after a report: it counts what
    /// happened since.
    pub sendable: Option<Tally>,
    /// Seen before the Telemetry switch was first read.
    pub undecided: Option<Tally>,
    /// What the last report said, for one that is sent again on request.
    #[serde(default)]
    pub sent: Option<Tally>,
    /// coord did not take the last report.
    #[serde(default, deserialize_with = "or_none")]
    pub refused: Option<Refused>,
    /// Attempts in a row that did not reach coord.
    #[serde(skip)]
    pub undelivered: u32,
    pub reported_at: Option<DateTime<Utc>>,
    /// The newest answer coord told of. It is kept when coord has forgotten it.
    #[serde(default, deserialize_with = "or_none")]
    pub answer: Option<Answer>,
    /// When that was, on this computer's clock; `None` while a newer report
    /// waits for an answer.
    pub answered_at: Option<DateTime<Utc>>,
    /// The fix this runner has reported as one that did not work.
    #[serde(default)]
    pub fix_failed: Option<FixFailed>,
    /// Since when the fix the newest answer names is there.
    #[serde(default)]
    pub fixed_since: Option<FixedSince>,
    pub issue_opened_at: Option<DateTime<Utc>>,
}

/// What was written by another version and cannot be read is asked for again. It
/// must not cost the whole list.
fn or_none<'de, T: DeserializeOwned, D: Deserializer<'de>>(from: D) -> Result<Option<T>, D::Error> {
    Ok(serde_json::from_value(Value::deserialize(from)?).ok())
}

/// The same for a whole entry.
fn readable<'de, D: Deserializer<'de>>(from: D) -> Result<Vec<Entry>, D::Error> {
    let all = Vec::<Value>::deserialize(from)?;
    let read = all.into_iter().filter_map(|entry| {
        let read = serde_json::from_value(entry);
        read.inspect_err(|e| tracing::warn!("runner_errors: an entry was left out: {e}"))
            .ok()
    });
    Ok(read.collect())
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Refused {
    pub reason: String,
    pub build_id: String,
    pub times: u32,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FixFailed {
    /// Its mark, or the commit that was on main already.
    pub fix: String,
    /// The build that contains it.
    pub build_id: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FixedSince {
    /// The answer that names the fix.
    pub finding_id: Uuid,
    /// A later upgrade does not move it.
    pub at: DateTime<Utc>,
}

/// What the page says about an entry.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum State {
    /// Seen, and not due yet.
    Counting,
    /// Due, and not sent yet.
    Waiting,
    /// coord did not take the report.
    Refused,
    Reported,
    /// The fix is on main and not known to be in this build.
    FixedLater,
    /// The last answer still holds.
    Answered,
    /// Another check posts a finding about it.
    OwnCheck,
    /// Something the runner ran for the user failed.
    Relayed,
}

impl Entry {
    fn of(sighting: &Sighting, kind: Kind, more: bool, at: DateTime<Utc>) -> Self {
        Self {
            sig: kind.sig,
            source: sighting.source,
            class: kind.class,
            about: sighting.about,
            target: sighting.target.clone(),
            file: sighting.file.clone(),
            frames: sighting.frames.clone(),
            facts: kind.facts,
            more,
            text: sighting.text.clone(),
            seen: Tally::new(sighting, at),
            sendable: None,
            undecided: None,
            sent: None,
            refused: None,
            undelivered: 0,
            reported_at: None,
            answer: None,
            answered_at: None,
            fix_failed: None,
            fixed_since: None,
            issue_opened_at: None,
        }
    }

    pub fn state(&self, standing: &Standing) -> State {
        match (self.about, standing) {
            (Some(About::OwnFinding), _) => State::OwnCheck,
            (Some(About::Child), _) => State::Relayed,
            (None, Standing::Open) => State::Reported,
            (None, Standing::FixedLater) => State::FixedLater,
            (None, Standing::QuietUntil(_) | Standing::Answered | Standing::Fixed(_)) => {
                State::Answered
            }
            _ if self.refused.is_some() => State::Refused,
            _ if self.is_due() => State::Waiting,
            // its report was sent after coord was last read
            (None, Standing::Report(_) | Standing::Unknown) if self.reported_at.is_some() => {
                State::Reported
            }
            _ => State::Counting,
        }
    }

    /// See [`standing`].
    pub fn standing(
        &self,
        known: Option<&Known>,
        build: &Build,
        marks: &[Mark],
        now: DateTime<Utc>,
    ) -> Standing {
        standing(self, known, build, marks, now)
    }

    /// What a report would say: what was seen since the last one, or that again.
    pub fn last_tally(&self) -> Option<&Tally> {
        self.sendable.as_ref().or(self.sent.as_ref())
    }

    /// How often this build's report of it was refused.
    fn refusals(&self, build_id: &str) -> u32 {
        let by_us = self.refused.as_ref().filter(|r| r.build_id == build_id);
        by_us.map_or(0, |refused| refused.times)
    }

    /// Has it been seen often enough to be reported?
    pub fn is_due(&self) -> bool {
        self.about.is_none()
            && self.sendable.as_ref().is_some_and(|tally| {
                self.class == Class::Defect || tally.days.len() >= OUTSIDE_DAYS
            })
    }

    /// Nothing is left to be done about it.
    fn is_settled(&self) -> bool {
        self.about.is_some() || self.answered_at.is_some_and(|at| at >= self.seen.last_seen)
    }

    fn quiet_for(&self, long: Duration, now: DateTime<Utc>) -> bool {
        now - self.seen.last_seen >= long
    }

    /// The same `error!` call of the same build, about the same; in the window,
    /// the same place.
    fn same_call(&self, sighting: &Sighting) -> bool {
        self.target == sighting.target
            && self.file == sighting.file
            && self.about == sighting.about
            && self.seen.line == sighting.line
            && self.frames.first() == sighting.frames.first()
            && self.seen.build.id == sighting.build.id
    }
}

/// What the Telemetry switch last said, and since when.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Telemetry {
    pub allowed: bool,
    pub since: DateTime<Utc>,
}

/// The list was started anew, because the file could not be read.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Restarted {
    pub at: DateTime<Utc>,
    pub reason: String,
}

/// As long as the page tells of them, they count together.
const LEFT_OUT_SAID: Duration = Duration::days(7);

/// Entries another version wrote and this one cannot read. They are in a copy
/// of the file.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct LeftOut {
    pub at: DateTime<Utc>,
    pub entries: usize,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Ledger {
    schema: u32,
    /// Since when it records.
    pub since: DateTime<Utc>,
    pub restarted: Option<Restarted>,
    #[serde(default)]
    pub left_out: Option<LeftOut>,
    /// Lines that found the queue full, per day.
    pub lost: BTreeMap<NaiveDate, u32>,
    /// When the reports of the last day were sent.
    sent: Vec<DateTime<Utc>>,
    /// Crash files that were read in, by name.
    pub crash_files: BTreeSet<String>,
    /// When a run ended in a panic that is in the list.
    #[serde(default)]
    pub died_of_panic: Option<DateTime<Utc>>,
    /// When the runner last found that the run before had ended without a clean
    /// stop and nothing said why.
    #[serde(default)]
    pub unclean_end: Option<DateTime<Utc>>,
    /// `None`: it was never read.
    #[serde(default)]
    pub telemetry: Option<Telemetry>,
    /// What coord last said; `None`: it was never read.
    #[serde(default, deserialize_with = "or_none")]
    pub coord: Option<Known>,
    #[serde(deserialize_with = "readable")]
    entries: Vec<Entry>,
}

impl Ledger {
    pub fn new(now: DateTime<Utc>) -> Self {
        Self {
            schema: SCHEMA,
            since: now,
            restarted: None,
            left_out: None,
            lost: BTreeMap::new(),
            sent: Vec::new(),
            crash_files: BTreeSet::new(),
            died_of_panic: None,
            unclean_end: None,
            telemetry: None,
            coord: None,
            entries: Vec::new(),
        }
    }

    /// Nothing worth writing down.
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty() && self.lost.is_empty() && self.died_of_panic.is_none()
    }

    pub fn entries(&self) -> &[Entry] {
        &self.entries
    }

    pub fn get(&self, sig: &str) -> Option<&Entry> {
        self.entries.iter().find(|entry| entry.sig == sig)
    }

    pub fn get_mut(&mut self, sig: &str) -> Option<&mut Entry> {
        self.entries.iter_mut().find(|entry| entry.sig == sig)
    }

    /// Count one sighting. Returns the signature of the entry it went into, and
    /// whether that entry is new.
    pub fn see(&mut self, sighting: Sighting, now: DateTime<Utc>) -> (String, bool) {
        let at = sighting.at.min(now);
        let crowded = self.get(&sighting.kind.sig).is_none()
            && sighting.about != Some(About::OwnFinding)
            && self.told_apart(&sighting, now) >= PER_CALL;
        let kind = if crowded {
            Kind::more(&sighting.target, &sighting.file, sighting.about)
        } else {
            sighting.kind.clone()
        };
        let sig = kind.sig.clone();
        let tally = Tally::new(&sighting, at);

        let new = self.get(&sig).is_none();
        if new {
            self.make_room();
            self.entries
                .push(Entry::of(&sighting, kind.clone(), crowded, at));
        }
        let Some(entry) = self.get_mut(&sig) else {
            return (sig, new);
        };
        if !new {
            let newest = at >= entry.seen.last_seen;
            entry.seen.join(tally.clone());
            if kind.class == Class::Defect {
                entry.class = Class::Defect;
            }
            if newest {
                entry.about = sighting.about;
                entry.source = sighting.source;
                entry.frames = sighting.frames;
                entry.text = sighting.text;
            }
        }
        match sighting.sendable {
            // a report counts the runner's own errors
            _ if sighting.about.is_some() => {}
            Sendable::Yes => tally.add_to(&mut entry.sendable),
            Sendable::NotYetKnown => tally.add_to(&mut entry.undecided),
            Sendable::Never => {}
        }
        (sig, new)
    }

    /// The Telemetry switch has answered. What was seen before its first answer
    /// counts, or is never sent; while it is off nothing counts, and counting
    /// for reports starts anew when it is on again. Returns whether anything
    /// changed.
    pub fn telemetry_is(&mut self, allowed: bool, now: DateTime<Utc>) -> bool {
        let answered = self.telemetry.map(|t| t.allowed) == Some(allowed);
        if !answered {
            self.telemetry = Some(Telemetry {
                allowed,
                since: now,
            });
        }
        let mut changed = !answered;
        for entry in &mut self.entries {
            let undecided = entry.undecided.take();
            changed |= undecided.is_some();
            if !allowed {
                changed |= entry.sendable.take().is_some();
            } else if let Some(tally) = undecided {
                tally.add_to(&mut entry.sendable);
            }
        }
        changed
    }

    /// Take in what another process of this instance has seen.
    pub fn adopt(&mut self, other: Self) {
        self.died_of_panic = self.died_of_panic.max(other.died_of_panic);
        if let Some(left_out) = other.left_out {
            self.leave_out(left_out.entries, left_out.at);
        }
        for theirs in other.entries {
            let Some(ours) = self.get_mut(&theirs.sig) else {
                self.make_room();
                self.entries.push(theirs);
                continue;
            };
            if theirs.class == Class::Defect {
                ours.class = Class::Defect;
            }
            if theirs.seen.last_seen > ours.seen.last_seen {
                ours.about = theirs.about;
                ours.source = theirs.source;
                ours.frames = theirs.frames;
                ours.text = theirs.text;
            }
            ours.seen.join(theirs.seen);
            if let Some(tally) = theirs.sendable {
                tally.add_to(&mut ours.sendable);
            }
            if let Some(tally) = theirs.undecided {
                tally.add_to(&mut ours.undecided);
            }
        }
        for (day, lines) in other.lost {
            let ours = self.lost.entry(day).or_default();
            *ours = ours.saturating_add(lines);
        }
        self.crash_files.extend(other.crash_files);
    }

    fn told_apart(&self, sighting: &Sighting, now: DateTime<Utc>) -> usize {
        self.entries
            .iter()
            .filter(|e| !e.more && e.same_call(sighting))
            .filter(|e| !(e.is_settled() && e.quiet_for(FREE_AFTER, now)))
            .count()
    }

    /// Drop entries until one more fits: settled ones, then those that are not
    /// due, and only then a report that still waits. Of each group the one not
    /// seen for longest.
    fn make_room(&mut self) {
        while self.entries.len() >= ENTRIES_MAX {
            let least = self.entries.iter().enumerate().min_by_key(|(_, entry)| {
                let group = match (entry.is_settled(), entry.is_due()) {
                    (true, _) => 0,
                    (false, false) => 1,
                    (false, true) => 2,
                };
                (group, entry.seen.last_seen)
            });
            let Some((index, _)) = least else { return };
            self.entries.remove(index);
        }
    }

    /// Errors a report may name that were first seen within a minute of this one:
    /// usually one cause.
    pub fn same_minute(&self, sig: &str) -> Vec<String> {
        let Some(this) = self.get(sig) else {
            return Vec::new();
        };
        let apart = |other: &Entry| (other.seen.first_seen - this.seen.first_seen).abs();
        let mut near: Vec<_> = self
            .entries
            .iter()
            .filter(|e| e.sig != sig && e.about.is_none() && e.last_tally().is_some())
            .filter(|e| apart(e) <= Duration::minutes(1))
            .collect();
        near.sort_by_key(|e| (apart(e), e.sig.clone()));
        near.into_iter()
            .take(RELATED_MAX)
            .map(|e| e.sig.clone())
            .collect()
    }

    /// `None`: a report may be sent now. Else, when the next one may.
    pub fn next_report_at(&self, now: DateTime<Utc>) -> Option<DateTime<Utc>> {
        [(SENT_PER_BURST, BURST), (SENT_PER_DAY, Duration::days(1))]
            .into_iter()
            .filter_map(|(most, within)| {
                let nth_newest = self.sent.iter().rev().nth(most.checked_sub(1)?)?;
                let free = *nth_newest + within;
                (free > now).then_some(free)
            })
            .max()
    }

    /// The report to send now, if there is one. One that was refused goes to
    /// the end of the line, and one that never arrives, too: the next may.
    pub fn to_report(
        &self,
        build: &Build,
        marks: &[Mark],
        now: DateTime<Utc>,
    ) -> Option<(String, Why)> {
        let due = self.entries.iter().filter_map(|entry| {
            let refusals = entry.refusals(&build.id);
            if !entry.is_due() || refusals >= TRIES {
                return None;
            }
            match entry.standing(self.coord.as_ref(), build, marks, now) {
                Standing::Report(why) => Some((refusals, entry, why)),
                _ => None,
            }
        });
        let place = |entry: &Entry| (entry.undelivered / UNDELIVERED, entry.seen.first_seen);
        due.min_by_key(|(refusals, entry, _)| (*refusals, place(entry)))
            .map(|(_, entry, why)| (entry.sig.clone(), why))
    }

    /// Remember what coord knows, and every answer in it.
    pub fn coord_said(&mut self, known: Known) {
        for error in known.status.errors.iter().flatten() {
            let Some(entry) = self.get_mut(&error.sig) else {
                continue;
            };
            if let Some(answer) = &error.answer {
                entry.answer = Some(answer.clone());
            }
            let answer = error.answer.as_ref().filter(|_| !error.open);
            entry.answered_at = answer.map(|answer| known.on_our_clock(answer.at));
        }
        self.coord = Some(known);
    }

    /// Remember since when each fix is there.
    pub fn note_fixes(&mut self, build: &Build, marks: &[Mark], now: DateTime<Utc>) {
        let coord = self.coord.as_ref();
        for entry in &mut self.entries {
            let Standing::Fixed(at) = entry.standing(coord, build, marks, now) else {
                continue;
            };
            let Some(finding_id) = entry.answer.as_ref().map(|answer| answer.finding_id) else {
                continue;
            };
            let noted = entry.fixed_since.as_ref().map(|fixed| fixed.finding_id);
            if noted != Some(finding_id) {
                let at = at.unwrap_or(now);
                entry.fixed_since = Some(FixedSince { finding_id, at });
            }
        }
    }

    fn count_as_sent(&mut self, now: DateTime<Utc>) {
        self.sent.retain(|at| now - *at < Duration::days(1));
        self.sent.push(now);
    }

    /// coord has taken the report of `sig`.
    pub fn reported(&mut self, sig: &str, why: &Why, build_id: &str, now: DateTime<Utc>) {
        self.count_as_sent(now);
        if let Some(entry) = self.get_mut(sig) {
            entry.reported_at = Some(now);
            entry.answered_at = None;
            entry.refused = None;
            entry.undelivered = 0;
            if let Some(tally) = entry.sendable.take() {
                entry.sent = Some(tally);
            }
            if let Why::FixFailed(fix) = why {
                entry.fix_failed = Some(FixFailed {
                    fix: fix.clone(),
                    build_id: build_id.to_owned(),
                });
            }
        }
    }

    /// coord, or the contract, found something wrong with the report of `sig`.
    pub fn refused(&mut self, sig: &str, reason: String, build_id: &str, now: DateTime<Utc>) {
        self.count_as_sent(now);
        if let Some(entry) = self.get_mut(sig) {
            entry.refused = Some(Refused {
                reason,
                build_id: build_id.to_owned(),
                times: entry.refusals(build_id) + 1,
            });
        }
    }

    /// The report of `sig` did not reach coord.
    pub fn undelivered(&mut self, sig: &str) {
        if let Some(entry) = self.get_mut(sig) {
            entry.undelivered += 1;
        }
    }

    pub fn last_report_at(&self) -> Option<DateTime<Utc>> {
        self.entries.iter().filter_map(|e| e.reported_at).max()
    }

    pub fn lose(&mut self, lines: u32, now: DateTime<Utc>) {
        let today = self.lost.entry(now.date_naive()).or_default();
        *today = today.saturating_add(lines);
        while self.lost.len() > DAYS_MAX {
            self.lost.pop_first();
        }
    }

    // -------------------------------------------------------------- the file

    /// Read the list. A file that is no list is moved aside, so that the next
    /// write does not destroy it, and the list starts empty and says so. An
    /// error: the file is still there and may be whole, so nothing may be
    /// written in its place.
    pub fn load(path: &Path, now: DateTime<Utc>) -> io::Result<Self> {
        let aside = path.with_extension(format!("json.unreadable-{}", now.timestamp()));
        let reason = match std::fs::read(path) {
            Ok(bytes) => match Self::parse(&bytes) {
                Ok((mut ledger, unread)) => {
                    ledger.no_later_than(now);
                    if unread > 0 {
                        if let Err(e) = std::fs::copy(path, &aside) {
                            let _ = std::fs::remove_file(&aside);
                            return Err(e);
                        }
                        ledger.leave_out(unread, now);
                    }
                    return Ok(ledger);
                }
                Err(reason) => reason,
            },
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Self::new(now)),
            Err(e) => return Err(e),
        };
        std::fs::rename(path, &aside)?;
        tracing::warn!(
            "runner_errors: {} could not be read ({reason}); the list starts anew; moved to {}",
            path.display(),
            aside.display(),
        );
        Ok(Self {
            restarted: Some(Restarted { at: now, reason }),
            ..Self::new(now)
        })
    }

    /// Some entries could not be read.
    pub fn leave_out(&mut self, entries: usize, now: DateTime<Utc>) {
        let before = self.left_out.filter(|l| now - l.at < LEFT_OUT_SAID);
        self.left_out = Some(LeftOut {
            at: before.map_or(now, |l| l.at.max(now)),
            entries: entries + before.map_or(0, |l| l.entries),
        });
    }

    /// The list, and how many of its entries could not be read.
    pub fn parse(bytes: &[u8]) -> Result<(Self, usize), String> {
        let json: Value = serde_json::from_slice(bytes).map_err(|e| e.to_string())?;
        let written = json["entries"].as_array().map_or(0, Vec::len);
        let ledger: Self = serde_json::from_value(json).map_err(|e| e.to_string())?;
        if ledger.schema == SCHEMA {
            let unread = written - ledger.entries.len();
            Ok((ledger, unread))
        } else {
            Err(format!("schema {} is not {SCHEMA}", ledger.schema))
        }
    }

    pub fn save(&self, path: &Path) -> io::Result<()> {
        let bytes = serde_json::to_vec(self).map_err(io::Error::other)?;
        qontinui_runner_lib::fs_atomic::atomic_write(path, &bytes)
    }

    /// The clock was set back since: a time in the future counts as now.
    fn no_later_than(&mut self, now: DateTime<Utc>) {
        let tallies = self.entries.iter_mut().flat_map(|entry| {
            let own = [
                &mut entry.reported_at,
                &mut entry.answered_at,
                &mut entry.issue_opened_at,
            ];
            let fixed = entry.fixed_since.as_mut().map(|fixed| &mut fixed.at);
            let tallies = [
                entry.sendable.as_mut(),
                entry.undecided.as_mut(),
                entry.sent.as_mut(),
            ];
            entry
                .seen
                .times()
                .into_iter()
                .chain(own.into_iter().flatten())
                .chain(fixed)
                .chain(tallies.into_iter().flatten().flat_map(Tally::times))
        });
        for time in tallies.chain(&mut self.sent).chain([&mut self.since]) {
            *time = (*time).min(now);
        }
    }
}

#[cfg(test)]
#[path = "ledger_tests.rs"]
mod tests;
