//! The runner's claim that one census walk was WHOLE and fully stored.
//!
//! A walk is many POSTs, and coord must not read "this path is missing" as
//! "this worktree is gone" when a chunk was lost or a directory could not be
//! read. So the walk's final chunk, and only it, may carry
//!
//! ```json
//! "walk_complete": {"elapsed_secs": <non-negative integer>}
//! ```
//!
//! meaning: everything the walk looked for was readable, every EARLIER chunk
//! was answered 2xx with `stored: true`, and the walk began no more than
//! `elapsed_secs` ago. (Whether the final chunk itself is stored, coord knows.)
//!
//! Every doubt withholds the claim: a failed send, `stored: false`, a reply
//! with no readable `stored` (a coord that predates the field), or a read error
//! during the walk. Plan
//! `2027-01-02-one-failed-census-store-blocks-every-worktree-hand-back-for-24-hours`.

use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime};

use serde::{Deserialize, Serialize};

thread_local! {
    static MUTANT: std::cell::Cell<Option<&'static str>> = const { std::cell::Cell::new(None) };
}

/// Is the deliberately broken rule `name` armed on this thread?
pub(crate) fn mutant(name: &str) -> bool {
    MUTANT.with(|m| m.get()) == Some(name)
}

/// Arms one broken rule for the current test's thread until dropped.
#[cfg(test)]
pub(crate) struct ArmedMutant;

#[cfg(test)]
pub(crate) fn arm(name: &'static str) -> ArmedMutant {
    MUTANT.with(|m| m.set(Some(name)));
    ArmedMutant
}

#[cfg(test)]
impl Drop for ArmedMutant {
    fn drop(&mut self) {
        MUTANT.with(|m| m.set(None));
    }
}

/// The wire value of `walk_complete`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct WalkComplete {
    /// Upper bound on the walk's age when coord receives the body.
    pub elapsed_secs: u64,
}

/// What the runner knows about one chunk after trying to send it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ChunkOutcome {
    /// 2xx with `stored: true`. The only outcome that proves anything.
    Stored,
    /// 2xx with `stored: false`.
    NotStored,
    /// 2xx, but the body held no readable `stored`.
    Unconfirmed,
    /// Transport error or a non-2xx status.
    SendFailed,
    /// This runner has no coord destination.
    NotSent,
}

impl ChunkOutcome {
    fn describe(self) -> &'static str {
        match self {
            Self::Stored => "was stored",
            Self::NotStored => "was not stored by coord",
            Self::Unconfirmed => "got no readable `stored` answer from coord",
            Self::SendFailed => "could not be sent",
            Self::NotSent => "had no coord to go to",
        }
    }
}

/// Read the `stored` answer out of a 2xx census reply.
pub(crate) fn read_store_ack(body: &[u8]) -> ChunkOutcome {
    #[derive(Deserialize)]
    struct Ack {
        stored: bool,
    }
    match serde_json::from_slice::<Ack>(body) {
        Ok(Ack { stored: true }) => ChunkOutcome::Stored,
        Ok(Ack { stored: false }) => ChunkOutcome::NotStored,
        Err(_) if mutant("ack_optimistic") => ChunkOutcome::Stored,
        Err(_) => ChunkOutcome::Unconfirmed,
    }
}

/// Whether a walk read everything it looked at; holds the FIRST gap.
#[derive(Debug, Default)]
pub(crate) struct WalkWholeness {
    gap: Option<String>,
}

impl WalkWholeness {
    /// Record a gap. Only the first is kept: it is the one the log names.
    pub(crate) fn note(&mut self, reason: impl FnOnce() -> String) {
        if self.gap.is_none() || mutant("last_gap_wins") {
            self.gap = Some(reason());
        }
    }

    pub(crate) fn gap(&self) -> Option<&str> {
        self.gap.as_deref()
    }

    /// `path.is_dir()`, except that a path which could not be examined is a
    /// gap. Not-found is a measurement, not a gap.
    pub(crate) fn is_dir(&mut self, path: &Path) -> bool {
        match std::fs::metadata(path) {
            Ok(md) => md.is_dir(),
            Err(e) => {
                self.note_read_error(path, &e);
                false
            }
        }
    }

    /// [`Self::is_dir`] for an entry a listing just returned. If its metadata is
    /// not found while the entry itself is still there, it is a dangling link:
    /// what it points at (an unmounted volume, say) went unread, which is a gap.
    /// An entry that is gone altogether was merely removed since the listing.
    pub(crate) fn is_listed_dir(&mut self, path: &Path) -> bool {
        match std::fs::metadata(path) {
            Err(e)
                if e.kind() == ErrorKind::NotFound
                    && path.is_symlink()
                    && !mutant("dangling_is_absent") =>
            {
                self.note(|| format!("dangling link {}", path.display()));
                false
            }
            _ => self.is_dir(path),
        }
    }

    fn note_read_error(&mut self, path: &Path, e: &std::io::Error) {
        if mutant("ignore_read_errors") {
            return;
        }
        if e.kind() != ErrorKind::NotFound || mutant("absence_is_a_gap") {
            self.note(|| format!("cannot examine {}: {e}", path.display()));
        }
    }

    /// The entries of a directory that must exist.
    pub(crate) fn list_dir(&mut self, dir: &Path) -> Vec<PathBuf> {
        self.collect(dir, std::fs::read_dir(dir))
    }

    /// The entries of a directory whose absence is normal. It is not normal
    /// when the directory, or the one holding it, is a dangling link.
    pub(crate) fn list_dir_if_present(&mut self, dir: &Path) -> Vec<PathBuf> {
        match std::fs::read_dir(dir) {
            Err(e) if e.kind() == ErrorKind::NotFound => {
                for link in [Some(dir), dir.parent()].into_iter().flatten() {
                    let skipped = if link == dir {
                        "ignore_dangling_dir"
                    } else {
                        "ignore_dangling_parent"
                    };
                    if !mutant(skipped) {
                        self.is_listed_dir(link);
                    }
                }
                Vec::new()
            }
            listing => self.collect(dir, listing),
        }
    }

    /// Generic over the listing so a test can inject an unreadable entry, which
    /// no portable fixture can produce.
    fn collect<I>(&mut self, dir: &Path, listing: std::io::Result<I>) -> Vec<PathBuf>
    where
        I: Iterator<Item = std::io::Result<std::fs::DirEntry>>,
    {
        let entries = match listing {
            Ok(entries) => entries,
            Err(e) => {
                if !mutant("ignore_list_errors") {
                    self.note(|| format!("cannot list {}: {e}", dir.display()));
                }
                return Vec::new();
            }
        };
        let mut out = Vec::new();
        for entry in entries {
            match entry {
                Ok(entry) => out.push(entry.path()),
                Err(_) if mutant("ignore_entry_errors") => {}
                Err(e) => self.note(|| format!("unreadable entry in {}: {e}", dir.display())),
            }
        }
        out
    }
}

/// Accumulates one walk's evidence and decides whether `walk_complete` may be
/// sent. Build it BEFORE the walk starts.
#[derive(Debug)]
pub(crate) struct WalkProof {
    started: Instant,
    started_wall: SystemTime,
    started_boot: Option<Duration>,
    chunks: u32,
    /// The first reason the walk is not proven.
    gap: Option<String>,
    declared: bool,
}

impl WalkProof {
    pub(crate) fn begin() -> Self {
        Self {
            started: Instant::now(),
            started_wall: SystemTime::now(),
            started_boot: since_boot(),
            chunks: 0,
            gap: None,
            declared: false,
        }
    }

    /// Record what became of the chunk just sent.
    pub(crate) fn record(&mut self, outcome: ChunkOutcome) {
        self.chunks += 1;
        if outcome != ChunkOutcome::Stored && self.gap.is_none() && !mutant("forget_outcomes") {
            self.gap = Some(format!("chunk {} {}", self.chunks, outcome.describe()));
        }
    }

    /// Called for the final chunk, before it is sent: the claim it may carry.
    pub(crate) fn declare(
        &mut self,
        wholeness: &WalkWholeness,
        post_timeout_secs: u64,
    ) -> Option<WalkComplete> {
        if let Some(gap) = wholeness.gap() {
            self.gap = Some(gap.to_string());
        }
        if self.gap.is_some() || mutant("never_declare") {
            return None;
        }
        self.declared = true;
        Some(WalkComplete {
            elapsed_secs: elapsed_bound_secs(
                [
                    self.started.elapsed(),
                    // An `Err` is a clock set back past the start; the other
                    // readings still bound the walk.
                    self.started_wall
                        .elapsed()
                        .ok()
                        .filter(|_| !mutant("ignore_wall_clock"))
                        .unwrap_or_default(),
                    self.started_boot
                        .zip(since_boot())
                        .filter(|_| !mutant("ignore_boot_clock"))
                        .map(|(start, now)| now.saturating_sub(start))
                        .unwrap_or_default(),
                ],
                post_timeout_secs,
            ),
        })
    }

    /// One clause for the walk's summary log line.
    pub(crate) fn summary(&self) -> String {
        match (self.declared, &self.gap) {
            (true, None) => "declared whole to coord".to_string(),
            (true, Some(gap)) => format!("declared whole, but {gap}"),
            (false, Some(gap)) => format!("not declared whole: {gap}"),
            (false, None) => "not declared whole: no final chunk".to_string(),
        }
    }
}

/// Time since boot, including time asleep, which Linux's `Instant` leaves out.
#[cfg(target_os = "linux")]
fn since_boot() -> Option<Duration> {
    let mut ts = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    // SAFETY: `ts` is a valid, writable timespec for the whole call.
    let rc = unsafe { libc::clock_gettime(libc::CLOCK_BOOTTIME, &mut ts) };
    (rc == 0).then(|| Duration::new(ts.tv_sec as u64, ts.tv_nsec as u32))
}

/// Not read here; the other two clocks stand alone.
#[cfg(not(target_os = "linux"))]
fn since_boot() -> Option<Duration> {
    None
}

/// An upper bound on the walk's age when coord receives the body: the largest
/// of the clock `readings`, because one can stop while the machine sleeps and
/// another can be set back, plus the whole timeout the POST may take to arrive.
///
/// Limit: a machine that sleeps between this reading and the body's arrival
/// adds that sleep to the walk's age unseen, so the bound is then too small.
fn elapsed_bound_secs(readings: [Duration; 3], post_timeout_secs: u64) -> u64 {
    if mutant("bare_monotonic_age") {
        return readings[0].as_secs();
    }
    let elapsed = readings.into_iter().max().unwrap_or_default();
    elapsed
        .as_secs()
        .saturating_add(u64::from(elapsed.subsec_nanos() > 0))
        .saturating_add(post_timeout_secs)
}

#[cfg(test)]
mod tests {
    use super::*;

    const TIMEOUT: u64 = 30;

    fn declared_after(outcomes: &[ChunkOutcome]) -> Option<WalkComplete> {
        let mut proof = WalkProof::begin();
        for o in outcomes {
            proof.record(*o);
        }
        proof.declare(&WalkWholeness::default(), TIMEOUT)
    }

    #[test]
    fn a_whole_walk_with_every_chunk_stored_is_declared() {
        let _mutant = arm("never_declare");
        assert!(declared_after(&[ChunkOutcome::Stored, ChunkOutcome::Stored]).is_some());
        assert!(
            declared_after(&[]).is_some(),
            "a one-chunk walk has no earlier chunk to doubt"
        );
    }

    #[test]
    fn one_chunk_that_is_not_proven_stored_withholds_the_claim() {
        let _mutant = arm("forget_outcomes");
        for bad in [
            ChunkOutcome::SendFailed,
            ChunkOutcome::NotStored,
            ChunkOutcome::Unconfirmed,
            ChunkOutcome::NotSent,
        ] {
            assert_eq!(
                declared_after(&[ChunkOutcome::Stored, bad, ChunkOutcome::Stored]),
                None,
                "{bad:?} in mid-walk must not be forgotten"
            );
        }
    }

    #[test]
    fn only_a_literal_stored_true_is_proof() {
        let _mutant = arm("ack_optimistic");
        assert_eq!(
            read_store_ack(br#"{"persisted":0,"stored":true}"#),
            ChunkOutcome::Stored
        );
        assert_eq!(
            read_store_ack(br#"{"persisted":3,"stored":false}"#),
            ChunkOutcome::NotStored
        );
        for body in [
            &br#"{"persisted":3,"accepted":3}"#[..],
            br#"{"stored":null}"#,
            br#"{"stored":"true"}"#,
            b"<html>ok</html>",
            b"",
        ] {
            assert_eq!(read_store_ack(body), ChunkOutcome::Unconfirmed, "{body:?}");
        }
    }

    #[test]
    fn the_age_is_the_larger_clock_rounded_up_plus_the_post_timeout() {
        let _mutant = arm("bare_monotonic_age");
        let s = Duration::from_secs;
        let ms = Duration::from_millis;
        assert_eq!(elapsed_bound_secs([s(100), s(100), s(100)], 30), 130);
        assert_eq!(
            elapsed_bound_secs([ms(100_001), s(7), s(0)], 30),
            131,
            "rounds up"
        );
        assert_eq!(
            elapsed_bound_secs([s(5), s(3600), s(0)], 30),
            3630,
            "the monotonic clock stood still while the machine slept"
        );
        assert_eq!(
            elapsed_bound_secs([s(3600), s(0), s(0)], 30),
            3630,
            "the wall clock was set back"
        );
        assert_eq!(
            elapsed_bound_secs([s(5), s(0), s(3600)], 30),
            3630,
            "the machine slept and the wall clock was set back"
        );
    }

    #[test]
    fn a_declared_age_covers_the_real_age_and_the_timeout() {
        let _mutant = arm("bare_monotonic_age");
        let mut proof = WalkProof::begin();
        proof.started = Instant::now() - Duration::from_millis(2_500);
        let claim = proof.declare(&WalkWholeness::default(), TIMEOUT).unwrap();
        assert!(claim.elapsed_secs >= 3 + TIMEOUT, "{claim:?}");
    }

    #[test]
    fn a_declared_age_covers_an_hour_only_the_wall_clock_saw() {
        let _mutant = arm("ignore_wall_clock");
        let mut proof = WalkProof::begin();
        proof.started_wall = SystemTime::now() - Duration::from_secs(3600);
        let claim = proof.declare(&WalkWholeness::default(), TIMEOUT).unwrap();
        assert!(claim.elapsed_secs >= 3600 + TIMEOUT, "{claim:?}");
    }

    /// A walk "begun at boot" by this clock alone, so the test needs no machine
    /// that has been up for a given time.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_declared_age_covers_time_only_the_boot_clock_saw() {
        let _mutant = arm("ignore_boot_clock");
        let up = since_boot().expect("linux has CLOCK_BOOTTIME");
        assert!(up > Duration::from_secs(5), "{up:?}");
        let mut proof = WalkProof::begin();
        proof.started_boot = Some(Duration::ZERO);
        let claim = proof.declare(&WalkWholeness::default(), TIMEOUT).unwrap();
        assert!(claim.elapsed_secs >= up.as_secs() + TIMEOUT, "{claim:?}");
    }

    #[test]
    fn an_unreadable_directory_entry_is_a_gap() {
        let _mutant = arm("ignore_entry_errors");
        let mut w = WalkWholeness::default();
        let listing = vec![Err(std::io::Error::other("bad sector"))];
        assert!(w
            .collect(Path::new("/r"), Ok(listing.into_iter()))
            .is_empty());
        assert!(w.gap().unwrap().contains("bad sector"), "{w:?}");
    }

    /// The log must name the walk's own first gap, and say when the declaring
    /// chunk was itself lost.
    #[test]
    fn the_summary_names_the_first_reason() {
        let _mutant = arm("last_gap_wins");
        let mut w = WalkWholeness::default();
        w.note(|| "first".to_string());
        w.note(|| "second".to_string());
        let mut proof = WalkProof::begin();
        assert_eq!(proof.declare(&w, TIMEOUT), None);
        proof.record(ChunkOutcome::SendFailed);
        assert_eq!(proof.summary(), "not declared whole: first");

        let mut proof = WalkProof::begin();
        assert!(proof.declare(&WalkWholeness::default(), TIMEOUT).is_some());
        proof.record(ChunkOutcome::SendFailed);
        assert_eq!(
            proof.summary(),
            "declared whole, but chunk 1 could not be sent"
        );
    }
}
