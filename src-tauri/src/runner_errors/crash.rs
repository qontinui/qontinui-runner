//! Errors the runner could not list itself, because it ended in them.
//!
//! A panic leaves a crash file, which [`import`] reads at the next start. A
//! crash without a panic leaves nothing; what the next start can still find out
//! about it arrives through [`ended`].

use std::collections::BTreeSet;
use std::io::ErrorKind;
use std::path::Path;

use chrono::{DateTime, Duration, Utc};

use super::capture::panic;
use super::kind::{Facts, Failure, Kind};
use super::ledger::{Build, Entry, Ledger, Sendable, Sighting, Source, Telemetry};

/// A panic so close to a noted crash is that crash.
const SAME_END: Duration = Duration::minutes(1);

/// The target of an end that only the next start noted.
const NOTED_LATER: &str = "crash";

/// At the first look only crash files of this age are read.
const FIRST_LOOK: Duration = Duration::days(7);

/// What a crash file says of its build.
const COMMIT_PREFIX: &str = "Git-Sha:";
const BUILD_PREFIX: &str = "Build-Id:";
const DIRTY_PREFIX: &str = "Dirty:";

/// The lines a crash file says its build in.
pub fn build_lines() -> String {
    let build = Build::running();
    format!(
        "{COMMIT_PREFIX} {}\n{BUILD_PREFIX} {}\n{DIRTY_PREFIX} {}",
        build.commit, build.id, !build.clean
    )
}

/// Read the crash files that were not read yet; when it is the `first` look at
/// them, only those of the last week. Returns whether the list changed.
pub fn import(list: &mut Ledger, dir: &Path, first: bool, now: DateTime<Utc>) -> bool {
    let files = match dir.read_dir() {
        Ok(files) => files,
        Err(e) => {
            if e.kind() != ErrorKind::NotFound {
                tracing::warn!("runner_errors: {} could not be read: {e}", dir.display());
            }
            return false;
        }
    };
    let mut names: BTreeSet<String> = files
        .flatten()
        .filter_map(|file| file.file_name().into_string().ok())
        .filter(|name| name.starts_with("crash_") && name.ends_with(".txt"))
        .collect();
    let mut too_old = 0;
    let new: Vec<String> = names.difference(&list.crash_files).cloned().collect();
    for name in new {
        let text = match std::fs::read(dir.join(&name)) {
            Ok(text) => text,
            Err(e) => {
                tracing::warn!("runner_errors: {name} is read at the next start: {e}");
                names.remove(&name);
                continue;
            }
        };
        let Some(crash) = Crash::read(&String::from_utf8_lossy(&text)) else {
            continue;
        };
        if first && now - crash.at > FIRST_LOOK {
            too_old += 1;
            continue;
        }
        let may = sendable(list.telemetry, crash.at, crash.build.as_ref());
        let sighting = Sighting {
            source: Source::Crash,
            ..panic(
                &crash.file,
                crash.line,
                &crash.message,
                crash.at,
                crash.build.unwrap_or_else(unknown_build),
                may,
            )
        };
        list.see(sighting, now);
    }
    if too_old > 0 {
        tracing::info!("runner_errors: {too_old} crash files older than seven days were left out");
    }
    let changed = list.crash_files != names;
    list.crash_files = names;
    changed
}

/// Decided by what the switch said when it crashed, as far as that is known.
fn sendable(telemetry: Option<Telemetry>, at: DateTime<Utc>, build: Option<&Build>) -> Sendable {
    match (build, telemetry) {
        (None, _) => Sendable::Never,
        (Some(build), _) if !build.clean => Sendable::Never,
        (_, None) => Sendable::NotYetKnown,
        (_, Some(said)) if said.allowed && said.since <= at => Sendable::Yes,
        _ => Sendable::Never,
    }
}

fn unknown_build() -> Build {
    Build {
        version: String::new(),
        commit: String::new(),
        id: String::new(),
        clean: false,
    }
}

#[derive(Debug, PartialEq)]
struct Crash {
    at: DateTime<Utc>,
    build: Option<Build>,
    file: String,
    line: Option<u32>,
    message: String,
}

impl Crash {
    /// `None`: not the file of a panic.
    fn read(text: &str) -> Option<Self> {
        let after = |prefix: &str| {
            let mut lines = text
                .lines()
                .take_while(|line| !line.starts_with("=== PANIC"));
            lines.find_map(|line| Some(line.strip_prefix(prefix)?.trim().to_owned()))
        };
        if after("Kind:").is_some() {
            return None;
        }
        let section = |name: &str, next: &str| {
            let (_, rest) = text.split_once(name)?;
            Some(rest.split_once(next)?.0.trim())
        };
        let place = section("=== PANIC LOCATION ===", "=== PANIC MESSAGE ===")?;
        // `file:line:column`, where the file can be `C:\…`
        let mut parts = place.rsplitn(3, ':');
        let (_, line, file) = (parts.next(), parts.next(), parts.next());
        Some(Self {
            at: DateTime::parse_from_rfc3339(&after("Timestamp:")?)
                .ok()?
                .to_utc(),
            build: after(COMMIT_PREFIX)
                .zip(after(BUILD_PREFIX))
                .map(|(commit, id)| Build {
                    version: after("Version:").unwrap_or_default(),
                    commit,
                    id,
                    clean: after(DIRTY_PREFIX).as_deref() == Some("false"),
                }),
            file: file.unwrap_or(place).to_owned(),
            line: line.and_then(|n| n.parse().ok()),
            message: section("=== PANIC MESSAGE ===", "=== ENVIRONMENT ===")?.to_owned(),
        })
    }
}

/// How the run before this one ended, when it did not stop cleanly.
#[derive(Debug, Clone)]
pub struct Ended {
    /// When that run began, and when this one found that it had ended.
    pub began: DateTime<Utc>,
    pub found: DateTime<Utc>,
    pub build: Option<Build>,
    /// Code and time of the newest crash the system has noted.
    pub exception: Option<(String, DateTime<Utc>)>,
    /// An allocation failed, and that was the run's last word.
    pub allocation_failed: bool,
}

/// Put the end of the run before into the list, unless a panic that is there
/// already was that end.
pub fn ended(list: &mut Ledger, end: Ended, now: DateTime<Utc>) {
    let during = |at: &DateTime<Utc>| (end.began..=end.found).contains(at);
    // The newest event the system has can be older than the run that died.
    let exception = end.exception.filter(|(_, at)| during(at));
    let was_the_end = |entry: &Entry| {
        let at = entry.seen.last_seen;
        during(&at)
            && match entry.source {
                // Its crash file. What the next start notes instead can carry
                // the time of that start, and is the end of the run before it.
                Source::Crash => entry.target != NOTED_LATER,
                // that run lived on, if only for a moment
                Source::Panic => exception
                    .as_ref()
                    .is_some_and(|(_, died)| (*died - at).abs() <= SAME_END),
                Source::Log | Source::Window => false,
            }
    };
    // A run that could not write its marker leaves the same crash to the next.
    let noted = |entry: &Entry| {
        entry.target == NOTED_LATER
            && exception
                .as_ref()
                .is_some_and(|(_, died)| *died == entry.seen.last_seen)
    };
    let known = |entry: &Entry| was_the_end(entry) || noted(entry);
    if list.died_of_panic.as_ref().is_some_and(during) || list.entries().iter().any(known) {
        return;
    }
    let at = exception.as_ref().map_or(end.found, |(_, at)| *at);
    let facts = Facts {
        exception_code: exception.and_then(|(code, _)| exception_code(&code)),
        failures: end
            .allocation_failed
            .then_some(Failure::AllocationFailed)
            .into_iter()
            .collect(),
        ..Facts::default()
    };
    if facts == Facts::default() {
        list.unclean_end = Some(end.found);
        return;
    }
    let sighting = Sighting {
        source: Source::Crash,
        target: NOTED_LATER.to_owned(),
        file: String::new(),
        line: None,
        frames: Vec::new(),
        text: String::new(),
        about: None,
        kind: Kind::crash(facts),
        at,
        sendable: sendable(list.telemetry, at, end.build.as_ref()),
        build: end.build.unwrap_or_else(unknown_build),
    };
    list.see(sighting, now);
}

/// `0xc0000005`, however the system wrote it.
fn exception_code(raw: &str) -> Option<String> {
    let raw = raw.trim().to_lowercase();
    let digits = raw.strip_prefix("0x").unwrap_or(&raw);
    let code = u32::from_str_radix(digits, 16).ok()?;
    Some(format!("0x{code:08x}"))
}

#[cfg(test)]
#[path = "crash_tests.rs"]
mod tests;
