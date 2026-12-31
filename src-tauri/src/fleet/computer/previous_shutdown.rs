//! How the machine's previous boot ended: the `previous_shutdown*`,
//! `last_seen_before` and `ended_boots*` keys of a `reboot` event (plan
//! `2026-12-31-devops-a-machine-crash-is-reported-as-an-ordinary-reboot-so-a-crashing-server-raises-no-alert`,
//! Phase 1), plus the carrier of its `hardware` key ([`super::hardware_errors`]).
//!
//! ## Where the answer comes from
//!
//! The machine's own records, read once, before the pure `events::derive`,
//! and only on a tick that detects a reboot ([`collect`]):
//!
//! * **Linux** — `last -x --time-format iso`. Boots and shutdowns are never
//!   paired by comparing times: a machine whose clock was wrong at boot
//!   records its start out of order. What pairs them depends on the tool that
//!   answers to `last`, so it is asked first ([`LastTool`]):
//!   * `wtmpdb` (Debian 13) sorts its rows by start time and prints each boot's
//!     own end. A time that is also a `shutdown` row is `clean`, the word
//!     `crash` is a `crash`, and an end that contradicts the starts around it
//!     makes the boots on both sides `unknown`.
//!   * util-linux prints the records newest first in the order they were
//!     appended, which no clock changes. A shutdown between two boot rows is
//!     `clean`, none is a `crash`. A boot row's end column there is the newest
//!     shutdown read so far, whichever boot it ended, and is not used.
//! * **Windows** — the System event log. Kernel-Power 41 or EventLog 6008
//!   after a boot started says the one before it crashed; EventLog 6006 before
//!   it, and neither of those, says it was shut down. Kernel-General 12 names
//!   the boots this runner did not observe itself.
//! * **A WSL guest** — `unknown`: a guest stopped by its host is not a crash.
//!
//! The records hold no boot id, so a boot is found by its start time, within
//! [`BOOTED_AT_TOLERANCE_SECS`] — the tolerance that also decides whether two
//! `booted_at` readings are one boot.
//!
//! `clean` says the shutdown STARTED: `wtmpdb` and systemd write the record
//! before the last services stop, so a machine that hung after that and was
//! power-cycled reads `clean` on Linux.
//!
//! Debian rotates `wtmp.db` once a year, and the new file holds nothing about
//! the boot that was running: `wtmpdb shutdown` finds no entry to close, so
//! neither that boot's crash nor its clean end is ever recorded. That is
//! `previous_boot_not_recorded`, unless the host records its boot again after
//! the rotation.
//!
//! ## `unknown` is an answer
//!
//! coord keeps the first copy of an event, so nothing read later can correct
//! it. Every failed, empty or ambiguous read is `unknown` with its reason, and
//! a failed read costs those keys, never the event.

use std::path::PathBuf;
use std::time::Duration;

use chrono::{DateTime, Utc};
use serde_json::{json, Value};
use tokio::io::AsyncReadExt;

use super::events::{
    parse_ts, reboot_detected, rfc3339, ComputerObs, ObsInput, BOOTED_AT_TOLERANCE_SECS,
};
use super::hardware_errors;

/// Bound on one attempt at reading the machine's records, and on reading the
/// hardware summary. The tick runs inline in the sampler loop, and this
/// happens at most once per reboot.
pub(crate) const READ_TIMEOUT: Duration = Duration::from_secs(10);

/// Attempts at reading the records. No later tick reads them again, and the
/// first read often runs while the machine is still starting up.
const READ_ATTEMPTS: usize = 2;
/// Between them, so a read that failed at once does not fail the same way.
const RETRY_PAUSE: Duration = Duration::from_secs(1);

/// `ended_boots` lists boots whose successor started this recently.
const ENDED_BOOTS_WINDOW_SECS: i64 = 7 * 24 * 3600;
/// Most entries `ended_boots` carries (the wire contract's bound).
const MAX_ENDED_BOOTS: usize = 20;

/// Boot rows this close together are one boot written twice (the unit that
/// writes the record was restarted), not two boots.
const SAME_BOOT_SECS: i64 = 5;

/// Most output accepted from the records' program; more is a failed read.
const MAX_OUTPUT_BYTES: u64 = 8 * 1024 * 1024;

/// How far a row may lie on the wrong side of a boot's start. A boot's start
/// is `now - uptime` on a clock that began at the RTC's whole seconds, so the
/// shutdown before a fast restart can read a little later than the start.
const BOUNDARY_SLACK_SECS: i64 = 10;

/// How a boot ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum End {
    Clean,
    Crash,
    Unknown,
}

impl End {
    fn as_str(self) -> &'static str {
        match self {
            End::Clean => "clean",
            End::Crash => "crash",
            End::Unknown => "unknown",
        }
    }
}

/// Why the previous boot's end is `unknown`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Reason {
    WslGuest,
    ToolMissing,
    ReadFailed,
    TimedOut,
    NoRecords,
    BootNotMatched,
    /// The records begin after the previous boot started.
    PreviousBootNotRecorded,
    CurrentBootNotRecorded,
    NoShutdownEvidence,
}

impl Reason {
    fn as_str(self) -> &'static str {
        match self {
            Reason::WslGuest => "wsl_guest",
            Reason::ToolMissing => "tool_missing",
            Reason::ReadFailed => "read_failed",
            Reason::TimedOut => "timed_out",
            Reason::NoRecords => "no_records",
            Reason::BootNotMatched => "boot_not_matched",
            Reason::PreviousBootNotRecorded => "previous_boot_not_recorded",
            Reason::CurrentBootNotRecorded => "current_boot_not_recorded",
            Reason::NoShutdownEvidence => "no_shutdown_evidence",
        }
    }
}

/// Which records answered.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Source {
    Wtmp,
    WindowsEventLog,
}

impl Source {
    fn as_str(self) -> &'static str {
        match self {
            Source::Wtmp => "wtmp",
            Source::WindowsEventLog => "windows_event_log",
        }
    }
}

/// One boot that ended, as the records show it.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct EndedBoot {
    booted_at: DateTime<Utc>,
    next_booted_at: DateTime<Utc>,
    end: End,
}

/// What a `reboot` event says about the boots before this one.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct RebootFacts {
    end: End,
    /// `None` when no records were read.
    source: Option<Source>,
    /// `Some` exactly when `end` is [`End::Unknown`].
    reason: Option<Reason>,
    ended_boots: Vec<EndedBoot>,
    ended_boots_truncated: bool,
    hardware: Value,
}

impl RebootFacts {
    fn unknown(source: Option<Source>, reason: Reason) -> Self {
        Self {
            end: End::Unknown,
            source,
            reason: Some(reason),
            ended_boots: Vec::new(),
            ended_boots_truncated: false,
            hardware: hardware_errors::unknown("not_supported"),
        }
    }

    /// A WSL guest's: nothing is read, inside it or from its host.
    pub(crate) fn wsl_guest() -> Self {
        Self::unknown(None, Reason::WslGuest)
    }

    /// Add the event's keys to its detail. `None` (a caller that read
    /// nothing on a reboot tick) is a failed read, never a missing key. PURE.
    pub(crate) fn add_to_detail(facts: Option<&Self>, last_seen_at: Option<&str>, d: &mut Value) {
        let unread;
        let f = match facts {
            Some(f) => f,
            None => {
                unread = Self {
                    hardware: hardware_errors::unknown("unreadable"),
                    ..Self::unknown(None, Reason::ReadFailed)
                };
                &unread
            }
        };
        d["previous_shutdown"] = json!(f.end.as_str());
        d["previous_shutdown_source"] = json!(f.source.map(Source::as_str));
        d["previous_shutdown_reason"] = json!(f.reason.map(Reason::as_str));
        d["last_seen_before"] = json!(last_seen_at.and_then(parse_ts).map(rfc3339));
        d["ended_boots"] = f
            .ended_boots
            .iter()
            .map(|b| {
                json!({
                    "booted_at": rfc3339(b.booted_at),
                    "next_booted_at": rfc3339(b.next_booted_at),
                    "end": b.end.as_str(),
                })
            })
            .collect();
        d["ended_boots_truncated"] = json!(f.ended_boots_truncated);
        d["hardware"] = f.hardware.clone();
    }
}

// ---------------------------------------------------------------------------
// The records, parsed
// ---------------------------------------------------------------------------

/// What a boot's own row says about its end.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RowEnd {
    /// `wtmpdb`: the time printed as this boot's end.
    At(DateTime<Utc>),
    /// util-linux: a shutdown row lies between it and the next boot.
    Shutdown,
    Crash,
    /// Still running, or nothing readable, or (Windows) nothing at all.
    Unsaid,
}

/// One boot row.
#[derive(Debug, Clone, Copy, PartialEq)]
struct BootRow {
    at: DateTime<Utc>,
    end: RowEnd,
    /// A systemd soft-reboot: user space restarted under a kernel (and boot
    /// id) that kept running, so it continues the boot before it.
    soft: bool,
}

/// The rows of the machine's records that say when it started and stopped.
#[derive(Debug, Clone, PartialEq, Default)]
struct Records {
    boots: Vec<BootRow>,
    /// `boots` is in the order the records were written, oldest first
    /// (util-linux). Else only the times order it.
    in_written_order: bool,
    shutdowns: Vec<DateTime<Utc>>,
    /// Windows only: "the previous shutdown was unexpected", logged by the
    /// boot AFTER the one that crashed.
    crash_reports: Vec<DateTime<Utc>>,
}

/// `2026-12-31T07:51:30+0100` (`wtmpdb`) or `…+01:00` (util-linux).
fn parse_iso(s: &str) -> Option<DateTime<Utc>> {
    DateTime::parse_from_str(s, "%Y-%m-%dT%H:%M:%S%z")
        .ok()
        .map(|t| t.with_timezone(&Utc))
        .or_else(|| parse_ts(s))
}

/// Parse `wtmpdb`'s `last -x --time-format iso`. `None` when a boot or shutdown row has
/// no readable start: judging without the row could mis-pair the others. PURE.
fn parse_wtmpdb(text: &str) -> Option<Records> {
    let mut r = Records::default();
    for line in text.lines() {
        let cols: Vec<&str> = line.split_whitespace().collect();
        let (boot, soft) = match cols.get(..3) {
            Some(["reboot", "system", "boot"]) => (true, false),
            Some(["s-reboot" | "soft-reboot", "system", "boot"]) => (true, true),
            Some(["shutdown", "system", "down"]) => (false, false),
            _ => continue,
        };
        // `<start> - <end>`: the end must never stand in for the start.
        let mut parts = cols.splitn(2, |c| *c == "-");
        let at = parts.next()?.iter().find_map(|c| parse_iso(c))?;
        if !boot {
            r.shutdowns.push(at);
            continue;
        }
        let end = match parts.next().and_then(<[&str]>::first) {
            Some(&"crash") => RowEnd::Crash,
            Some(c) => parse_iso(c).map_or(RowEnd::Unsaid, RowEnd::At),
            None => RowEnd::Unsaid,
        };
        r.boots.push(BootRow { at, end, soft });
    }
    Some(r)
}

/// Parse util-linux's `last -x --time-format iso`: the records newest first,
/// so what lies between two boot rows was written between those boots. PURE.
fn parse_util_linux(text: &str) -> Records {
    let mut boots = Vec::new();
    // The rows read since the newer boot row; before the first one there is
    // no newer boot, and the running one has no end.
    let mut newer_boot = false;
    let (mut shutdown, mut unreadable) = (false, false);
    for line in text.lines() {
        let cols: Vec<&str> = line.split_whitespace().collect();
        if cols.is_empty() {
            continue;
        }
        let start = cols
            .iter()
            .take_while(|c| **c != "-")
            .find_map(|c| parse_iso(c));
        let Some(at) = start else {
            unreadable = true;
            continue;
        };
        match cols.as_slice() {
            ["reboot", "system", "boot", ..] => {
                let end = match (newer_boot, unreadable, shutdown) {
                    (false, ..) | (_, true, _) => RowEnd::Unsaid,
                    (_, _, true) => RowEnd::Shutdown,
                    _ => RowEnd::Crash,
                };
                boots.push(BootRow {
                    at,
                    end,
                    soft: false,
                });
                (newer_boot, shutdown, unreadable) = (true, false, false);
            }
            // Run level 0 is halt and 6 is reboot; `last` counts both.
            ["shutdown", "system", "down", ..] | ["runlevel", "(to", "lvl", "0)" | "6)", ..] => {
                shutdown = true;
            }
            _ => {}
        }
    }
    boots.reverse();
    Records {
        boots,
        in_written_order: true,
        ..Records::default()
    }
}

/// Which program answers to `last`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LastTool {
    Wtmpdb,
    UtilLinux,
}

/// Name the tool from its answer to `last --version`: util-linux says so and
/// exits 0; `wtmpdb` refuses the option and prints its own usage. Anything
/// else is not a tool whose rows are understood. PURE.
fn last_tool(version: &Output) -> Option<LastTool> {
    if version.success {
        version
            .stdout
            .starts_with("last from util-linux ")
            .then_some(LastTool::UtilLinux)
    } else {
        version
            .stderr
            .contains("Usage: wtmpdb ")
            .then_some(LastTool::Wtmpdb)
    }
}

/// Ends a complete [`EVENT_LOG_SCRIPT`] output, so a cut-off read is told
/// from an event log with nothing in it.
const EVENT_LOG_END: &str = "END";

/// Prints `<provider>|<id>|<UTC time>` per event, newest first and bounded,
/// then [`EVENT_LOG_END`]. "No events matched" is an answer; any other error
/// is exit 3.
#[cfg(any(windows, test))]
const EVENT_LOG_SCRIPT: &str = "\
    $ErrorActionPreference='Stop';\
    try {\
      Get-WinEvent -MaxEvents 1000 -FilterHashtable @{LogName='System'; \
        ProviderName='Microsoft-Windows-Kernel-Power','EventLog','Microsoft-Windows-Kernel-General'; \
        Id=12,41,6006,6008} | ForEach-Object {\
        $_.ProviderName + '|' + $_.Id + '|' + $_.TimeCreated.ToUniversalTime().ToString('o')\
      }\
    } catch {\
      if ($_.FullyQualifiedErrorId -notlike 'NoMatchingEventsFound*') { exit 3 }\
    };\
    'END'";

/// Parse [`EVENT_LOG_SCRIPT`]'s output. `None` when it is cut off or a line
/// does not parse. PURE.
fn parse_event_log(text: &str) -> Option<Records> {
    let mut r = Records::default();
    let mut lines = text.lines().map(str::trim).filter(|l| !l.is_empty());
    for line in lines.by_ref() {
        if line == EVENT_LOG_END {
            return Some(r);
        }
        let mut cols = line.split('|');
        let (provider, id, at) = (cols.next()?, cols.next()?, parse_ts(cols.next()?)?);
        match (provider, id) {
            ("Microsoft-Windows-Kernel-General", "12") => r.boots.push(BootRow::observed(at)),
            ("Microsoft-Windows-Kernel-Power", "41") | ("EventLog", "6008") => {
                r.crash_reports.push(at)
            }
            ("EventLog", "6006") => r.shutdowns.push(at),
            // The filter is a cross product of providers and ids.
            _ => {}
        }
    }
    None
}

// ---------------------------------------------------------------------------
// The judgement
// ---------------------------------------------------------------------------

impl BootRow {
    /// A start with nothing said about its end.
    fn observed(at: DateTime<Utc>) -> Self {
        Self {
            at,
            end: RowEnd::Unsaid,
            soft: false,
        }
    }
}

/// One boot in the records.
#[derive(Debug, Clone, Copy, PartialEq)]
struct Boot {
    at: DateTime<Utc>,
    end: RowEnd,
    /// The records hold more than one row for it.
    repeated: bool,
    /// The clock was wrong around it: a recorded end contradicts the starts.
    doubtful: bool,
}

fn secs_between(a: DateTime<Utc>, b: DateTime<Utc>) -> i64 {
    (b - a).num_seconds()
}

fn near(a: DateTime<Utc>, b: DateTime<Utc>) -> bool {
    secs_between(a, b).abs() <= BOOTED_AT_TOLERANCE_SECS
}

/// The boots, oldest first, rows of one boot folded together. PURE.
fn boots_in_order(records: &Records) -> Vec<Boot> {
    let mut rows = records.boots.clone();
    if !records.in_written_order {
        rows.sort_by_key(|r| r.at);
    }
    let mut boots: Vec<Boot> = Vec::new();
    for row in rows {
        match boots.last_mut() {
            // Its end is the end of the last user space it ran.
            Some(b) if row.soft => {
                b.doubtful |= matches!(b.end, RowEnd::At(t) if out_of_order(b.at, t, row.at));
                b.end = row.end;
            }
            None if row.soft => {}
            Some(b) if secs_between(b.at, row.at).abs() <= SAME_BOOT_SECS => b.repeated = true,
            _ => boots.push(Boot {
                at: row.at,
                end: row.end,
                repeated: false,
                doubtful: false,
            }),
        }
    }
    boots
}

/// Whether a shutdown at `t` cannot belong to what ran from `start` until
/// `next` started. PURE.
fn out_of_order(start: DateTime<Utc>, t: DateTime<Utc>, next: DateTime<Utc>) -> bool {
    t < start || secs_between(next, t) > BOUNDARY_SLACK_SECS
}

/// Mark the boots on both sides of every shutdown that its clock misplaced:
/// one before its own boot's start, one after the next boot's start, and one
/// that is no boot's end. PURE.
fn mark_doubtful(boots: &mut [Boot], records: &Records) {
    let mut doubt: Vec<usize> = Vec::new();
    for (i, b) in boots.iter().enumerate() {
        let RowEnd::At(t) = b.end else { continue };
        if t < b.at {
            doubt.extend([i.saturating_sub(1), i]);
        }
        if boots.get(i + 1).is_some_and(|n| out_of_order(t, t, n.at)) {
            doubt.extend([i, i + 1]);
        }
    }
    for s in &records.shutdowns {
        if !records.boots.iter().any(|r| r.end == RowEnd::At(*s)) {
            let after = boots.partition_point(|b| b.at <= *s);
            doubt.extend([after.saturating_sub(1), after]);
        }
    }
    for i in doubt {
        if let Some(b) = boots.get_mut(i) {
            b.doubtful = true;
        }
    }
}

impl Records {
    /// How boot `i` ended, given that boot `i + 1` followed it. `recorded`:
    /// the running boot is the newest one. PURE.
    fn end_of(
        &self,
        boots: &[Boot],
        i: usize,
        source: Source,
        recorded: bool,
    ) -> (End, Option<Reason>) {
        const NO_EVIDENCE: (End, Option<Reason>) = (End::Unknown, Some(Reason::NoShutdownEvidence));
        let (Some(boot), Some(next)) = (boots.get(i), boots.get(i + 1)) else {
            return NO_EVIDENCE;
        };
        if boot.repeated {
            return (End::Unknown, Some(Reason::BootNotMatched));
        }
        if source == Source::Wtmp {
            return match boot.end {
                _ if boot.doubtful => NO_EVIDENCE,
                RowEnd::Shutdown => (End::Clean, None),
                RowEnd::At(t) if self.shutdowns.contains(&t) => (End::Clean, None),
                // `wtmpdb` calls any boot with no end and a later start a
                // crash. With the running boot missing from its place, this
                // may BE the running boot, recorded under a wrong clock.
                RowEnd::Crash if recorded => (End::Crash, None),
                _ => NO_EVIDENCE,
            };
        }
        // The event log says nothing per boot, so its events are placed by
        // time, and two starts this close cannot be told apart.
        let previous = i.checked_sub(1).and_then(|p| boots.get(p));
        if near(boot.at, next.at) || previous.is_some_and(|p| near(p.at, boot.at)) {
            return (End::Unknown, Some(Reason::BootNotMatched));
        }
        let reported = self.crash_reports.iter().any(|t| {
            secs_between(next.at, *t) >= -BOUNDARY_SLACK_SECS
                && boots
                    .get(i + 2)
                    .is_none_or(|b| secs_between(b.at, *t) < -BOUNDARY_SLACK_SECS)
        });
        let shut_down = self.shutdowns.iter().any(|t| {
            secs_between(boot.at, *t) > BOUNDARY_SLACK_SECS
                && secs_between(next.at, *t) <= BOUNDARY_SLACK_SECS
        });
        match (reported, shut_down) {
            (true, _) => (End::Crash, None),
            (false, true) => (End::Clean, None),
            (false, false) => NO_EVIDENCE,
        }
    }
}

/// Whether every recorded boot started after the boot at `at` did. PURE.
fn begins_after(boots: &[Boot], at: Option<DateTime<Utc>>) -> bool {
    at.is_some_and(|at| boots.iter().all(|b| b.at > at && !near(b.at, at)))
}

/// Judge the previous boot — the one the last observation saw, started at
/// `previous_booted_at` — and every ended boot the records hold. PURE.
fn judge(
    mut records: Records,
    source: Source,
    previous_booted_at: Option<DateTime<Utc>>,
    booted_at: Option<DateTime<Utc>>,
    now: DateTime<Utc>,
) -> RebootFacts {
    if records == Records::default() {
        return RebootFacts::unknown(Some(source), Reason::NoRecords);
    }
    if source == Source::WindowsEventLog {
        // The two boots this runner observed are boots whether or not the log
        // still holds a start row for them.
        for at in [previous_booted_at, booted_at].into_iter().flatten() {
            if !records.boots.iter().any(|b| near(b.at, at)) {
                records.boots.push(BootRow::observed(at));
            }
        }
    }
    let mut boots = boots_in_order(&records);
    if boots.is_empty() {
        return RebootFacts::unknown(Some(source), Reason::NoRecords);
    }
    if let Some(at) = booted_at.filter(|_| !records.in_written_order) {
        // Nothing starts after the running boot; a later row is a wrong clock.
        boots.retain(|b| b.at <= at || near(b.at, at));
    }

    let recorded = booted_at.is_some_and(|at| boots.last().is_some_and(|b| near(b.at, at)));

    if source == Source::Wtmp && !records.in_written_order {
        mark_doubtful(&mut boots, &records);
    }
    let end_of = |i: usize| records.end_of(&boots, i, source, recorded);

    // The newest boot has no successor, so it is never judged.
    let mut ended: Vec<EndedBoot> = (0..boots.len().saturating_sub(1))
        .rev()
        .filter_map(|i| {
            let next_booted_at = boots.get(i + 1)?.at;
            (secs_between(next_booted_at, now) <= ENDED_BOOTS_WINDOW_SECS).then_some(EndedBoot {
                booted_at: boots.get(i)?.at,
                next_booted_at,
                end: end_of(i).0,
            })
        })
        .collect();
    let truncated = ended.len() > MAX_ENDED_BOOTS;
    ended.truncate(MAX_ENDED_BOOTS);

    // Two boots recorded within the tolerance of the one last seen: which of
    // them it was is a guess, so `previous_shutdown` is `unknown`, while
    // `ended_boots` still says how each of the two ended.
    let (end, reason) = if !recorded {
        (End::Unknown, Some(Reason::CurrentBootNotRecorded))
    } else {
        let mut matches = boots
            .iter()
            .enumerate()
            .filter(|(_, b)| previous_booted_at.is_some_and(|at| near(b.at, at)));
        match (matches.next(), matches.next()) {
            (Some((i, _)), None) if i + 1 < boots.len() => end_of(i),
            (None, _) if begins_after(&boots, previous_booted_at) => {
                (End::Unknown, Some(Reason::PreviousBootNotRecorded))
            }
            _ => (End::Unknown, Some(Reason::BootNotMatched)),
        }
    };
    RebootFacts {
        end,
        reason,
        ended_boots: ended,
        ended_boots_truncated: truncated,
        ..RebootFacts::unknown(Some(source), Reason::NoRecords)
    }
}

// ---------------------------------------------------------------------------
// The read
// ---------------------------------------------------------------------------

/// The machine's records on this platform: the program to fork and the
/// arguments. Production forks the real one; a test forks `sh <script>`.
#[derive(Debug, Clone, PartialEq)]
#[cfg_attr(not(test), allow(dead_code))] // each platform builds one variant
pub(crate) enum Reader {
    /// `leading` precedes the arguments of both calls: `--version`, then
    /// [`LAST_ARGS`].
    Last {
        program: String,
        leading: Vec<String>,
    },
    EventLog {
        program: String,
        args: Vec<String>,
    },
    /// No reader for this platform (macOS).
    Unsupported,
}

const LAST_ARGS: [&str; 3] = ["-x", "--time-format", "iso"];

/// Where a reboot tick's reads come from.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Sources {
    pub(crate) reader: Reader,
    /// One deadline for every fork of one attempt, together; also the bound
    /// on reading the hardware summary.
    pub(crate) timeout: Duration,
    /// The root-written hardware summary; `None` where there is none.
    pub(crate) hardware_summary: Option<PathBuf>,
}

impl Sources {
    pub(crate) fn live() -> Self {
        #[cfg(target_os = "linux")]
        let (reader, hardware_summary) = (
            Reader::Last {
                program: "last".into(),
                leading: Vec::new(),
            },
            Some(PathBuf::from(hardware_errors::SUMMARY_PATH)),
        );
        #[cfg(windows)]
        let (reader, hardware_summary) = (
            Reader::EventLog {
                program: "powershell".into(),
                args: [
                    "-NonInteractive",
                    "-NoProfile",
                    "-ExecutionPolicy",
                    "Bypass",
                    "-Command",
                    EVENT_LOG_SCRIPT,
                ]
                .map(String::from)
                .to_vec(),
            },
            None,
        );
        #[cfg(not(any(target_os = "linux", windows)))]
        let (reader, hardware_summary) = (Reader::Unsupported, None);
        Self {
            reader,
            timeout: READ_TIMEOUT,
            hardware_summary,
        }
    }
}

/// What one fork printed.
#[derive(Debug, Clone, PartialEq)]
struct Output {
    success: bool,
    stdout: String,
    stderr: String,
}

/// Fork `program args` in the C locale, each stream bounded by
/// [`MAX_OUTPUT_BYTES`]. No window, killed on drop.
async fn run<A: AsRef<std::ffi::OsStr>>(program: &str, args: &[A]) -> Result<Output, Reason> {
    let mut cmd = crate::process_helpers::tokio_no_window(program);
    cmd.args(args)
        .env("LC_ALL", "C")
        .kill_on_drop(true)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
    let mut child = cmd.spawn().map_err(|e| match e.kind() {
        std::io::ErrorKind::NotFound => Reason::ToolMissing,
        _ => Reason::ReadFailed,
    })?;
    let (stdout, stderr) =
        tokio::try_join!(capped(child.stdout.take()), capped(child.stderr.take()))?;
    let status = child.wait().await.map_err(|_| Reason::ReadFailed)?;
    Ok(Output {
        success: status.success(),
        stdout,
        stderr,
    })
}

/// Read one stream to its end, or fail past [`MAX_OUTPUT_BYTES`].
async fn capped(stream: Option<impl tokio::io::AsyncRead + Unpin>) -> Result<String, Reason> {
    let mut out = Vec::new();
    let mut stream = stream.ok_or(Reason::ReadFailed)?.take(MAX_OUTPUT_BYTES + 1);
    match stream.read_to_end(&mut out).await {
        Ok(n) if n as u64 <= MAX_OUTPUT_BYTES => Ok(String::from_utf8_lossy(&out).into_owned()),
        _ => Err(Reason::ReadFailed),
    }
}

/// Read and parse the machine's records.
async fn read(reader: &Reader) -> Result<(Source, Records), Reason> {
    let ok = |o: Output| o.success.then_some(o.stdout).ok_or(Reason::ReadFailed);
    let (source, records) = match reader {
        Reader::Last { program, leading } => {
            let argv = |more: &[&str]| -> Vec<String> {
                let more = more.iter().map(|a| a.to_string());
                leading.iter().cloned().chain(more).collect()
            };
            let version = run(program, &argv(&["--version"])).await?;
            let tool = last_tool(&version).ok_or(Reason::ReadFailed)?;
            let text = ok(run(program, &argv(&LAST_ARGS)).await?)?;
            let records = match tool {
                LastTool::Wtmpdb => parse_wtmpdb(&text),
                LastTool::UtilLinux => Some(parse_util_linux(&text)),
            };
            (Source::Wtmp, records)
        }
        Reader::EventLog { program, args } => (
            Source::WindowsEventLog,
            parse_event_log(&ok(run(program, args).await?)?),
        ),
        Reader::Unsupported => return Err(Reason::ToolMissing),
    };
    Ok((source, records.ok_or(Reason::ReadFailed)?))
}

/// [`read`], each attempt under its own `timeout`. A read that timed out or
/// failed is tried again; a missing tool or an answer is final.
async fn read_with_retry(src: &Sources) -> Result<(Source, Records), Reason> {
    let mut last = Reason::ReadFailed;
    for attempt in 0..READ_ATTEMPTS {
        if attempt > 0 {
            tokio::time::sleep(RETRY_PAUSE).await;
        }
        let read = tokio::time::timeout(src.timeout, read(&src.reader)).await;
        match read.unwrap_or(Err(Reason::TimedOut)) {
            Err(reason @ (Reason::TimedOut | Reason::ReadFailed)) => last = reason,
            done => return done,
        }
    }
    Err(last)
}

/// The reads behind one computer's `reboot` event, taken before the derive
/// and only on a tick that will emit one. `kind` is the computer's own.
/// Best-effort: every failure is an `unknown` with its reason.
pub(crate) async fn collect(
    prev: Option<&ComputerObs>,
    input: &ObsInput<'_>,
    kind: &str,
    src: &Sources,
    now: DateTime<Utc>,
) -> Option<RebootFacts> {
    use qontinui_runner_lib::wedge_diagnostics::spawn_blocking_tracked;
    let prev = prev?;
    if reboot_detected(prev, input) == (false, false) {
        return None;
    }
    if kind == "wsl_guest" {
        return Some(RebootFacts::wsl_guest());
    }
    let facts = match read_with_retry(src).await {
        Ok((source, records)) => judge(
            records,
            source,
            prev.booted_at.as_deref().and_then(parse_ts),
            input.booted_at.and_then(parse_ts),
            now,
        ),
        Err(reason) => RebootFacts::unknown(None, reason),
    };
    let hardware = match src.hardware_summary.clone() {
        Some(path) => {
            let boot_id = input.boot_id.map(str::to_string);
            let read =
                spawn_blocking_tracked(move || hardware_errors::read(&path, boot_id.as_deref()));
            match tokio::time::timeout(src.timeout, read).await {
                Ok(Ok(summary)) => summary,
                _ => hardware_errors::unknown("unreadable"),
            }
        }
        None => hardware_errors::unknown("not_supported"),
    };
    Some(RebootFacts { hardware, ..facts })
}

#[cfg(test)]
mod tests {
    use super::super::events::derive;
    use super::*;

    /// node4, 2026-12-31: `last -x --time-format iso` after its second crash
    /// in a day, trimmed; user and addresses replaced.
    const NODE4: &str = "\
reboot   system boot  6.12.123+deb13-a 2026-12-31T07:51:30+0100  - still running             
user1    pts/0        192.0.2.10       2026-12-31T02:12:02+0100  - 2026-12-31T02:12:02+0100   (00:00)
reboot   system boot  6.12.122+deb13-a 2026-12-31T01:09:51+0100  - crash                     
user1    pts/0        192.0.2.10       2026-12-31T00:19:59+0100  - 2026-12-31T00:20:17+0100   (00:00)
reboot   system boot  6.12.122+deb13-a 2026-12-30T19:12:47+0100  - crash                     

wtmpdb begins 2026-12-30T19:12:47+0100
";

    /// SYNTHETIC: `last -x --time-format iso -f` on a copy of node4's
    /// database in which the second boot was given a shutdown time — node4 has
    /// no clean shutdown to capture. The row order is `wtmpdb`'s own.
    const SYNTHETIC_CLEAN: &str = "\
reboot   system boot  6.12.123+deb13-a 2026-12-31T07:51:30+0100  - still running             
user1    pts/0        192.0.2.10       2026-12-31T02:12:02+0100  - 2026-12-31T02:12:02+0100   (00:00)
reboot   system boot  6.12.122+deb13-a 2026-12-31T01:09:51+0100  - 2026-12-31T07:50:03+0100   (06:40)
shutdown system down  6.12.122+deb13-a 2026-12-31T07:50:03+0100  - 2026-12-31T07:51:30+0100   (00:01)
reboot   system boot  6.12.122+deb13-a 2026-12-30T19:12:47+0100  - crash                     

wtmpdb begins 2026-12-30T19:12:47+0100
";

    /// SYNTHETIC, made the same way: a soft-reboot an hour into the second
    /// boot, which never shut down after it.
    const SYNTHETIC_SOFT_REBOOT: &str = "\
reboot   system boot  6.12.123+deb13-a 2026-12-31T07:51:30+0100  - still running             
s-reboot system boot  6.12.122+deb13-a 2026-12-31T02:09:56+0100  - crash                     
reboot   system boot  6.12.122+deb13-a 2026-12-31T01:09:51+0100  - 2026-12-31T02:09:51+0100   (01:00)
shutdown system down  6.12.122+deb13-a 2026-12-31T02:09:51+0100  - 2026-12-31T02:09:56+0100   (00:00)
reboot   system boot  6.12.122+deb13-a 2026-12-30T19:12:47+0100  - crash                     
";

    const FIRST: &str = "2026-12-30T18:12:47Z";
    const SECOND: &str = "2026-12-31T00:09:51Z";
    const RUNNING: &str = "2026-12-31T06:51:30Z";
    const NOW: &str = "2026-12-31T06:54:00Z";

    fn t(s: &str) -> DateTime<Utc> {
        parse_ts(s).unwrap()
    }

    fn judge_last(text: &str, previous: &str, current: &str, now: &str) -> RebootFacts {
        let records = parse_wtmpdb(text).unwrap();
        judge(
            records,
            Source::Wtmp,
            Some(t(previous)),
            Some(t(current)),
            t(now),
        )
    }

    fn judge_log(rows: &str, previous: &str, current: &str) -> RebootFacts {
        let records = parse_event_log(&format!("{rows}\r\nEND\r\n")).unwrap();
        let now = t(current) + chrono::Duration::minutes(5);
        judge(
            records,
            Source::WindowsEventLog,
            Some(t(previous)),
            Some(t(current)),
            now,
        )
    }

    /// `(booted_at, next_booted_at, end)` of each listed boot.
    fn listed(f: &RebootFacts) -> Vec<(String, String, End)> {
        f.ended_boots
            .iter()
            .map(|b| (rfc3339(b.booted_at), rfc3339(b.next_booted_at), b.end))
            .collect()
    }

    fn entry(booted: &str, next: &str, end: End) -> (String, String, End) {
        (booted.into(), next.into(), end)
    }

    /// A `reboot` row in UTC.
    fn boot_row(at: DateTime<Utc>) -> String {
        format!("reboot system boot 6.12 {} - crash\n", rfc3339(at))
    }

    // ---- Linux ----------------------------------------------------------

    #[test]
    fn node4s_two_ended_boots_are_crashes_and_the_running_one_is_not_judged() {
        let f = judge_last(NODE4, SECOND, RUNNING, NOW);
        assert_eq!((f.end, f.reason), (End::Crash, None));
        assert_eq!(f.source, Some(Source::Wtmp));
        assert_eq!(
            listed(&f),
            vec![
                entry(SECOND, RUNNING, End::Crash),
                entry(FIRST, SECOND, End::Crash)
            ]
        );
        assert!(!f.ended_boots_truncated);
    }

    #[test]
    fn a_shutdown_row_between_two_boots_is_clean() {
        let f = judge_last(SYNTHETIC_CLEAN, SECOND, RUNNING, NOW);
        assert_eq!((f.end, f.reason), (End::Clean, None));
        assert_eq!(
            listed(&f),
            vec![
                entry(SECOND, RUNNING, End::Clean),
                entry(FIRST, SECOND, End::Crash)
            ]
        );
    }

    /// Two crashes with no tick between them: the runner last saw the first
    /// boot, and the one event still lists both.
    #[test]
    fn a_crash_of_a_boot_the_runner_never_saw_is_listed() {
        let f = judge_last(NODE4, FIRST, RUNNING, NOW);
        assert_eq!(f.end, End::Crash);
        assert_eq!(
            listed(&f),
            vec![
                entry(SECOND, RUNNING, End::Crash),
                entry(FIRST, SECOND, End::Crash)
            ]
        );
        // `previous_shutdown` is the boot that was SEEN, not the newest one.
        let f = judge_last(SYNTHETIC_CLEAN, FIRST, RUNNING, NOW);
        assert_eq!(f.end, End::Crash);
        assert_eq!(f.ended_boots[0].end, End::Clean);
    }

    /// The record's start and the observed one differ by seconds in practice;
    /// 120 s is still the same boot, 121 s is not.
    #[test]
    fn a_boot_is_matched_within_the_tolerance_only() {
        let shifted = |s: i64| rfc3339(t(SECOND) + chrono::Duration::seconds(s));
        assert_eq!(
            judge_last(NODE4, &shifted(120), RUNNING, NOW).end,
            End::Crash
        );
        assert_eq!(
            judge_last(NODE4, &shifted(-120), RUNNING, NOW).end,
            End::Crash
        );
        let f = judge_last(NODE4, &shifted(121), RUNNING, NOW);
        assert_eq!(
            (f.end, f.reason),
            (End::Unknown, Some(Reason::BootNotMatched))
        );
        assert_eq!(f.ended_boots.len(), 2, "the list needs no match");
        let records = parse_wtmpdb(NODE4).unwrap();
        let f = judge(records, Source::Wtmp, None, Some(t(RUNNING)), t(NOW));
        assert_eq!(f.reason, Some(Reason::BootNotMatched));
    }

    /// After a yearly rotation the records hold only the running boot. That is
    /// told apart from a boot missing from records that reach back past it,
    /// and neither is a clean end or a crash.
    #[test]
    fn records_that_begin_after_the_previous_boot_say_so() {
        let running = NODE4.lines().next().unwrap();
        let f = judge_last(running, SECOND, RUNNING, NOW);
        assert_eq!(
            (f.end, f.reason),
            (End::Unknown, Some(Reason::PreviousBootNotRecorded))
        );
        assert_eq!(f.ended_boots, Vec::new());
        let without_second: String = NODE4
            .lines()
            .filter(|l| !l.contains("2026-12-31T01:09:51"))
            .map(|l| format!("{l}\n"))
            .collect();
        let f = judge_last(&without_second, SECOND, RUNNING, NOW);
        assert_eq!(
            (f.end, f.reason),
            (End::Unknown, Some(Reason::BootNotMatched))
        );
    }

    /// Two boot rows inside the tolerance: either could be the boot seen.
    #[test]
    fn an_ambiguous_match_is_unknown() {
        let text = format!(
            "{NODE4}{}",
            boot_row(t(SECOND) + chrono::Duration::seconds(60))
        );
        let f = judge_last(&text, SECOND, RUNNING, NOW);
        assert_eq!(
            (f.end, f.reason),
            (End::Unknown, Some(Reason::BootNotMatched))
        );
        let ends: Vec<End> = f.ended_boots.iter().map(|b| b.end).collect();
        assert_eq!(ends, vec![End::Crash; 3], "each row states its own end");
    }

    /// A boot written twice (its unit restarted, which also writes a
    /// `shutdown` row) is one boot whose end is unknown — not a crash of the
    /// first row, nor a clean end taken from that `shutdown`.
    #[test]
    fn a_boot_recorded_twice_is_one_boot_of_unknown_end() {
        let text = format!(
            "{NODE4}{}shutdown system down 6.12 2026-12-31T03:00:00+0100 - x\n",
            boot_row(t(SECOND))
        );
        let f = judge_last(&text, SECOND, RUNNING, NOW);
        assert_eq!(
            (f.end, f.reason),
            (End::Unknown, Some(Reason::BootNotMatched))
        );
        assert_eq!(
            listed(&f),
            vec![
                entry(SECOND, RUNNING, End::Unknown),
                entry(FIRST, SECOND, End::Crash)
            ]
        );
    }

    #[test]
    fn a_running_boot_with_no_record_is_unknown() {
        let without = NODE4.split_once('\n').unwrap().1;
        let f = judge_last(without, SECOND, RUNNING, NOW);
        assert_eq!(
            (f.end, f.reason),
            (End::Unknown, Some(Reason::CurrentBootNotRecorded))
        );
        // The row marked `crash` may be the running boot under a wrong clock,
        // so the list does not call it one either.
        assert_eq!(listed(&f), vec![entry(FIRST, SECOND, End::Unknown)]);
        let records = parse_wtmpdb(NODE4).unwrap();
        let f = judge(records, Source::Wtmp, Some(t(SECOND)), None, t(NOW));
        assert_eq!(f.reason, Some(Reason::CurrentBootNotRecorded));
    }

    /// A soft-reboot writes a shutdown of its own; the boot goes on, and ends
    /// as its last user space did.
    #[test]
    fn a_soft_reboots_shutdown_does_not_make_the_boot_clean() {
        let f = judge_last(SYNTHETIC_SOFT_REBOOT, SECOND, RUNNING, NOW);
        assert_eq!((f.end, f.ended_boots.len()), (End::Crash, 2));
        let shut_down = SYNTHETIC_SOFT_REBOOT.replacen(
            "02:09:56+0100  - crash",
            "02:09:56+0100  - 2026-12-31T07:50:03+0100",
            1,
        ) + "shutdown system down 6.12 2026-12-31T07:50:03+0100 - x\n";
        assert_eq!(judge_last(&shut_down, SECOND, RUNNING, NOW).end, End::Clean);
    }

    /// Printed by util-linux 2.38.1's own `last -x --time-format iso -f` (the
    /// Debian 12 binary) from wtmp files constructed for each case.
    mod util_linux {
        use super::*;

        const CRASH: &str = "\
runlevel (to lvl 5)   6.1.0-44-amd64   2026-12-20T10:01:20+00:00   still running
reboot   system boot  6.1.0-44-amd64   2026-12-20T10:01:00+00:00   still running
user1    pts/0        192.0.2.10       2026-12-20T03:00:00+00:00 - crash                      (07:01)
runlevel (to lvl 5)   6.1.0-44-amd64   2026-12-20T00:00:20+00:00 - 2026-12-20T10:01:20+00:00  (10:01)
reboot   system boot  6.1.0-44-amd64   2026-12-20T00:00:00+00:00   still running

w_crash begins 2026-12-20T00:00:00+00:00
";
        const CLEAN: &str = "\
reboot   system boot  6.1.0-44-amd64   2026-12-20T10:01:00+00:00   still running
shutdown system down  6.1.0-44-amd64   2026-12-20T10:00:00+00:00 - 2026-12-20T10:01:00+00:00  (00:01)
user1    pts/0        192.0.2.10       2026-12-20T03:00:00+00:00 - 2026-12-20T04:00:00+00:00  (01:00)
reboot   system boot  6.1.0-44-amd64   2026-12-20T00:00:00+00:00 - 2026-12-20T10:00:00+00:00  (10:00)

w_clean begins 2026-12-20T00:00:00+00:00
";
        /// The crashed first boot is printed with the SECOND boot's shutdown
        /// as its end.
        const CRASH_THEN_CLEAN: &str = "\
reboot   system boot  6.1.0-44-amd64   2026-12-20T10:01:00+00:00   still running
shutdown system down  6.1.0-44-amd64   2026-12-20T10:00:00+00:00 - 2026-12-20T10:01:00+00:00  (00:01)
reboot   system boot  6.1.0-44-amd64   2026-12-20T00:00:00+00:00 - 2026-12-20T10:00:00+00:00  (10:00)
reboot   system boot  6.1.0-44-amd64   2026-12-19T00:00:00+00:00 - 2026-12-20T10:00:00+00:00 (1+10:00)

w_crash_then_clean begins 2026-12-19T00:00:00+00:00
";
        const CLOCK_BACK_CRASH: &str = "\
reboot   system boot  6.1.0-44-amd64   2026-12-20T07:01:00+00:00   still running
user1    pts/0        192.0.2.10       2026-12-20T08:00:00+00:00 - crash                      (-00:59)
reboot   system boot  6.1.0-44-amd64   2026-12-20T00:00:00+00:00   still running

w_crash_back begins 2026-12-20T00:00:00+00:00
";
        /// The clock was an hour slow at the second boot, which then crashed.
        const CLOCK_BACK_CLEAN_THEN_CRASH: &str = "\
reboot   system boot  6.1.0-44-amd64   2026-12-20T20:03:00+00:00   still running
reboot   system boot  6.1.0-44-amd64   2026-12-20T09:01:00+00:00   still running
shutdown system down  6.1.0-44-amd64   2026-12-20T10:00:00+00:00 - 2026-12-20T09:01:00+00:00  (-00:59)
reboot   system boot  6.1.0-44-amd64   2026-12-20T00:00:00+00:00 - 2026-12-20T10:00:00+00:00  (10:00)

w_back_clean_then_crash begins 2026-12-20T00:00:00+00:00
";
        const RUN_LEVEL_6: &str = "\
reboot   system boot  6.1.0-44-amd64   2026-12-20T10:01:00+00:00   still running
runlevel (to lvl 6)   6.1.0-44-amd64   2026-12-20T10:00:00+00:00   still running
reboot   system boot  6.1.0-44-amd64   2026-12-20T00:00:00+00:00 - 2026-12-20T10:00:00+00:00  (10:00)

w_runlevel6 begins 2026-12-20T00:00:00+00:00
";
        const A: &str = "2026-12-20T00:00:00Z";
        const N: &str = "2026-12-20T10:01:00Z";

        fn ends(text: &str, previous: &str, current: &str) -> (End, Vec<End>) {
            let f = judge(
                parse_util_linux(text),
                Source::Wtmp,
                Some(t(previous)),
                Some(t(current)),
                t("2026-12-20T21:00:00Z"),
            );
            (f.end, f.ended_boots.iter().map(|b| b.end).collect())
        }

        #[test]
        fn no_shutdown_row_between_two_boots_is_a_crash() {
            assert_eq!(ends(CRASH, A, N), (End::Crash, vec![End::Crash]));
        }

        #[test]
        fn a_shutdown_row_between_two_boots_is_clean() {
            assert_eq!(ends(CLEAN, A, N), (End::Clean, vec![End::Clean]));
        }

        #[test]
        fn a_run_level_of_0_or_6_is_a_shutdown_and_5_is_not() {
            for (level, end) in [("6)", End::Clean), ("0)", End::Clean), ("5)", End::Crash)] {
                let text = RUN_LEVEL_6.replace("6)", level);
                assert_eq!(ends(&text, A, N), (end, vec![end]), "{level}");
            }
        }

        /// The end column says 10:00 of BOTH boots; only one was shut down.
        #[test]
        fn a_later_boots_shutdown_does_not_make_a_crash_clean() {
            let first = "2026-12-19T00:00:00Z";
            let listed = vec![End::Clean, End::Crash];
            assert_eq!(
                ends(CRASH_THEN_CLEAN, first, N),
                (End::Crash, listed.clone())
            );
            assert_eq!(ends(CRASH_THEN_CLEAN, A, N), (End::Clean, listed));
        }

        /// Rows out of time order, in both directions: the order they were
        /// written in decides.
        #[test]
        fn a_clock_set_back_changes_no_verdict() {
            let back = "2026-12-20T07:01:00Z";
            assert_eq!(
                ends(CLOCK_BACK_CRASH, A, back),
                (End::Crash, vec![End::Crash])
            );
            let (second, current) = ("2026-12-20T09:01:00Z", "2026-12-20T20:03:00Z");
            let listed = vec![End::Crash, End::Clean];
            assert_eq!(
                ends(CLOCK_BACK_CLEAN_THEN_CRASH, A, current),
                (End::Clean, listed.clone())
            );
            assert_eq!(
                ends(CLOCK_BACK_CLEAN_THEN_CRASH, second, current),
                (End::Crash, listed)
            );
            // The running boot starts before the boot it followed.
            let earlier = CLEAN.replace("2026-12-20T10:01:00", "2026-12-19T23:00:00");
            assert_eq!(
                ends(&earlier, A, "2026-12-19T23:00:00Z"),
                (End::Clean, vec![End::Clean])
            );
        }

        /// Whatever the row was, it may have been the shutdown. The other
        /// pairs keep their verdicts.
        #[test]
        fn an_unreadable_row_between_two_boots_is_unknown() {
            for bad in ["?? garbage", "shutdown system down 6.1.0 ? - ?"] {
                let text = CRASH.replacen("user1 ", &format!("{bad}\nuser1 "), 1);
                assert_ne!(text, CRASH);
                assert_eq!(ends(&text, A, N), (End::Unknown, vec![End::Unknown]));
            }
            let older = CRASH_THEN_CLEAN.replace("\n\nw_", "\n??\n\nw_");
            assert_ne!(older, CRASH_THEN_CLEAN);
            assert_eq!(ends(&older, A, N).1, vec![End::Clean, End::Crash]);
        }

        /// As with `wtmpdb`: the running boot must be the newest one recorded.
        #[test]
        fn a_running_boot_with_no_record_is_unknown() {
            let (end, _) = ends(CLEAN, A, "2026-12-20T15:00:00Z");
            assert_eq!(end, End::Unknown);
        }
    }

    #[test]
    fn the_tool_is_named_by_its_own_answer() {
        let answer = |success, stdout: &str, stderr: &str| {
            last_tool(&Output {
                success,
                stdout: stdout.into(),
                stderr: stderr.into(),
            })
        };
        // Captured: util-linux 2.38.1, and wtmpdb 0.73.0 on node4.
        assert_eq!(
            answer(true, "last from util-linux 2.38.1\n", ""),
            Some(LastTool::UtilLinux)
        );
        let refusal = "last: unrecognized option '--version'\nUsage: wtmpdb [command] [options]\n";
        assert_eq!(answer(false, "", refusal), Some(LastTool::Wtmpdb));
        for (success, out, err) in [
            (true, "", ""),
            (true, "last 1.0\n", ""),
            (false, "last from util-linux 2.38.1\n", ""),
            (false, "", "last: unrecognized option: version\n"),
        ] {
            assert_eq!(answer(success, out, err), None, "{out}{err}");
        }
    }

    /// `last -x --time-format iso -f` on copies of node4's database whose rows
    /// were replaced: what a wrong clock at boot records. SYNTHETIC.
    mod wrong_clock {
        use super::*;

        /// The clock was an hour slow when the second boot was recorded.
        const HOUR_SLOW: &str = "\
reboot   system boot  6.12.122+deb13-a 2026-12-20T09:01:00+0000  - still running             
reboot   system boot  6.12.122+deb13-a 2026-12-20T00:00:00+0000  - 2026-12-20T10:00:00+0000   (10:00)
shutdown system down  6.12.122+deb13-a 2026-12-20T10:00:00+0000  - 2026-12-20T09:01:00+0000  (213503982+07:02)
";
        /// A minute slow, then another clean restart.
        const MINUTE_SLOW_THEN_CLEAN: &str = "\
reboot   system boot  6.12.122+deb13-a 2026-12-20T20:03:00+0000  - still running             
reboot   system boot  6.12.122+deb13-a 2026-12-20T09:59:00+0000  - 2026-12-20T20:00:00+0000   (10:01)
shutdown system down  6.12.122+deb13-a 2026-12-20T20:00:00+0000  - 2026-12-20T20:03:00+0000   (00:03)
reboot   system boot  6.12.122+deb13-a 2026-12-20T00:00:00+0000  - 2026-12-20T10:00:00+0000   (10:00)
shutdown system down  6.12.122+deb13-a 2026-12-20T10:00:00+0000  - 2026-12-20T09:59:00+0000  (213503982+08:00)
";
        /// A minute slow, then a crash.
        const MINUTE_SLOW_THEN_CRASH: &str = "\
reboot   system boot  6.12.122+deb13-a 2026-12-20T20:03:00+0000  - still running             
reboot   system boot  6.12.122+deb13-a 2026-12-20T09:59:00+0000  - crash                     
reboot   system boot  6.12.122+deb13-a 2026-12-20T00:00:00+0000  - 2026-12-20T10:00:00+0000   (10:00)
shutdown system down  6.12.122+deb13-a 2026-12-20T10:00:00+0000  - 2026-12-20T09:59:00+0000  (213503982+08:00)
";
        /// The second boot's clock was two hours fast.
        const HOURS_FAST: &str = "\
reboot   system boot  6.12.122+deb13-a 2026-12-20T13:00:00+0000  - still running             
reboot   system boot  6.12.122+deb13-a 2026-12-20T12:01:00+0000  - 2026-12-20T11:00:00+0000  (213503982+07:00)
shutdown system down  6.12.122+deb13-a 2026-12-20T11:00:00+0000  - 2026-12-20T13:00:00+0000   (02:00)
reboot   system boot  6.12.122+deb13-a 2026-12-20T00:00:00+0000  - 2026-12-20T10:00:00+0000   (10:00)
shutdown system down  6.12.122+deb13-a 2026-12-20T10:00:00+0000  - 2026-12-20T12:01:00+0000   (02:01)
";
        /// The clock was right; the first boot was shut down after 8 s.
        const SHORT_LIVED: &str = "\
reboot   system boot  6.12.122+deb13-a 2026-12-20T00:03:00+0000  - still running             
reboot   system boot  6.12.122+deb13-a 2026-12-20T00:00:00+0000  - 2026-12-20T00:00:08+0000   (00:00)
shutdown system down  6.12.122+deb13-a 2026-12-20T00:00:08+0000  - 2026-12-20T00:03:00+0000   (00:02)
";

        const A: &str = "2026-12-20T00:00:00Z";

        /// The previous boot's end and every listed end, newest first; the
        /// two never disagree about the boot they share.
        fn ends(text: &str, previous: &str, current: &str) -> (End, Vec<End>) {
            let f = judge_last(text, previous, current, "2026-12-20T21:00:00Z");
            for b in f.ended_boots.iter().filter(|b| b.booted_at == t(previous)) {
                assert_eq!(b.end, f.end);
            }
            assert_eq!(f.reason.is_some(), f.end == End::Unknown);
            (f.end, f.ended_boots.iter().map(|b| b.end).collect())
        }

        #[test]
        fn a_slow_clock_does_not_turn_a_clean_shutdown_into_a_crash() {
            let unknown = (End::Unknown, vec![End::Unknown]);
            // The boot time as recorded, and as read once the clock was set.
            for current in ["2026-12-20T09:01:00Z", "2026-12-20T10:01:00Z"] {
                assert_eq!(ends(HOUR_SLOW, A, current), unknown, "{current}");
            }
        }

        /// The misplaced shutdown is in an OLDER pair than the newest.
        #[test]
        fn an_older_misplaced_shutdown_leaves_both_its_neighbours_unknown() {
            let (b, current) = ("2026-12-20T09:59:00Z", "2026-12-20T20:03:00Z");
            for text in [MINUTE_SLOW_THEN_CLEAN, MINUTE_SLOW_THEN_CRASH] {
                for previous in [A, b] {
                    assert_eq!(
                        ends(text, previous, current),
                        (End::Unknown, vec![End::Unknown; 2])
                    );
                }
            }
        }

        #[test]
        fn a_shutdown_before_its_own_boot_leaves_both_its_neighbours_unknown() {
            let current = "2026-12-20T13:00:00Z";
            for previous in [A, "2026-12-20T12:01:00Z"] {
                assert_eq!(
                    ends(HOURS_FAST, previous, current),
                    (End::Unknown, vec![End::Unknown; 2])
                );
            }
        }

        #[test]
        fn a_boot_shut_down_within_seconds_is_clean() {
            assert_eq!(
                ends(SHORT_LIVED, A, "2026-12-20T00:03:00Z"),
                (End::Clean, vec![End::Clean])
            );
        }
    }

    /// A shutdown that reads a few seconds after the next boot's start is
    /// still the earlier boot's. Further than that the clock was wrong, in
    /// the newest pair and in an older one alike.
    #[test]
    fn a_shutdown_row_past_the_next_start_is_never_a_crash() {
        let newest = |s: &str| SYNTHETIC_CLEAN.replace("2026-12-31T07:50:03+0100", s);
        let f = judge_last(&newest("2026-12-31T07:51:33+0100"), SECOND, RUNNING, NOW);
        assert_eq!(f.end, End::Clean);
        let f = judge_last(&newest("2026-12-31T08:20:00+0100"), SECOND, RUNNING, NOW);
        assert_eq!(
            (f.end, f.reason),
            (End::Unknown, Some(Reason::NoShutdownEvidence))
        );
        // Older pair: the first boot's shutdown reads after the second start.
        let older = |s: &str| {
            let first = "2026-12-30T19:12:47+0100  - crash";
            let ended = format!("2026-12-30T19:12:47+0100  - {s}");
            NODE4.replace(first, &ended) + &format!("shutdown system down 6.12 {s} - x\n")
        };
        let f = judge_last(&older("2026-12-31T01:09:55+0100"), SECOND, RUNNING, NOW);
        assert_eq!(f.end, End::Crash);
        assert_eq!(f.ended_boots[1].end, End::Clean);
        let f = judge_last(&older("2026-12-31T01:30:00+0100"), SECOND, RUNNING, NOW);
        assert_eq!(f.end, End::Unknown);
        assert_eq!(f.ended_boots[1].end, End::Unknown);
    }

    /// A shutdown row that is no boot's own end: the boots around it are not
    /// judged, whatever their rows say.
    #[test]
    fn an_unpaired_shutdown_row_leaves_its_neighbours_unknown() {
        let text = format!("{NODE4}shutdown system down 6.12 2026-12-31T03:00:00+0100 - x\n");
        let f = judge_last(&text, SECOND, RUNNING, NOW);
        assert_eq!(f.end, End::Unknown);
        let ends: Vec<End> = f.ended_boots.iter().map(|b| b.end).collect();
        assert_eq!(ends, vec![End::Unknown, End::Crash]);
    }

    /// Offsets are read per row: across the end of summer time the later
    /// boot's local clock reads EARLIER than the shutdown before it.
    #[test]
    fn rows_are_compared_in_utc_across_a_dst_change() {
        let text = "\
reboot   system boot  6.12 2026-10-25T02:10:00+01:00  - still running
shutdown system down  6.12 2026-10-25T02:55:00+02:00  - 2026-10-25T02:10:00+01:00 (00:15)
reboot   system boot  6.12 2026-10-24T09:00:00+02:00  - 2026-10-25T02:55:00+02:00 (17:55)
";
        let (a, b) = ("2026-10-24T07:00:00Z", "2026-10-25T01:10:00Z");
        let f = judge_last(text, a, b, "2026-10-25T01:12:00Z");
        assert_eq!(f.end, End::Clean);
        assert_eq!(listed(&f), vec![entry(a, b, End::Clean)]);
    }

    #[test]
    fn a_row_without_a_readable_start_fails_the_read() {
        assert!(parse_wtmpdb("reboot system boot 6.12 garbage - still running\n").is_none());
        // Its end column is not taken for its start.
        assert!(parse_wtmpdb("shutdown system down 6.12 ? - 2026-12-31T07:51:30+0100\n").is_none());
        // A user who happens to be called `reboot` is not a boot.
        let r = parse_wtmpdb("reboot pts/0 192.0.2.10 2026-12-31T07:51:30+0100 - x\n");
        assert_eq!(r, Some(Records::default()));
    }

    #[test]
    fn ended_boots_are_capped_at_twenty_newest_first() {
        let start = t("2026-12-29T00:00:00Z");
        let boot = |i: i64| start + chrono::Duration::hours(i);
        let run = |ended: i64| {
            let text: String = (0..=ended).map(|i| boot_row(boot(i))).collect();
            let now = boot(ended) + chrono::Duration::minutes(3);
            judge_last(
                &text,
                &rfc3339(boot(0)),
                &rfc3339(boot(ended)),
                &rfc3339(now),
            )
        };
        let f = run(20);
        assert_eq!((f.ended_boots.len(), f.ended_boots_truncated), (20, false));
        let f = run(21);
        assert_eq!((f.ended_boots.len(), f.ended_boots_truncated), (20, true));
        assert_eq!(f.ended_boots[0].next_booted_at, boot(21));
        assert_eq!(f.ended_boots[19].booted_at, boot(1));
        // The boot last seen fell off the list and is judged all the same.
        assert_eq!(f.end, End::Crash);
    }

    /// The limit is on when the SUCCESSOR started, to the second.
    #[test]
    fn ended_boots_stop_at_seven_days() {
        let edge = t(SECOND) + chrono::Duration::days(7);
        let late = |s: i64| {
            let current = rfc3339(edge);
            let text = NODE4.replace("2026-12-31T07:51:30+0100", &current);
            let now = rfc3339(edge + chrono::Duration::seconds(s));
            listed(&judge_last(&text, SECOND, &current, &now)).len()
        };
        assert_eq!(late(0), 2);
        assert_eq!(late(1), 1);
    }

    // ---- Windows --------------------------------------------------------

    const W_PREV: &str = "2026-12-30T08:00:00Z";
    const W_NOW: &str = "2026-12-31T06:00:00Z";
    const W_41: &str = "Microsoft-Windows-Kernel-Power|41|2026-12-31T06:00:09.1234567Z";
    const W_6008: &str = "EventLog|6008|2026-12-31T06:00:20.0000000Z";
    const W_6006: &str = "EventLog|6006|2026-12-31T05:59:01.0000000Z";

    #[test]
    fn windows_judges_by_the_unexpected_shutdown_events() {
        for crash in [W_41, W_6008] {
            let f = judge_log(crash, W_PREV, W_NOW);
            assert_eq!((f.end, f.reason), (End::Crash, None), "{crash}");
            assert_eq!(f.source, Some(Source::WindowsEventLog));
            // coord counts crashes from this list, so the boot is on it even
            // though the log holds no start row for it.
            assert_eq!(listed(&f), vec![entry(W_PREV, W_NOW, End::Crash)]);
        }
        let f = judge_log(W_6006, W_PREV, W_NOW);
        assert_eq!((f.end, f.reason), (End::Clean, None));
        // The event log closed, then the machine died before powering off.
        let f = judge_log(&format!("{W_41}\r\n{W_6006}"), W_PREV, W_NOW);
        assert_eq!(f.end, End::Crash);
    }

    /// Neither event: unknown, never clean and never a crash. A crash report
    /// from before the current boot is about an older one.
    #[test]
    fn windows_without_evidence_is_unknown() {
        for rows in [
            "EventLog|6006|2026-12-29T05:59:01Z",
            "Microsoft-Windows-Kernel-Power|41|2026-12-30T08:00:09Z",
            "Microsoft-Windows-Kernel-General|12|2026-12-31T06:00:00Z",
        ] {
            let f = judge_log(rows, W_PREV, W_NOW);
            assert_eq!(
                (f.end, f.reason),
                (End::Unknown, Some(Reason::NoShutdownEvidence)),
                "{rows}"
            );
        }
    }

    /// A restart the runner slept through: event 12 names the unseen boot, so
    /// the crash report lands on it and the seen boot keeps its clean end.
    #[test]
    fn windows_places_each_event_on_its_own_boot() {
        let rows = format!(
            "{W_41}\n\
             Microsoft-Windows-Kernel-General|12|2026-12-31T06:00:01Z\n\
             Microsoft-Windows-Kernel-General|12|2026-12-30T20:00:00Z\n\
             EventLog|6006|2026-12-30T19:59:00Z"
        );
        let f = judge_log(&rows, W_PREV, W_NOW);
        assert_eq!(f.end, End::Clean);
        let unseen = "2026-12-30T20:00:00Z";
        assert_eq!(
            listed(&f),
            vec![
                entry(unseen, "2026-12-31T06:00:01Z", End::Crash),
                entry(W_PREV, unseen, End::Clean),
            ]
        );
    }

    #[test]
    fn a_cut_off_or_malformed_event_log_fails_the_read() {
        assert!(parse_event_log(W_41).is_none(), "no END");
        assert!(parse_event_log("EventLog|6008|yesterday\nEND").is_none());
        assert!(parse_event_log("Get-WinEvent : denied\nEND").is_none());
        assert_eq!(parse_event_log("END\r\n"), Some(Records::default()));
        // The query and the parser name the same events.
        for needle in [
            "Microsoft-Windows-Kernel-Power",
            "Microsoft-Windows-Kernel-General",
            "'EventLog'",
            "Id=12,41,6006,6008",
        ] {
            assert!(EVENT_LOG_SCRIPT.contains(needle), "{needle}");
        }
    }

    // ---- the event ------------------------------------------------------

    const OLD_BOOT: &str = "00000000-1111-4222-8333-444444444444";
    const NEW_BOOT: &str = "11111111-2222-4333-8444-555555555555";

    fn obs(boot_id: &str, booted_at: &str) -> ComputerObs {
        ComputerObs {
            boot_id: Some(boot_id.into()),
            booted_at: Some(booted_at.into()),
            last_seen_at: Some("2026-12-31T06:49:31Z".into()),
            ..ComputerObs::default()
        }
    }

    fn after_reboot(reboot: Option<&RebootFacts>) -> ObsInput<'_> {
        ObsInput {
            boot_id: Some(NEW_BOOT),
            booted_at: Some(RUNNING),
            oom_kill_total: None,
            services: None,
            complete_kinds: &[],
            carry_oom_baseline: true,
            slices: None,
            journal: None,
            kernel: None,
            reboot,
        }
    }

    /// The contract's keys, literally, from node4's records to the event.
    #[test]
    fn the_reboot_event_carries_the_contracts_keys() {
        let f = RebootFacts {
            hardware: hardware_errors::unknown("no_summary_file"),
            ..judge_last(NODE4, SECOND, RUNNING, NOW)
        };
        let prev = obs(OLD_BOOT, SECOND);
        let (ev, _) = derive(Some(&prev), &after_reboot(Some(&f)), t(NOW));
        assert_eq!(ev.len(), 1);
        assert_eq!(
            ev[0].detail,
            json!({
                "previous_boot_id": OLD_BOOT,
                "boot_id": NEW_BOOT,
                "booted_at": RUNNING,
                "previous_shutdown": "crash",
                "previous_shutdown_source": "wtmp",
                "previous_shutdown_reason": null,
                "last_seen_before": "2026-12-31T06:49:31Z",
                "ended_boots": [
                    {"booted_at": SECOND, "next_booted_at": RUNNING, "end": "crash"},
                    {"booted_at": FIRST, "next_booted_at": SECOND, "end": "crash"},
                ],
                "ended_boots_truncated": false,
                "hardware": {"hardware_errors": "unknown", "reason": "no_summary_file"},
            })
        );
    }

    /// A caller that read nothing still sends the keys, as `unknown`; and an
    /// observation with no last tick says `null`.
    #[test]
    fn an_unread_reboot_is_unknown_not_silent() {
        let prev = ComputerObs {
            last_seen_at: None,
            ..obs(OLD_BOOT, SECOND)
        };
        let (ev, _) = derive(Some(&prev), &after_reboot(None), t(NOW));
        let d = &ev[0].detail;
        assert_eq!(d["previous_shutdown"], "unknown");
        assert_eq!(d["previous_shutdown_reason"], "read_failed");
        assert_eq!(d["previous_shutdown_source"], Value::Null);
        assert_eq!(d["last_seen_before"], Value::Null);
        assert_eq!(d["ended_boots"], json!([]));
        assert_eq!(d["hardware"]["reason"], "unreadable");
    }

    /// A first-ever observation is a baseline: no event, whatever was read.
    #[test]
    fn a_first_observation_emits_no_reboot() {
        let f = judge_last(NODE4, SECOND, RUNNING, NOW);
        let (ev, _) = derive(None, &after_reboot(Some(&f)), t(NOW));
        assert_eq!(ev, Vec::new());
    }

    // ---- the read -------------------------------------------------------

    #[cfg(unix)]
    mod read {
        use super::*;

        const WTMPDB: &str = "echo 'Usage: wtmpdb [command] [options]' >&2; exit 1";
        const UTIL_LINUX: &str = "echo 'last from util-linux 2.38.1'; exit 0";

        /// `wtmpdb`'s `last`, which runs `body` when asked for the records.
        fn sources(dir: &std::path::Path, body: &str) -> Sources {
            sources_of(dir, WTMPDB, body)
        }

        /// A `last` that answers `--version` with `version` and runs `body`
        /// otherwise; `sh <script>`, so no freshly written file is executed.
        fn sources_of(dir: &std::path::Path, version: &str, body: &str) -> Sources {
            let script = dir.join("last.sh");
            let text = format!("if [ \"$1\" = --version ]; then {version}; fi\n{body}");
            std::fs::write(&script, text).unwrap();
            Sources {
                reader: Reader::Last {
                    program: "sh".into(),
                    leading: vec![script.display().to_string()],
                },
                timeout: Duration::from_secs(20),
                hardware_summary: Some(dir.join("absent.json")),
            }
        }

        async fn facts(prev: &ComputerObs, kind: &str, src: &Sources) -> Option<RebootFacts> {
            collect(Some(prev), &after_reboot(None), kind, src, t(NOW)).await
        }

        async fn reason(src: &Sources) -> (End, Option<Source>, Option<Reason>) {
            let f = facts(&obs(OLD_BOOT, SECOND), "host", src).await.unwrap();
            assert_eq!(f.ended_boots, Vec::new());
            (f.end, f.source, f.reason)
        }

        #[tokio::test]
        async fn a_reboot_tick_reads_the_records_in_the_c_locale() {
            let d = tempfile::tempdir().unwrap();
            std::fs::write(d.path().join("out"), NODE4).unwrap();
            let body = format!(
                "[ \"$LC_ALL\" = C ] || exit 9\ncat '{}'\n",
                d.path().join("out").display()
            );
            let src = sources(d.path(), &body);
            let f = facts(&obs(OLD_BOOT, SECOND), "host", &src).await.unwrap();
            assert_eq!((f.end, f.ended_boots.len()), (End::Crash, 2));
            assert_eq!(f.hardware["reason"], "no_summary_file");
        }

        #[tokio::test]
        async fn every_failed_read_is_unknown_with_its_reason() {
            let d = tempfile::tempdir().unwrap();
            let wtmp = Some(Source::Wtmp);
            for (body, source, want) in [
                ("exit 0\n", wtmp, Reason::NoRecords),
                ("echo 'wtmp.db has no entries'\n", wtmp, Reason::NoRecords),
                // Complete-looking output from a failed command is not used.
                (
                    "echo 'reboot system boot 6 2026-12-31T06:51:30Z - x'; exit 1\n",
                    None,
                    Reason::ReadFailed,
                ),
                (
                    "echo 'reboot system boot 6 garbage - x'\n",
                    None,
                    Reason::ReadFailed,
                ),
                // More than the output cap, with no end in sight.
                ("exec cat /dev/zero\n", None, Reason::ReadFailed),
            ] {
                let src = sources(d.path(), body);
                assert_eq!(
                    reason(&src).await,
                    (End::Unknown, source, Some(want)),
                    "{body}"
                );
            }
            let missing = Sources {
                reader: Reader::Last {
                    program: d.path().join("no-such-last").display().to_string(),
                    leading: Vec::new(),
                },
                ..sources(d.path(), "")
            };
            let unsupported = Sources {
                reader: Reader::Unsupported,
                ..sources(d.path(), "")
            };
            for src in [missing, unsupported] {
                assert_eq!(
                    reason(&src).await,
                    (End::Unknown, None, Some(Reason::ToolMissing))
                );
            }
        }

        /// A first read that fails or hangs is tried once more; the event is
        /// written once, so nothing later could correct it.
        #[tokio::test]
        async fn a_failed_or_hung_read_is_tried_again() {
            for first in ["exit 1", "exec sleep 600"] {
                let d = tempfile::tempdir().unwrap();
                std::fs::write(d.path().join("out"), NODE4).unwrap();
                let dir = d.path().display();
                let body = format!(
                    "echo x >> '{dir}/runs'\n\
                     [ $(wc -l < '{dir}/runs') -ge 2 ] || {{ {first}; }}\ncat '{dir}/out'\n"
                );
                let src = Sources {
                    timeout: Duration::from_secs(5),
                    ..sources(d.path(), &body)
                };
                let f = facts(&obs(OLD_BOOT, SECOND), "host", &src).await.unwrap();
                assert_eq!((f.end, f.reason), (End::Crash, None), "{first}");
            }
        }

        /// A read that keeps failing stops at [`READ_ATTEMPTS`], and an answer
        /// is never asked for twice.
        #[tokio::test]
        async fn the_attempts_are_bounded() {
            for (last, runs) in [("exit 1", READ_ATTEMPTS), ("exit 0", 1)] {
                let d = tempfile::tempdir().unwrap();
                let log = d.path().join("runs");
                let src = sources(
                    d.path(),
                    &format!("echo x >> '{}'\n{last}\n", log.display()),
                );
                facts(&obs(OLD_BOOT, SECOND), "host", &src).await.unwrap();
                let ran = std::fs::read_to_string(&log).unwrap().lines().count();
                assert_eq!(ran, runs, "{last}");
            }
        }

        /// One deadline covers the probe and the read.
        #[tokio::test]
        async fn a_hung_read_is_cut_off_at_the_deadline() {
            let d = tempfile::tempdir().unwrap();
            for (version, body) in [(WTMPDB, "exec sleep 600\n"), ("exec sleep 600", "exit 0\n")] {
                let src = Sources {
                    timeout: Duration::from_millis(500),
                    ..sources_of(d.path(), version, body)
                };
                let started = std::time::Instant::now();
                assert_eq!(
                    reason(&src).await,
                    (End::Unknown, None, Some(Reason::TimedOut))
                );
                assert!(started.elapsed() < Duration::from_secs(300));
            }
        }

        /// The same rows, judged by the rule of the tool that printed them: a
        /// boot with no `shutdown` row and no word `crash` is a crash to
        /// util-linux and says nothing to `wtmpdb`. An unnamed tool is not
        /// read at all.
        #[tokio::test]
        async fn the_probe_picks_the_rule() {
            let d = tempfile::tempdir().unwrap();
            let ran = d.path().join("ran");
            let body = format!(
                "touch '{}'\necho 'reboot system boot 6 {RUNNING} still running'\n\
                 echo 'reboot system boot 6 {SECOND} still running'\n",
                ran.display()
            );
            for (version, end) in [(UTIL_LINUX, End::Crash), (WTMPDB, End::Unknown)] {
                let src = sources_of(d.path(), version, &body);
                let f = facts(&obs(OLD_BOOT, SECOND), "host", &src).await.unwrap();
                assert_eq!((f.end, f.source), (end, Some(Source::Wtmp)), "{version}");
            }
            std::fs::remove_file(&ran).unwrap();
            let src = sources_of(d.path(), "echo 'last 1.0'; exit 0", &body);
            assert_eq!(
                reason(&src).await,
                (End::Unknown, None, Some(Reason::ReadFailed))
            );
            assert!(!ran.exists(), "an unnamed tool's records were read");
        }

        /// No reboot, or no previous observation: nothing is forked. A WSL
        /// guest's reboot is answered without a fork too.
        #[tokio::test]
        async fn nothing_is_read_when_there_is_nothing_to_judge() {
            let d = tempfile::tempdir().unwrap();
            let ran = d.path().join("ran");
            let src = sources(d.path(), &format!("touch '{}'\n", ran.display()));
            assert_eq!(facts(&obs(NEW_BOOT, RUNNING), "host", &src).await, None);
            let first = collect(None, &after_reboot(None), "host", &src, t(NOW)).await;
            assert_eq!(first, None);
            let guest = facts(&obs(OLD_BOOT, SECOND), "wsl_guest", &src)
                .await
                .unwrap();
            assert_eq!(
                (guest.end, guest.source, guest.reason),
                (End::Unknown, None, Some(Reason::WslGuest))
            );
            assert_eq!(guest.hardware["reason"], "not_supported");
            assert!(!ran.exists(), "a read was forked");
            // The same sources DO fork on a host's reboot.
            facts(&obs(OLD_BOOT, SECOND), "host", &src).await.unwrap();
            assert!(ran.exists());
        }

        /// The event-log reader's path, driven with a fake binary.
        #[tokio::test]
        async fn the_event_log_reader_answers_through_the_same_path() {
            let d = tempfile::tempdir().unwrap();
            let body = "echo 'EventLog|6008|2026-12-31T06:51:50.0000000Z'; echo END\n";
            let Reader::Last { program, leading } = sources(d.path(), body).reader else {
                unreachable!("sources builds a Last reader")
            };
            let src = Sources {
                reader: Reader::EventLog {
                    program,
                    args: leading,
                },
                hardware_summary: None,
                ..sources(d.path(), body)
            };
            let f = facts(&obs(OLD_BOOT, SECOND), "host", &src).await.unwrap();
            assert_eq!(f.end, End::Crash);
            assert_eq!(f.source, Some(Source::WindowsEventLog));
            assert_eq!(f.hardware["reason"], "not_supported");
        }

        /// The largest event the contract allows stays under coord's bound on
        /// a detail; over it, coord refuses the event.
        #[tokio::test]
        async fn the_largest_event_fits_coords_detail_bound() {
            let d = tempfile::tempdir().unwrap();
            let start = t("2026-12-29T00:00:00Z");
            let mut body = String::from("cat <<'ROWS'\n");
            for i in 0..=40 {
                body += &boot_row(start + chrono::Duration::hours(i));
            }
            body += "ROWS\n";
            let summary = d.path().join("summary.json");
            let record = json!({
                "cpu": 4096, "bank": 255, "status": "0xffffffffffffffff",
                "severity": "uncorrected", "core_cpus": "9".repeat(64),
            });
            let doc = json!({
                "schema": 1, "boot_id": NEW_BOOT, "written_at": NOW,
                "hardware_errors": "reported", "reason": null,
                "previous_boot_errors": true, "bert_table": "present",
                "records": vec![record; 40], "records_truncated": true,
            });
            std::fs::write(&summary, doc.to_string()).unwrap();
            let src = Sources {
                hardware_summary: Some(summary),
                ..sources(d.path(), &body)
            };
            let current = rfc3339(start + chrono::Duration::hours(40));
            let prev = obs(OLD_BOOT, &rfc3339(start));
            let input = ObsInput {
                booted_at: Some(&current),
                ..after_reboot(None)
            };
            let f = collect(Some(&prev), &input, "host", &src, t(NOW))
                .await
                .unwrap();
            let input = ObsInput {
                reboot: Some(&f),
                ..input
            };
            let (ev, _) = derive(Some(&prev), &input, t(NOW));
            let detail = &ev[0].detail;
            assert_eq!(detail["ended_boots"].as_array().unwrap().len(), 20);
            assert_eq!(detail["hardware"]["records"].as_array().unwrap().len(), 32);
            let size = serde_json::to_vec(detail).unwrap().len();
            assert!(size < super::super::super::MAX_JSON_BYTES, "{size} bytes");
        }
    }
}
