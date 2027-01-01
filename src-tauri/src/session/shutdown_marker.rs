//! Clean-vs-crash shutdown marker (Phase 4 of
//! `2026-06-06-runner-dev-loop-and-restart-resilience`).
//!
//! The runner cannot tell, at boot, whether the previous process exited
//! cleanly (a planned drain / `ExitRequested` seam) or died unexpectedly
//! (a crash, an OOM kill, a hard `taskkill /F`, a power loss). Phase 2's
//! drain flips an in-process `DRAINED` flag, but that flag does not survive
//! the process — the next boot has no memory of it.
//!
//! This module persists that signal to disk so the NEXT boot can classify
//! its own startup:
//!
//!   - On every boot we IMMEDIATELY (re)write the marker as `clean:false`
//!     ("a process is now running and has not yet shut down cleanly"). If
//!     THIS process then crashes, the marker stays `clean:false` and the
//!     following boot detects the crash.
//!   - On a clean drain (`drain::drain` completing) AND on the `main.rs`
//!     `ExitRequested` seam we flip the marker to `clean:true`.
//!   - At boot, BEFORE we overwrite it, we read the prior marker: a missing
//!     marker or `clean:false` ⇒ the previous shutdown was NOT clean ⇒ this
//!     boot is **crash recovery**.
//!
//! ## `clean` is not "teardown finished"
//!
//! Both clean writers stamp the marker BEFORE the terminal teardown runs, so
//! `clean:true` says a planned shutdown STARTED. It does not say the terminals
//! were closed: a force-exit watchdog can still end the process mid-teardown,
//! with the marker reading clean. `teardown_complete` is the separate bit that
//! says it finished. It is set only by `run_teardown`, after
//! `TerminalManager::close_all` reports a teardown with no kill-only fallback
//! ([`mark_teardown_complete`]). The drain, a kill-only teardown and the
//! watchdog all leave it `false`, and a marker written before the field
//! existed reads `false`. Restore admission trusts the marker as an open-row
//! anchor only when it is `true` (plan
//! `2026-10-28-force-exited-runner-strands-open-sessions-out-of-the-restore-set`,
//! Phase 3).
//!
//! ## Storage
//!
//! A single JSON file co-located with the lifecycle store + pane store under
//! `~/.qontinui/runner/last-shutdown.json` (object `{clean, at, teardown_complete}`),
//! INSTANCE-scoped exactly like the lifecycle store
//! ([`crate::session::session_lifecycle_store::store_path`]) so a secondary
//! does not read/write the primary's marker. Atomic temp-file + rename. A
//! missing / corrupt file is treated as "not clean" (the safe default — we
//! would rather over-report a crash banner than silently hide a real crash).

use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use serde::{Deserialize, Serialize};
use tracing::warn;

use crate::runner_errors::ledger::Build;

/// Persisted clean-shutdown marker. `at` is unix epoch millis of the last
/// write.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ShutdownMarker {
    /// `true` iff the most recent write was a clean shutdown (drain / exit
    /// seam). A fresh boot writes `false`; a clean shutdown flips it `true`.
    pub clean: bool,
    /// Unix epoch millis when this marker was written.
    pub at: i64,
    /// `true` iff the terminal teardown FINISHED: `close_all` closed every
    /// terminal with no kill-only fallback. Written only together with
    /// `clean:true`, by [`mark_teardown_complete`]. Absent in a marker written
    /// before the field existed, which reads `false`.
    #[serde(default)]
    pub teardown_complete: bool,
    /// The build that wrote it, so that the next start can say which build
    /// ended. Absent in a marker written before the field existed.
    #[serde(default)]
    pub build: Option<Build>,
}

/// Resolve the marker path for this runner instance — INSTANCE-scoped via
/// [`crate::instance::scope_path`], the same helper (and the same fail-closed
/// `instance-unnamed-<port>` quarantine) the lifecycle store resolves through:
///
/// - Primary → the legacy UNSCOPED `~/.qontinui/runner/last-shutdown.json`,
///   byte-for-byte the pre-fix path, so its boot classification is unchanged.
/// - Secondary → `~/.qontinui/runner/instance-<name>/last-shutdown.json`.
///
/// This replaces API-PORT keying (`last-shutdown-<port>.json`). Temp-runner
/// ports 9877-9899 are RECYCLED across unrelated spawns, so a fresh runner on a
/// reused port read the PREVIOUS occupant's marker — and the marker is not
/// cosmetic: [`classify_boot`] turns it into [`BootClassification`], whose
/// `prior_marker_at` is `terminal_session_list_open`'s cohort anchor and whose
/// `crash_recovery` becomes its `boot_was_clean`. A foreign runner's last
/// moment of life therefore decided which of THIS runner's records were
/// restorable. Instance identity is unique per spawn and stable per named
/// runner, so no such inheritance is possible. Mirrors
/// [`crate::session::session_lifecycle_store::store_path`]: scope the
/// DIRECTORY, keep the filename plain.
///
/// ## One-time transition cost (2026-08-10)
///
/// The PRIMARY is unaffected — its path is byte-identical before and after, so
/// its boot classification carries over untouched.
///
/// An already-running NAMED secondary's marker moves from
/// `~/.qontinui/runner/last-shutdown-<port>.json` to
/// `~/.qontinui/runner/instance-<name>/last-shutdown.json`. Its first boot after
/// this change therefore finds NO marker, and [`classify_prior_marker`] maps an
/// absent marker to `crash_recovery: true` / `prior_marker_at: None`. So a named
/// secondary that shut down CLEANLY right before the upgrade gets ONE spurious
/// crash classification. That is the safe direction by this module's design
/// (over-report a crash rather than hide one) and it self-heals on the next
/// clean shutdown, but it is a real one-off, recorded here rather than left for
/// someone to rediscover from a confusing banner.
///
/// ## Orphaned files
///
/// The old `last-shutdown-<port>.json` files are now unreferenced, as are the
/// `session-snapshots-<port>.jsonl` files the same plan's Phase 4 stopped
/// reading. Nothing collects either — this extends the orphaned-`-<port>`-file
/// janitor that `2026-07-20-runner-port-keyed-state-inheritance` §7 already
/// deferred, from one file class to three. They are small, inert, and confined
/// to `~/.qontinui/runner/`; no code path can resurrect them.
pub fn marker_path() -> PathBuf {
    let runner_dir = qontinui_runner_lib::ambient::runner_dir_or_cwd();
    crate::instance::scope_path(&runner_dir).join("last-shutdown.json")
}

/// Read the prior marker from disk. `None` when absent, unreadable, or
/// corrupt (a corrupt marker is logged).
fn read_marker(path: &Path) -> Option<ShutdownMarker> {
    match std::fs::read(path) {
        Ok(bytes) => match serde_json::from_slice::<ShutdownMarker>(&bytes) {
            Ok(m) => Some(m),
            Err(e) => {
                warn!(
                    error = %e,
                    path = %path.display(),
                    "shutdown_marker: corrupt marker — treating as unclean (crash recovery)"
                );
                None
            }
        },
        // Absent (first ever boot, or the file was never written) — treat as
        // unclean is the SAFE default, but the very first boot legitimately
        // has no marker. We still report crash-recovery=true; the recovery
        // summary only surfaces a banner when there are sessions to resume,
        // so a clean first boot with zero sessions shows nothing.
        Err(_) => None,
    }
}

/// Read the prior marker and decide whether this boot is crash recovery.
///
/// Returns `true` (crash recovery) when the marker is absent, unreadable,
/// corrupt, or explicitly `clean:false`. Returns `false` only when a
/// well-formed marker says `clean:true`.
///
/// This must be called BEFORE [`mark_running`] overwrites the marker for the
/// current process.
pub fn was_unclean_shutdown(path: &Path) -> bool {
    classify_prior_marker(read_marker(path).as_ref(), 0).crash_recovery
}

/// The one-shot classification of THIS boot, derived from the PRIOR
/// process's shutdown marker. Captured exactly once per process by
/// [`classify_boot`] — a later marker file read is USELESS for
/// classification because [`mark_running`] immediately rewrites the marker
/// `clean:false` for the now-running process (any command-time read would
/// permanently classify "crash").
#[derive(Debug, Clone, Copy)]
pub struct BootClassification {
    /// `true` iff the previous shutdown was NOT clean (marker absent,
    /// corrupt, or `clean:false`) ⇒ this boot is crash recovery.
    pub crash_recovery: bool,
    /// `at` of the PRIOR marker, if one was readable. On a clean shutdown
    /// this is the shutdown instant; on a crash it is the crashed process's
    /// boot instant. Used as one input to the restore path's anchored
    /// recency rule (the registry's "last moment of life").
    pub prior_marker_at: Option<i64>,
    /// Epoch millis at which THIS process classified its boot — effectively
    /// the boot instant. It partitions the lifecycle registry into rows whose
    /// last sign of life predates this process (the prior boot's cohort, the
    /// set a boot restore exists to bring back) and rows this process has
    /// itself touched. See `SessionLifecycleStore::restorable_records` and
    /// `withheld_boot_restore_candidate`.
    pub booted_at_ms: i64,
    /// The prior marker's [`ShutdownMarker::teardown_complete`]: `true` only
    /// when the previous process FINISHED its terminal teardown. `false` for
    /// an absent, corrupt, running or pre-field marker, and for a clean marker
    /// whose teardown was cut short (a kill-only fallback, the force-exit
    /// watchdog). Restore admission uses the marker as an open-row anchor only
    /// when this is `true` (see `SessionLifecycleStore::restorable_records`).
    pub teardown_complete: bool,
}

/// Pure classification core for [`classify_boot`] (testable without the
/// process-wide [`OnceLock`]).
fn classify_prior_marker(prior: Option<&ShutdownMarker>, booted_at_ms: i64) -> BootClassification {
    BootClassification {
        crash_recovery: prior.map(|m| !m.clean).unwrap_or(true),
        prior_marker_at: prior.map(|m| m.at),
        booted_at_ms,
        teardown_complete: prior.is_some_and(|m| m.teardown_complete),
    }
}

/// Classify the marker at `path` WITHOUT rewriting it — the read half of
/// [`classify_boot`] alone. For tests and diagnostics; the boot path must use
/// [`classify_boot`], which latches once and re-marks the marker running.
pub fn read_classification(path: &Path, booted_at_ms: i64) -> BootClassification {
    classify_prior_marker(read_marker(path).as_ref(), booted_at_ms)
}

/// One line describing the marker on disk at `path`, for a log written just
/// before the process ends (the force-exit watchdogs). Says `absent or
/// corrupt` rather than inventing a state.
pub fn describe_on_disk(path: &Path) -> String {
    match read_marker(path) {
        Some(m) => format!(
            "clean={} teardown_complete={} at={}",
            m.clean, m.teardown_complete, m.at
        ),
        None => "absent or corrupt".to_string(),
    }
}

static BOOT_CLASSIFICATION: OnceLock<BootClassification> = OnceLock::new();
static PRIOR_BUILD: OnceLock<Option<Build>> = OnceLock::new();

/// The build of the run before this one, once [`classify_boot`] has run.
pub fn prior_build() -> Option<Build> {
    PRIOR_BUILD.get().cloned().flatten()
}

/// Classify this boot EXACTLY ONCE: read the prior marker, stash the
/// classification process-wide, and immediately (re)write the marker
/// `clean:false` for the now-running process. Idempotent — every call after
/// the first returns the stashed classification without touching disk, so
/// call-site ordering (synchronous boot in `main.rs` setup vs the delayed
/// AI-session resume spawn) cannot double-classify or double-overwrite.
pub fn classify_boot(path: &Path) -> BootClassification {
    *BOOT_CLASSIFICATION.get_or_init(|| {
        let prior = read_marker(path);
        let classification =
            classify_prior_marker(prior.as_ref(), chrono::Utc::now().timestamp_millis());
        let _ = PRIOR_BUILD.set(prior.and_then(|marker| marker.build));
        mark_running(path);
        classification
    })
}

/// The stashed boot classification, if [`classify_boot`] has run. Consumers
/// that must never trigger a marker write (e.g. `terminal_session_list_open`)
/// read this instead of calling [`classify_boot`].
pub fn boot_classification() -> Option<BootClassification> {
    BOOT_CLASSIFICATION.get().copied()
}

/// The two boot inputs `SessionLifecycleStore::restorable_records` is read
/// under: the prior marker's `at`, and whether the prior shutdown was clean.
///
/// One spelling for every reader that must agree with the boot restore about
/// which rows are coming back (`terminal_session_list_open`, and the page
/// picker's record-aware loads in `terminal::page_placement`). Before
/// [`classify_boot`] has run this is `(None, false)`: no marker anchor, and a
/// boot not proven clean. On a crash boot the marker's `at` is still returned;
/// the store decides what it may anchor.
pub fn restore_admission_inputs() -> (Option<i64>, bool) {
    let boot = boot_classification();
    let prior_marker_at = boot.and_then(|c| c.prior_marker_at);
    let boot_was_clean = boot.map(|c| !c.crash_recovery).unwrap_or(false);
    (prior_marker_at, boot_was_clean)
}

/// Write the marker for the NOW-running process as `clean:false`. Call once,
/// early at boot, AFTER [`was_unclean_shutdown`] has read the prior value.
/// If this process later crashes, the `clean:false` marker is what the next
/// boot reads → crash recovery.
pub fn mark_running(path: &Path) {
    write_marker(path, false, false);
}

/// Flip the marker to `clean:true` with the teardown NOT yet complete. Call
/// from the clean-shutdown paths (drain completion and `run_teardown`, both
/// BEFORE the terminal teardown). Idempotent.
pub fn mark_clean_shutdown(path: &Path) {
    write_marker(path, true, false);
}

/// Stamp `clean:true, teardown_complete:true`. Only `run_teardown` calls it,
/// after `TerminalManager::close_all` reported a teardown with no kill-only
/// fallback. Idempotent.
pub fn mark_teardown_complete(path: &Path) {
    write_marker(path, true, true);
}

/// Every marker write in this process holds this lock, so no two writers can
/// interleave on the one `.json.tmp` path (a lost write, or a torn file the
/// next boot reads as a crash). It also holds the marker paths this process
/// has stamped `teardown_complete`. Within one process the marker only moves
/// forward — running, then clean, then clean with the teardown complete — so a
/// `mark_clean_shutdown` that lands after another door's
/// `mark_teardown_complete` (a SIGTERM arriving while a window close's
/// teardown finishes) is skipped instead of erasing the complete stamp.
/// `mark_running` begins a process's own record and clears the path's entry.
static WRITES: std::sync::Mutex<Vec<PathBuf>> = std::sync::Mutex::new(Vec::new());

/// Best-effort atomic write. Failures are logged, not propagated — a marker
/// we fail to persist simply degrades to "treated as unclean next boot",
/// which is the safe direction.
fn write_marker(path: &Path, clean: bool, teardown_complete: bool) {
    let mut completed = WRITES.lock().unwrap_or_else(|p| p.into_inner());
    let already_complete = completed.iter().any(|p| p == path);
    if !clean {
        completed.retain(|p| p != path);
    } else if already_complete && !teardown_complete {
        warn!(
            path = %path.display(),
            "shutdown_marker: the teardown is already stamped complete — a later clean-shutdown \
             stamp would erase that, so it is skipped"
        );
        return;
    }
    let marker = ShutdownMarker {
        clean,
        at: chrono::Utc::now().timestamp_millis(),
        teardown_complete,
        build: Some(Build::running()),
    };
    match write_atomic(path, &marker) {
        Ok(()) => {
            if teardown_complete && !already_complete {
                completed.push(path.to_path_buf());
            }
        }
        Err(e) => warn!(
            error = %e,
            path = %path.display(),
            clean,
            teardown_complete,
            "shutdown_marker: write failed — marker not persisted"
        ),
    }
}

fn write_atomic(path: &Path, marker: &ShutdownMarker) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let tmp = path.with_extension("json.tmp");
    let bytes = serde_json::to_vec_pretty(marker).map_err(std::io::Error::other)?;
    std::fs::write(&tmp, &bytes)?;
    std::fs::rename(tmp, path)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn absent_marker_is_crash_recovery() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("last-shutdown.json");
        assert!(
            was_unclean_shutdown(&path),
            "a missing marker must classify as unclean (crash recovery)"
        );
    }

    #[test]
    fn clean_marker_is_planned_restart() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("last-shutdown.json");
        mark_clean_shutdown(&path);
        assert!(
            !was_unclean_shutdown(&path),
            "a clean:true marker must classify as a planned restart"
        );
    }

    #[test]
    fn running_marker_is_crash_recovery() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("last-shutdown.json");
        // Simulate a process that started (clean:false) and then died without
        // ever flipping the marker clean.
        mark_running(&path);
        assert!(
            was_unclean_shutdown(&path),
            "a clean:false (running) marker left behind by a crash must classify as unclean"
        );
    }

    #[test]
    fn corrupt_marker_is_crash_recovery() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("last-shutdown.json");
        std::fs::write(&path, b"{not valid json").unwrap();
        assert!(
            was_unclean_shutdown(&path),
            "a corrupt marker must classify as unclean (safe default)"
        );
    }

    #[test]
    fn lifecycle_round_trip_running_then_clean() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("last-shutdown.json");

        // Boot 1: nothing on disk → crash recovery (first boot).
        assert!(was_unclean_shutdown(&path));
        // Boot 1 marks itself running.
        mark_running(&path);
        // Boot 1 drains cleanly.
        mark_clean_shutdown(&path);

        // Boot 2: prior shutdown was clean → planned restart.
        assert!(!was_unclean_shutdown(&path));
        mark_running(&path);
        // Boot 2 CRASHES (no mark_clean_shutdown).

        // Boot 3: prior marker is still clean:false → crash recovery.
        assert!(was_unclean_shutdown(&path));
    }

    #[test]
    fn classify_prior_marker_covers_all_marker_shapes() {
        // Absent marker → crash recovery, no anchor.
        let absent = classify_prior_marker(None, 7);
        assert_eq!(
            absent.booted_at_ms, 7,
            "the boot instant is carried verbatim"
        );
        assert!(absent.crash_recovery);
        assert!(absent.prior_marker_at.is_none());
        assert!(!absent.teardown_complete);

        // Clean marker whose teardown was cut short → planned restart,
        // anchor = shutdown instant, teardown NOT complete.
        let clean = classify_prior_marker(
            Some(&ShutdownMarker {
                clean: true,
                at: 1_000,
                teardown_complete: false,
                build: None,
            }),
            7,
        );
        assert!(!clean.crash_recovery);
        assert_eq!(clean.prior_marker_at, Some(1_000));
        assert!(!clean.teardown_complete);

        // Clean marker whose teardown finished.
        let finished = classify_prior_marker(
            Some(&ShutdownMarker {
                clean: true,
                at: 1_500,
                teardown_complete: true,
                build: None,
            }),
            7,
        );
        assert!(!finished.crash_recovery);
        assert_eq!(finished.prior_marker_at, Some(1_500));
        assert!(finished.teardown_complete);

        // Running (clean:false) marker left by a crash → crash recovery, but
        // the prior `at` (the crashed process's boot instant) still anchors.
        let crashed = classify_prior_marker(
            Some(&ShutdownMarker {
                clean: false,
                at: 2_000,
                teardown_complete: false,
                build: None,
            }),
            7,
        );
        assert!(crashed.crash_recovery);
        assert_eq!(crashed.prior_marker_at, Some(2_000));
        assert!(!crashed.teardown_complete);

        // A marker written before `teardown_complete` existed reads `false`:
        // nothing in it says the teardown finished.
        let pre_field: ShutdownMarker =
            serde_json::from_str(r#"{"clean": true, "at": 3000}"#).unwrap();
        let legacy = classify_prior_marker(Some(&pre_field), 7);
        assert!(!legacy.crash_recovery);
        assert_eq!(legacy.prior_marker_at, Some(3_000));
        assert!(!legacy.teardown_complete);
    }

    /// The three writers, read back through the classifier: running and the
    /// clean stamp (drain, and `run_teardown` before `close_all`) never claim
    /// a finished teardown; only [`mark_teardown_complete`] does.
    #[test]
    fn only_mark_teardown_complete_claims_a_finished_teardown() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("last-shutdown.json");

        mark_running(&path);
        let running = read_classification(&path, 7);
        assert!(running.crash_recovery);
        assert!(!running.teardown_complete);

        mark_clean_shutdown(&path);
        let clean = read_classification(&path, 7);
        assert!(!clean.crash_recovery);
        assert!(!clean.teardown_complete);
        assert!(describe_on_disk(&path).starts_with("clean=true teardown_complete=false at="));

        mark_teardown_complete(&path);
        let finished = read_classification(&path, 7);
        assert!(!finished.crash_recovery);
        assert!(finished.teardown_complete);
        assert!(describe_on_disk(&path).starts_with("clean=true teardown_complete=true at="));

        std::fs::write(&path, b"{not valid json").unwrap();
        assert_eq!(describe_on_disk(&path), "absent or corrupt");
    }

    /// Within one process the marker only moves forward. A clean stamp that
    /// lands after the teardown was stamped complete (a SIGTERM arriving while
    /// another door's teardown finishes) must not erase `teardown_complete`;
    /// the next process's `mark_running` starts a fresh record, whose own
    /// clean stamp is written as usual.
    #[test]
    fn a_late_clean_stamp_never_erases_a_complete_teardown() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("last-shutdown.json");

        mark_running(&path);
        mark_clean_shutdown(&path);
        mark_teardown_complete(&path);
        mark_clean_shutdown(&path);
        assert!(
            describe_on_disk(&path).starts_with("clean=true teardown_complete=true at="),
            "a late clean stamp erased the complete one: {}",
            describe_on_disk(&path)
        );

        mark_running(&path);
        assert!(describe_on_disk(&path).starts_with("clean=false teardown_complete=false at="));
        mark_clean_shutdown(&path);
        assert!(describe_on_disk(&path).starts_with("clean=true teardown_complete=false at="));
    }

    /// Concurrent writers (a signal watcher and another door's teardown) are
    /// serialised: the marker always parses, ends at the furthest state any
    /// writer reached, and no temp file is left behind.
    #[test]
    fn concurrent_marker_writers_never_tear_or_regress() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("last-shutdown.json");
        mark_running(&path);
        std::thread::scope(|s| {
            for i in 0..8 {
                let path = &path;
                s.spawn(move || {
                    for _ in 0..50 {
                        if i % 2 == 0 {
                            mark_clean_shutdown(path);
                        } else {
                            mark_teardown_complete(path);
                        }
                    }
                });
            }
        });
        let on_disk = describe_on_disk(&path);
        assert!(
            on_disk.starts_with("clean=true teardown_complete=true at="),
            "after every writer finished: {on_disk}"
        );
        assert!(!path.with_extension("json.tmp").exists());
    }

    /// Replaces `marker_path_namespaces_by_port`, which pinned the OLD
    /// API-PORT keying (`last-shutdown.json` for 9876, `last-shutdown-<port>.json`
    /// otherwise). That contract was the defect: temp-runner ports 9877-9899 are
    /// RECYCLED, so two unrelated temp runners shared one marker and the second
    /// inherited the first's boot classification. The contract is now INSTANCE
    /// scoping — see [`marker_path`] and the sibling regression test
    /// `instance::tests::shutdown_marker_path_cannot_be_inherited_across_instances`,
    /// which additionally pins the primary's unscoped path through the pure
    /// `resolve_data_subdir` core.
    ///
    /// Only `QONTINUI_INSTANCE_NAME` is set here: `resolve_data_subdir` answers
    /// on its FIRST branch from the name alone, so this cannot flake on the
    /// `QONTINUI_PORT` that `scheduler_service`'s tests mutate concurrently.
    #[test]
    fn marker_path_is_instance_scoped_not_port_keyed() {
        let _amb = crate::test_env::isolated_ambient();
        let _restore = crate::test_env::EnvVarRestore::capture(&["QONTINUI_INSTANCE_NAME"]);

        std::env::set_var("QONTINUI_INSTANCE_NAME", "test-19f6faa3bf8-0");
        let first = marker_path();
        std::env::set_var("QONTINUI_INSTANCE_NAME", "test-19f6fd50c26-2");
        let recycled = marker_path();

        assert_ne!(
            first, recycled,
            "two spawns on the same recycled port must not share one marker"
        );
        for path in [&first, &recycled] {
            // The FILENAME stays plain — the instance lives in the DIRECTORY,
            // exactly like `session_lifecycle_store::store_path`.
            assert!(
                path.ends_with("last-shutdown.json"),
                "filename must stay plain, got {}",
                path.display()
            );
            let shown = path.to_string_lossy().replace('\\', "/");
            assert!(
                shown.contains("/instance-test-19f6f"),
                "a secondary's marker must sit under its instance dir, got {shown}"
            );
            assert!(
                !shown.contains("last-shutdown-"),
                "the port suffix must be gone, got {shown}"
            );
        }
    }
}
