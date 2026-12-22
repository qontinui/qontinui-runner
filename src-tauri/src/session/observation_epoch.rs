//! The OBSERVATION EPOCH — the last instant the liveness poll could actually
//! SEE the process table (plan
//! `2026-10-28-force-exited-runner-strands-open-sessions-out-of-the-restore-set`,
//! Phase 2).
//!
//! ## Why this exists
//!
//! Restore admission keeps an `open` row only when it was seen alive within
//! [`RESTORABLE_OPEN_ANCHOR_GRACE_MS`](crate::session::session_lifecycle_store)
//! of an anchor. A row's `last_seen_at` only advances when the poll TOUCHES it,
//! and the poll only touches a row on a tick whose process snapshot succeeded
//! (a failed snapshot makes `classify` return `Skip` for every matched row). So
//! a stretch of failed snapshots freezes every row's stamp while later stamps —
//! a spawn, the clean-shutdown marker — keep moving the anchor. On 2026-10-27
//! that stranded 64 of 65 open sessions: no touch landed for 77 minutes before
//! the marker, so every row read as 38+ minutes stale.
//!
//! A row is stale only if the runner LOOKED, could see, and did not find it
//! alive. This module records when it last could see: `observed_ok_at`, the
//! capture instant of the last poll tick whose snapshot succeeded AND whose
//! per-record classify pass ran to completion (so every live row it saw was
//! touched no earlier than this instant). Admission then measures an open row
//! against `min(anchor, observed_ok_at)` — an unobservable stretch is UNKNOWN,
//! never evidence of death.
//!
//! ## Two values, two processes
//!
//! - [`ObservationEpoch::prior_observed`] — the last epoch any EARLIER process
//!   of this instance wrote, read from disk once at [`ObservationEpoch::open`],
//!   BEFORE this process writes. Normally that is the prior process's; a prior
//!   process that never completed a successful tick leaves an older one in
//!   place, and then every row it wrote postdates that epoch and is admitted
//!   (the never-looked rule), bounded by the `OPEN_STALE_MS` prune. The value
//!   never moves afterwards, so nothing this process does (a restore's
//!   re-asserts, its own successful ticks) can move the window the prior
//!   cohort is judged against. The record's `bootMs` names the writer, and
//!   [`ObservationEpoch::open`] logs it.
//! - [`ObservationEpoch::current_observed`] — THIS process's last successful
//!   tick, in memory. It anchors rows this process wrote: if this process never
//!   observed successfully, nothing it wrote is stale.
//!
//! ## Rows a tick held without judging them
//!
//! A successful tick is evidence about the rows it could judge, not about the
//! rows it deliberately did not. The boot-census hold
//! (`session_lifecycle_store::boot_restore_hold`) keeps a latched restorable
//! row open while its page has not been restored, and such a row has no
//! terminal to observe by construction. So each write also records those ids
//! ([`EpochRecord::held_unjudged`]); the next boot reads them as
//! [`ObservationEpoch::prior_held_unjudged`] and admits those rows by that
//! hold, exactly as an account-held row is admitted, instead of measuring them
//! against an epoch that never looked at them. Without it the hold would last
//! one process: the next restart before the page is opened would drop them.
//!
//! ## Storage
//!
//! `observation-epoch.json` (`{observedOkAt, bootMs, heldUnjudged?}`) beside the shutdown
//! marker, INSTANCE-scoped through [`crate::instance::scope_path`] exactly as
//! [`crate::session::shutdown_marker::marker_path`] is, so a temp runner never
//! reads the primary's epoch. Atomic temp-file + rename. Absent or corrupt
//! reads as `None` — the first boot after the upgrade anchors open rows to the
//! prior process's stamps alone, and says so once.

use std::path::{Path, PathBuf};
use std::sync::Mutex;

use serde::{Deserialize, Serialize};
use tracing::{info, warn};

use crate::session::session_lifecycle_store::RESTORABLE_OPEN_ANCHOR_GRACE_MS;

/// The sidecar's file name (the directory is instance-scoped).
pub const EPOCH_FILE_NAME: &str = "observation-epoch.json";

/// Logged once at boot when there is no prior epoch to anchor against.
pub const NO_EPOCH_NOTICE: &str = "restore admission: no observation epoch — anchoring open rows to the prior process's stamps (plus the clean marker when its teardown finished)";

/// The persisted epoch.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct EpochRecord {
    /// Unix millis — the capture instant of the last fully-classified poll
    /// tick whose process snapshot succeeded.
    pub observed_ok_at: i64,
    /// Unix millis at which the process that wrote it booted (provenance).
    pub boot_ms: i64,
    /// The `claude_session_id`s that tick held open WITHOUT judging them: rows
    /// of the boot-latched restorable set still waiting for their page's
    /// restore (see the module doc). `observed_ok_at` says nothing about them.
    /// Absent in an epoch written before the field existed, which reads empty.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub held_unjudged: Vec<String>,
}

/// The two values restore admission reads (see
/// `session_lifecycle_store::RestoreAnchors`). `Default` = no epoch at all.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Observed {
    /// [`ObservationEpoch::prior_observed`].
    pub prior: Option<i64>,
    /// [`ObservationEpoch::current_observed`].
    pub current: Option<i64>,
}

/// Resolve this instance's epoch path — the same directory as the shutdown
/// marker.
pub fn epoch_path() -> PathBuf {
    let runner_dir = qontinui_runner_lib::ambient::runner_dir_or_cwd();
    crate::instance::scope_path(&runner_dir).join(EPOCH_FILE_NAME)
}

/// One process's view of the observation epoch. Open it once at boot.
#[derive(Debug)]
pub struct ObservationEpoch {
    path: PathBuf,
    boot_ms: i64,
    /// Latched at [`Self::open`], before this process's first write.
    prior: Option<EpochRecord>,
    /// This process's last successful, fully-classified tick.
    current: Mutex<Option<i64>>,
    /// The failed-snapshot episode in progress (see [`starvation_notice`]).
    starvation: Mutex<StarvationState>,
}

/// One snapshot-failure episode: the run of failed ticks since the last
/// successful one.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub(crate) struct StarvationState {
    /// Failed ticks in this episode.
    ticks_skipped: u32,
    /// Whether this episode has already logged its warning.
    warned: bool,
}

/// What a tick asks the poll to log about snapshot starvation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum StarvationNotice {
    /// The episode first reached [`RESTORABLE_OPEN_ANCHOR_GRACE_MS`] starved.
    Warn { starved_ms: i64, ticks_skipped: u32 },
    /// The first successful tick after a warned episode.
    Recovered { starved_ms: i64, ticks_skipped: u32 },
}

/// Decide what, if anything, this tick should log about snapshot starvation.
/// `since_ms` is the last instant this process observed successfully (its
/// boot instant when it never has). A failed tick extends the episode; the
/// warning fires once, on the first failed tick starved for at least the
/// restore-admission grace. The next successful tick ends the episode, and
/// reports recovery only if the episode warned.
pub(crate) fn starvation_notice(
    state: &mut StarvationState,
    snapshot_ok: bool,
    captured_at_ms: i64,
    since_ms: i64,
) -> Option<StarvationNotice> {
    let starved_ms = captured_at_ms.saturating_sub(since_ms);
    if snapshot_ok {
        let ended = std::mem::take(state);
        return ended.warned.then_some(StarvationNotice::Recovered {
            starved_ms,
            ticks_skipped: ended.ticks_skipped,
        });
    }
    state.ticks_skipped = state.ticks_skipped.saturating_add(1);
    if state.warned || starved_ms < RESTORABLE_OPEN_ANCHOR_GRACE_MS {
        return None;
    }
    state.warned = true;
    Some(StarvationNotice::Warn {
        starved_ms,
        ticks_skipped: state.ticks_skipped,
    })
}

impl ObservationEpoch {
    /// Latch the prior process's epoch from `path` and log once when there is
    /// none. `boot_ms` is THIS process's boot instant, stamped into every
    /// write.
    pub fn open(path: &Path, boot_ms: i64) -> Self {
        let epoch = Self {
            path: path.to_path_buf(),
            boot_ms,
            prior: read_epoch(path),
            current: Mutex::new(None),
            starvation: Mutex::new(StarvationState::default()),
        };
        match &epoch.prior {
            None => info!(path = %path.display(), "{NO_EPOCH_NOTICE}"),
            Some(prior) => info!(
                path = %path.display(),
                observed_ok_at = prior.observed_ok_at,
                writer_boot_ms = prior.boot_ms,
                held_unjudged = prior.held_unjudged.len(),
                "restore admission: latched the prior observation epoch"
            ),
        }
        epoch
    }

    /// The line [`Self::open`] logs at boot, if any.
    pub fn boot_notice(&self) -> Option<&'static str> {
        self.prior.is_none().then_some(NO_EPOCH_NOTICE)
    }

    /// The PRIOR process's last observation instant (never this process's).
    pub fn prior_observed(&self) -> Option<i64> {
        self.prior.as_ref().map(|p| p.observed_ok_at)
    }

    /// The rows the PRIOR process's last successful tick held without judging
    /// them ([`EpochRecord::held_unjudged`]); empty when there is no prior
    /// epoch or it predates the field.
    pub fn prior_held_unjudged(&self) -> &[String] {
        self.prior
            .as_ref()
            .map_or(&[], |p| p.held_unjudged.as_slice())
    }

    /// THIS process's last successful, fully-classified tick.
    pub fn current_observed(&self) -> Option<i64> {
        self.current
            .lock()
            .map(|c| *c)
            .unwrap_or_else(|e| *e.into_inner())
    }

    /// Both admission inputs at once.
    pub fn observed(&self) -> Observed {
        Observed {
            prior: self.prior_observed(),
            current: self.current_observed(),
        }
    }

    /// The liveness poll's one call, made once per tick AFTER the per-record
    /// classify loop has finished: advance the epoch to the snapshot's
    /// `captured_at_ms` iff that snapshot succeeded. A failed snapshot makes
    /// classify `Skip` every matched row, so nothing was touched and nothing
    /// was observed — the epoch must not move. Returns whether it advanced.
    /// `held_unjudged` is the ids that tick held without judging them (the
    /// boot-census hold), carried to the next boot with the epoch.
    pub fn record_tick(
        &self,
        snapshot_ok: bool,
        captured_at_ms: i64,
        held_unjudged: &[String],
    ) -> bool {
        let since_ms = self.current_observed().unwrap_or(self.boot_ms);
        let notice = {
            let mut st = self.starvation.lock().unwrap_or_else(|e| e.into_inner());
            starvation_notice(&mut st, snapshot_ok, captured_at_ms, since_ms)
        };
        match notice {
            Some(StarvationNotice::Warn {
                starved_ms,
                ticks_skipped,
            }) => warn!(
                starved_min = starved_ms / 60_000,
                ticks_skipped,
                since_ms,
                "restore admission: process snapshots have failed — rows are not being touched and admission stays anchored to the last successful tick"
            ),
            Some(StarvationNotice::Recovered {
                starved_ms,
                ticks_skipped,
            }) => info!(
                starved_min = starved_ms / 60_000,
                ticks_skipped,
                "restore admission: process snapshots recovered"
            ),
            None => {}
        }
        if !snapshot_ok {
            return false;
        }
        self.record(captured_at_ms, held_unjudged);
        true
    }

    /// Record a successful observation at `at` that held nothing unjudged.
    pub fn record_ok(&self, at: i64) {
        self.record(at, &[]);
    }

    /// Record a successful observation at `at` — in memory for this process,
    /// and on disk for the next one. A write failure is logged and leaves the
    /// prior file in place (the next boot then anchors to an older epoch,
    /// which only admits more).
    fn record(&self, at: i64, held_unjudged: &[String]) {
        match self.current.lock() {
            Ok(mut c) => *c = Some(at),
            Err(e) => *e.into_inner() = Some(at),
        }
        let rec = EpochRecord {
            observed_ok_at: at,
            boot_ms: self.boot_ms,
            held_unjudged: held_unjudged.to_vec(),
        };
        if let Err(e) = write_atomic(&self.path, &rec) {
            warn!(
                error = %e,
                path = %self.path.display(),
                "observation_epoch: write failed — epoch not persisted"
            );
        }
    }
}

fn read_epoch(path: &Path) -> Option<EpochRecord> {
    let bytes = std::fs::read(path).ok()?;
    match serde_json::from_slice::<EpochRecord>(&bytes) {
        Ok(r) => Some(r),
        Err(e) => {
            warn!(
                error = %e,
                path = %path.display(),
                "observation_epoch: corrupt epoch — treating as absent"
            );
            None
        }
    }
}

fn write_atomic(path: &Path, rec: &EpochRecord) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let tmp = path.with_extension("json.tmp");
    let bytes = serde_json::to_vec_pretty(rec).map_err(std::io::Error::other)?;
    std::fs::write(&tmp, &bytes)?;
    std::fs::rename(tmp, path)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    const T: i64 = 1_700_000_000_000;

    const GRACE: i64 = RESTORABLE_OPEN_ANCHOR_GRACE_MS;

    fn fail(st: &mut StarvationState, at: i64, since: i64) -> Option<StarvationNotice> {
        starvation_notice(st, false, at, since)
    }

    #[test]
    fn no_failed_ticks_is_silent() {
        let mut st = StarvationState::default();
        assert_eq!(starvation_notice(&mut st, true, T, T - 45_000), None);
        assert_eq!(st, StarvationState::default());
    }

    #[test]
    fn warns_at_the_grace_boundary_inclusive() {
        let mut st = StarvationState::default();
        assert_eq!(fail(&mut st, T + GRACE - 1_000, T), None);
        assert!(matches!(
            fail(&mut st, T + GRACE, T),
            Some(StarvationNotice::Warn { .. })
        ));
        let mut st = StarvationState::default();
        assert!(matches!(
            fail(&mut st, T + GRACE + 1_000, T),
            Some(StarvationNotice::Warn { .. })
        ));
    }

    #[test]
    fn warns_once_per_episode() {
        let mut st = StarvationState::default();
        assert!(fail(&mut st, T + GRACE, T).is_some());
        assert_eq!(fail(&mut st, T + GRACE + 45_000, T), None);
        assert_eq!(fail(&mut st, T + GRACE + 90_000, T), None);
    }

    #[test]
    fn recovery_is_reported_once_and_only_after_a_warning() {
        let mut st = StarvationState::default();
        assert_eq!(fail(&mut st, T + 45_000, T), None);
        assert_eq!(starvation_notice(&mut st, true, T + 90_000, T), None);

        assert!(fail(&mut st, T + GRACE, T).is_some());
        assert!(matches!(
            starvation_notice(&mut st, true, T + GRACE + 45_000, T),
            Some(StarvationNotice::Recovered {
                ticks_skipped: 1,
                ..
            })
        ));
        assert_eq!(
            starvation_notice(&mut st, true, T + GRACE + 90_000, T),
            None
        );
    }

    #[test]
    fn a_second_episode_warns_again() {
        let mut st = StarvationState::default();
        assert!(fail(&mut st, T + GRACE, T).is_some());
        assert!(starvation_notice(&mut st, true, T + GRACE + 45_000, T).is_some());
        let t2 = T + GRACE + 45_000;
        assert_eq!(fail(&mut st, t2 + 45_000, t2), None);
        assert!(fail(&mut st, t2 + GRACE, t2).is_some());
    }

    #[test]
    fn never_observed_measures_from_boot() {
        let dir = tempdir().unwrap();
        let e = ObservationEpoch::open(&dir.path().join(EPOCH_FILE_NAME), T);
        assert_eq!(e.current_observed(), None);
        assert!(!e.record_tick(false, T + GRACE - 1, &[]));
        assert!(!e.record_tick(false, T + GRACE, &[]));
        let st = e.starvation.lock().unwrap().clone();
        assert!(st.warned);
        assert_eq!(st.ticks_skipped, 2);
        assert!(e.record_tick(true, T + GRACE + 45_000, &[]));
        assert_eq!(*e.starvation.lock().unwrap(), StarvationState::default());
    }

    #[test]
    fn absent_epoch_is_none_and_says_so_once() {
        let dir = tempdir().unwrap();
        let e = ObservationEpoch::open(&dir.path().join(EPOCH_FILE_NAME), T);
        assert_eq!(e.prior_observed(), None);
        assert_eq!(e.current_observed(), None);
        assert_eq!(e.boot_notice(), Some(NO_EPOCH_NOTICE));
    }

    #[test]
    fn corrupt_epoch_is_none() {
        let dir = tempdir().unwrap();
        let path = dir.path().join(EPOCH_FILE_NAME);
        std::fs::write(&path, b"{not json").unwrap();
        let e = ObservationEpoch::open(&path, T);
        assert_eq!(e.prior_observed(), None);
        assert_eq!(e.boot_notice(), Some(NO_EPOCH_NOTICE));
    }

    #[test]
    fn a_second_boot_reads_the_first_boots_epoch() {
        let dir = tempdir().unwrap();
        let path = dir.path().join(EPOCH_FILE_NAME);
        let first = ObservationEpoch::open(&path, T);
        assert!(first.record_tick(true, T + 60_000, &[]));
        assert!(first.record_tick(true, T + 105_000, &[]));

        let second = ObservationEpoch::open(&path, T + 3_600_000);
        assert_eq!(second.prior_observed(), Some(T + 105_000));
        assert_eq!(second.boot_notice(), None);
        assert_eq!(second.current_observed(), None);
        let on_disk: EpochRecord = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        assert_eq!(
            on_disk,
            EpochRecord {
                observed_ok_at: T + 105_000,
                boot_ms: T,
                held_unjudged: Vec::new(),
            }
        );
    }

    /// The rows a tick held without judging them reach the next boot with the
    /// epoch; the latest successful tick's set replaces the earlier one, a
    /// failed tick keeps it, and an epoch written before the field existed
    /// reads as holding nothing.
    #[test]
    fn held_unjudged_rows_reach_the_next_boot() {
        let dir = tempdir().unwrap();
        let path = dir.path().join(EPOCH_FILE_NAME);
        let first = ObservationEpoch::open(&path, T);
        let held = vec!["held-a".to_string(), "held-b".to_string()];
        assert!(first.record_tick(true, T + 45_000, &held[..1]));
        assert!(first.record_tick(true, T + 90_000, &held));
        assert!(!first.record_tick(false, T + 135_000, &[]));

        let second = ObservationEpoch::open(&path, T + 3_600_000);
        assert_eq!(second.prior_observed(), Some(T + 90_000));
        assert_eq!(second.prior_held_unjudged(), held.as_slice());

        std::fs::write(&path, br#"{"observedOkAt": 5, "bootMs": 1}"#).unwrap();
        let pre_field = ObservationEpoch::open(&path, T);
        assert_eq!(pre_field.prior_observed(), Some(5));
        assert!(pre_field.prior_held_unjudged().is_empty());
    }

    /// This process's own ticks move `current_observed` only: the prior value
    /// was latched before its first write.
    #[test]
    fn this_process_epoch_does_not_feed_prior() {
        let dir = tempdir().unwrap();
        let path = dir.path().join(EPOCH_FILE_NAME);
        ObservationEpoch::open(&path, T).record_ok(T + 1_000);

        let e = ObservationEpoch::open(&path, T + 3_600_000);
        e.record_ok(T + 5 * 3_600_000);
        assert_eq!(e.prior_observed(), Some(T + 1_000));
        assert_eq!(e.current_observed(), Some(T + 5 * 3_600_000));
    }

    /// Mutation (b): a failed snapshot observed nothing — neither the
    /// in-memory nor the on-disk epoch may move.
    #[test]
    fn epoch_is_not_advanced_by_a_failed_snapshot() {
        let dir = tempdir().unwrap();
        let path = dir.path().join(EPOCH_FILE_NAME);
        let e = ObservationEpoch::open(&path, T);
        assert!(e.record_tick(true, T + 45_000, &[]));
        assert!(!e.record_tick(false, T + 90_000, &[]));
        assert_eq!(e.current_observed(), Some(T + 45_000));
        assert_eq!(
            ObservationEpoch::open(&path, T + 1).prior_observed(),
            Some(T + 45_000)
        );
    }

    /// Mutation (d): the poll must advance the epoch only AFTER its per-record
    /// classify loop — the loop is where the KeepAlive touches land, so an
    /// epoch stamped before it (a tick that stalls between snapshot and
    /// touches) would claim an observation no row reflects and recreate the
    /// strand. The poll loop lives in `main.rs` (an async closure over the
    /// whole runtime), so this pins the ORDER at the call site: exactly one
    /// `record_tick` call, OUTSIDE the per-record classify loop (after the
    /// brace that closes `for rec in &open`, so no arm can host it) and before
    /// the tick's held-records log that follows the loop.
    #[test]
    fn epoch_not_advanced_by_a_tick_that_never_classified() {
        let main_rs = std::fs::read_to_string(
            Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("src")
                .join("main.rs"),
        )
        .unwrap();
        let calls: Vec<usize> = main_rs
            .match_indices(".record_tick(")
            .map(|(i, _)| i)
            .collect();
        assert_eq!(
            calls.len(),
            1,
            "exactly one record_tick call site in main.rs"
        );
        let touch = main_rs
            .find("poll_lifecycle_store.note_poll_keep_alive(")
            .expect("the poll's KeepAlive (`note_poll_keep_alive`, which touches)");
        // The KeepAlive must pass the tick's COMPUTED match — only a match on
        // the record's own terminal id marks it bound by this process, and a
        // constant `Direct` would let a `(page_id, title, working_dir)`
        // fallback match shield a dead pane's record from its eviction (plan
        // `2026-10-21-account-migration-strands-subagent-transcripts-and-forks-live-sessions`,
        // #3519 review r3 A2 / r4 A3).
        let keep_alive_end = touch + sub(&main_rs, touch, main_rs.len()).find(';').unwrap();
        let keep_alive = sub(&main_rs, touch, keep_alive_end);
        let args: Vec<&str> = keep_alive
            .trim_start_matches("poll_lifecycle_store.note_poll_keep_alive(")
            .trim_end_matches(')')
            .split(',')
            .map(str::trim)
            .filter(|a| !a.is_empty())
            .collect();
        assert_eq!(
            args,
            vec!["&rec.claude_session_id", "terminal_match"],
            "the KeepAlive passes the record's id and the tick's computed match: {keep_alive}"
        );
        let header = sub(&main_rs, 0, touch)
            .rfind("for rec in &open {")
            .expect("the classify loop that hosts the touch");
        let loop_end = closing_brace(&main_rs, header + "for rec in &open ".len());
        assert!(touch < loop_end, "the touch sits inside the classify loop");
        let computed = sub(&main_rs, header, touch)
            .rfind("let terminal_match =")
            .map(|at| header + at)
            .expect("the classify loop computes `terminal_match` before the KeepAlive");
        assert!(
            sub(&main_rs, computed, touch).contains("PollTerminalMatch::for_record("),
            "`terminal_match` is the record's computed match"
        );
        // The lexer below does not model every token; a mis-parse that ends
        // the loop early would also land off the loop's own closing line.
        let line_of = |at: usize| {
            let start = sub(&main_rs, 0, at).rfind('\n').map_or(0, |n| n + 1);
            let end = sub(&main_rs, at, main_rs.len())
                .find('\n')
                .map_or(main_rs.len(), |n| at + n);
            sub(&main_rs, start, end)
        };
        let indent = line_of(header).len() - line_of(header).trim_start().len();
        assert_eq!(
            line_of(loop_end),
            format!("{}}}", " ".repeat(indent)),
            "the matched brace is the line that closes `for rec in &open`"
        );
        let held_log = main_rs
            .find("if held_for_restore > 0 {")
            .expect("the tick's held-records log after the loop");
        assert!(
            calls[0] > loop_end && calls[0] < held_log,
            "record_tick must run once per tick, after the per-record classify loop"
        );
        let semi = calls[0] + sub(&main_rs, calls[0], main_rs.len()).find(';').unwrap();
        let call = sub(&main_rs, calls[0], semi);
        assert!(
            call.contains("&held_unjudged"),
            "the tick carries the rows it held unjudged: {call}"
        );
    }

    /// The poll wires the two halves of `BootRestoreHold` to their own
    /// consumers: the live-terminal MATCH takes `id_match_only`, never the
    /// widened `hold` (pre-PR review of plan
    /// `2026-10-28-force-exited-runner-strands-open-sessions-out-of-the-restore-set`).
    #[test]
    fn the_poll_wires_the_boot_restore_hold() {
        let main_rs = std::fs::read_to_string(
            Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("src")
                .join("main.rs"),
        )
        .unwrap();
        let calls: Vec<usize> = main_rs
            .match_indices("match_live_terminal(\n")
            .map(|(i, _)| i)
            .collect();
        assert_eq!(
            calls.len(),
            1,
            "exactly one poll call of match_live_terminal"
        );
        let open = calls[0] + "match_live_terminal".len();
        let args = sub(&main_rs, open, closing_paren(&main_rs, open));
        assert!(
            args.trim_end()
                .trim_end_matches(',')
                .ends_with("boot_hold.id_match_only"),
            "match_live_terminal's last argument must be boot_hold.id_match_only: {args}"
        );

        // ...and the carried set is fed only from inside the held-and-skipped
        // branch, through `carries_boot_restore_hold`.
        let pushes: Vec<usize> = main_rs
            .match_indices("held_unjudged.push(")
            .map(|(i, _)| i)
            .collect();
        assert_eq!(pushes.len(), 1, "exactly one push into held_unjudged");
        let branch = sub(&main_rs, 0, pushes[0])
            .rfind("if held && action == PollAction::Skip {")
            .expect("the held-and-skipped branch");
        let branch_end = closing_brace(
            &main_rs,
            branch + "if held && action == PollAction::Skip ".len(),
        );
        assert!(pushes[0] < branch_end, "the push sits inside that branch");
        let guard = sub(&main_rs, branch, pushes[0])
            .rfind("if carries_boot_restore_hold(")
            .map(|i| branch + i)
            .expect("the push is guarded by carries_boot_restore_hold");
        let guard_end = closing_brace(
            &main_rs,
            guard + sub(&main_rs, guard, main_rs.len()).find('{').unwrap(),
        );
        assert!(pushes[0] < guard_end, "the push sits inside that guard");
    }

    /// `src[from..to]`, without the panicking index the `clippy::string_slice`
    /// lint forbids; every offset here comes from a `find` on ASCII text.
    fn sub(src: &str, from: usize, to: usize) -> &str {
        src.get(from..to).expect("offsets on char boundaries")
    }

    /// Byte offset of the `)` matching the `(` at `open` (no string or comment
    /// in the argument list it is used on).
    fn closing_paren(src: &str, open: usize) -> usize {
        let mut depth = 0_i32;
        for (i, b) in src.bytes().enumerate().skip(open) {
            match b {
                b'(' => depth += 1,
                b')' => {
                    depth -= 1;
                    if depth == 0 {
                        return i;
                    }
                }
                _ => {}
            }
        }
        panic!("unbalanced parentheses after offset {open}");
    }

    /// Byte offset of the `}` matching the `{` at `open`, skipping braces in
    /// string literals and `//` comments. It does NOT model char literals
    /// (`'{'`, `'"'`), raw strings or `/* */` comments; the caller's
    /// closing-line assertion catches a mis-parse that ends the span early.
    fn closing_brace(src: &str, open: usize) -> usize {
        let bytes = src.as_bytes();
        assert_eq!(
            bytes[open], b'{',
            "the offset must point at an opening brace"
        );
        let (mut depth, mut i) = (0_i32, open);
        let (mut in_str, mut in_comment) = (false, false);
        while i < bytes.len() {
            let b = bytes[i];
            if in_comment {
                in_comment = b != b'\n';
            } else if in_str {
                match b {
                    b'\\' => i += 1,
                    b'"' => in_str = false,
                    _ => {}
                }
            } else if b == b'/' && bytes.get(i + 1) == Some(&b'/') {
                in_comment = true;
            } else if b == b'"' {
                in_str = true;
            } else if b == b'{' {
                depth += 1;
            } else if b == b'}' {
                depth -= 1;
                if depth == 0 {
                    return i;
                }
            }
            i += 1;
        }
        panic!("unbalanced braces after offset {open}");
    }
}
