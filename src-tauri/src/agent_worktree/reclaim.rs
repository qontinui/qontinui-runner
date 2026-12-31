//! Ξ_Worktree reclaim executor (Phase 4, runner side).
//!
//! coord can decide that an on-disk worktree is reclaimable (orphaned, or
//! landed and idle) but it has no host filesystem access — only the
//! runner can act on the operator's Windows disk. coord therefore exposes
//! pending reclaim *instructions* per device; this module periodically
//! pulls them and executes the **INV-W4 safe path**.
//!
//! ## INV-W4 — the safe path (the field incident this guards against)
//!
//! The load-bearing rule: when removing a worktree that has junctioned
//! `node_modules` / `target` dirs, you MUST unlink each junction (remove
//! the reparse point WITHOUT recursing into it) BEFORE any recursive
//! delete of the worktree. A `remove_dir_all` that follows a junction
//! recurses into the *canonical* tree the junction points at and deletes
//! its contents — the worktree-junction-cleanup hazard
//! (`feedback_worktree_junction_cleanup_hazard`). So for every
//! `junctioned_path` we:
//!   1. verify it is actually a reparse point (via
//!      [`census::is_junction`]); a non-junction (a real dir that drifted)
//!      is left untouched — we never recursively delete a real dir we
//!      didn't expect to be a link;
//!   2. remove ONLY the link, never recursing (NOT `remove_dir_all`), via
//!      [`census::remove_link`]: `remove_dir` on the Windows reparse point,
//!      `unlink(2)` (`remove_file`) on a symlink everywhere else — either
//!      way the link goes and its target is never touched;
//! and ONLY after all junctions are unlinked do we
//! `git worktree remove --force` (or remove the dir).
//!
//! ## Posture
//!
//! Machine-wide, anonymous, device-keyed — the same identity / coord-base
//! resolution as [`census`] (no agent JWT). Periodic poller (default 300s,
//! env `QONTINUI_WORKTREE_RECLAIM_INTERVAL_SECS`). Best-effort: a failing
//! tick `warn!`s and retries; the loop never panics.
//!
//! ## Arming (fail-safe)
//!
//! The only action this executor carries out is the destructive `remove`,
//! behind coord's `remove_armed` pull flag (<- `COORD_WORKTREE_RECLAIM_ENABLED`).
//! It defaults `false` runner-side (`#[serde(default)]`), so a missing field —
//! or an older coord that only sends `dry_run` — fails SAFE: every instruction
//! is merely LOGGED ("would do X") and nothing destructive happens.
//!
//! There is no `rejunction` executor any more. Coord's rejunction instructions
//! only ever targeted a real-copy sink, which the old junction-creating step
//! refused by design on Windows (never clobber a real dir) and no-op'd on
//! Linux, so they reclaimed zero bytes on every OS; coord stopped serving them
//! and `cargo-sweep-all.ps1` owns real-copy reclaim. A `"rejunction"` from an
//! older coord deserializes to [`ReclaimAction::Unknown`] and plans a `Skip`.
//! Plan `2026-09-30-rejunction-sinks-follow-the-cargo-workspace-and-coord-stops-emitting-refused-rejunctions`,
//! D2/D3.
//!
//! ## Coord liveness is "a pull was answered", never an armed flag
//!
//! The Phase 4 local backstop ([`backstop_sweep`], which deletes clean session
//! worktrees idle past 14 days) runs only while coord has NEVER been live this
//! poller session. "Live" means a pull was answered and its body parsed
//! ([`TickOutcome::Pulled`]); it deliberately reads no arming flag. It used to
//! OR the rejunction and remove arming flags, so an operator disarming remove
//! fleet-wide (the kill switch) could switch the LOCAL deletion path ON on
//! every runner that booted once rejunction was gone. The kill switch means
//! "stop destructive removal" and must never switch a second deletion path
//! on: a disarmed but answering coord still owns reclaim, so the backstop
//! stays suppressed.
//!
//! Defense in depth: even when armed, the runner NEVER acts on an
//! `is_dirty` worktree (coord also filters these), and G6 (below) SKIPS any
//! worktree that is currently building.
//!
//! "Dirty" here is **reclaim-scoped** ([`super::dirty`]): real work only, with
//! the runner's own untracked scaffolding (`.claude/`, `.coord-mcp-status`,
//! `.mcp.json`) excluded. Plain porcelain non-emptiness made ~34% of agent
//! worktrees permanently unreclaimable, because provisioning one is what made
//! it "dirty".
//!
//! ## G6 — in-flight-build guard (runner-only)
//!
//! Before executing ANY instruction's steps for a worktree, the runner
//! checks whether that worktree is currently being built and SKIPS it this
//! tick if so (logged at info with reason `building`). Two conservative
//! signals, either of which trips the guard:
//!
//!   (a) **cargo lock probe** — for each profile dir under the worktree's
//!       `target/` (`target/debug`, `target/release`, and `target/*/` one
//!       level deep), if a `.cargo-lock` file is present we try to open it
//!       with write share-mode. While `cargo` holds the build, that open
//!       fails with a sharing violation on Windows → building.
//!   (b) **recent-activity window** — if the mtime of any sink top-level
//!       (`target/`, `node_modules/`) or the worktree root is younger than
//!       `QONTINUI_WORKTREE_RECLAIM_ACTIVITY_WINDOW_SECS` (default 600s),
//!       the tree was just touched → treat as active.
//!
//! Conservative on error: a missing path is fine (not building); an
//! unexpected IO error is treated AS building (skip, retry next tick).

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use crate::process_helpers::{run_probe, ProbeOutcome};

/// Budget for every external command in the reclaim tick.
///
/// All of them are local: `git worktree remove/prune`, `git status
/// --porcelain`. A healthy call is milliseconds; the hang class is an
/// `index.lock` held by a concurrent git. The reclaim loop ticks every 300s
/// on a single blocking-pool thread, so an unbounded hang here removed that thread from
/// the pool permanently — the 2026-08-30 defect class. 30s absorbs a busy
/// tree without ever letting the tick outlive its own interval.
const RECLAIM_CMD_TIMEOUT: Duration = Duration::from_secs(30);

use serde::Deserialize;
use tracing::{debug, info, warn};
use uuid::Uuid;

use super::census::{is_junction, remove_link, CloneRootness};
use qontinui_runner_lib::wedge_diagnostics::spawn_blocking_tracked;

/// Default reclaim poll cadence — 300s (5 min), matching the census.
/// Override via `QONTINUI_WORKTREE_RECLAIM_INTERVAL_SECS`.
const DEFAULT_RECLAIM_INTERVAL_SECS: u64 = 300;

/// Default G6 "recently active" window — 600s. A worktree whose `target/`,
/// `node_modules/`, or root was touched within this window is treated as
/// actively building and skipped. Override via
/// `QONTINUI_WORKTREE_RECLAIM_ACTIVITY_WINDOW_SECS`.
const DEFAULT_ACTIVITY_WINDOW_SECS: u64 = 600;

/// Default cadence of the low-frequency local `git worktree prune` pass
/// (Phase 3 registration hygiene) — daily. Override via
/// `QONTINUI_WORKTREE_PRUNE_INTERVAL_SECS`.
const DEFAULT_PRUNE_INTERVAL_SECS: u64 = 86_400;

/// Default age ceiling for the coord-absent local backstop sweep (Phase 4)
/// — 14 days. A session-worktree dir must be OLDER than this (by mtime)
/// before the backstop may even consider it. Override via
/// `QONTINUI_WORKTREE_BACKSTOP_MAX_AGE_SECS`.
const DEFAULT_BACKSTOP_MAX_AGE_SECS: u64 = 14 * 86_400;

/// Default age floor for the empty-session-dir sweep — 1 hour. Allocation
/// creates `<session-uuid>/` and only then runs a network fetch + `git
/// worktree add`, so a *legitimately* empty session dir exists for as long as
/// that takes. An hour is far beyond any allocation and far below the age of
/// a real husk. Override via
/// `QONTINUI_WORKTREE_EMPTY_SESSION_MIN_AGE_SECS`.
const DEFAULT_EMPTY_SESSION_MIN_AGE_SECS: u64 = 3_600;

/// After this many CONSECUTIVE failed pulls the poller stops warning at `warn`
/// and starts reporting at `error` with a distinct marker. At the 300s default
/// cadence this is ~25 minutes — long enough that an ordinary coord blip or
/// deploy stays quiet, short enough that a genuine outage is loud the same
/// hour rather than five days later.
const RECLAIM_FAILURE_ESCALATION_STREAK: u64 = 5;

// ---------------------------------------------------------------------------
// Poller health — published so "the reaper is dead" is a READ, not an autopsy.
// ---------------------------------------------------------------------------

/// Consecutive failed pulls; reset to 0 by any success.
static POLLER_CONSECUTIVE_FAILURES: std::sync::atomic::AtomicU64 =
    std::sync::atomic::AtomicU64::new(0);
/// Unix seconds of the last SUCCESSFUL pull. 0 = never succeeded this process.
static POLLER_LAST_SUCCESS_UNIX: std::sync::atomic::AtomicU64 =
    std::sync::atomic::AtomicU64::new(0);
/// The most recent failure message (already carries its source chain).
static POLLER_LAST_ERROR: std::sync::Mutex<Option<String>> = std::sync::Mutex::new(None);

// ---------------------------------------------------------------------------
// Last-good coord pull — what the survey answers from when coord is slow.
// ---------------------------------------------------------------------------

/// Timeout of an ON-DEMAND pull (the survey's live arm, and `reclaim_now`).
/// Someone is waiting on that request, so it stays short.
pub(super) const ON_DEMAND_PULL_TIMEOUT: Duration = Duration::from_secs(15);

/// Default timeout of the BACKGROUND poller's pull. Nobody waits on the
/// poller, so it can ride out a slow coord, which the 15 s on-demand bound
/// could not (plan
/// `2026-11-28-reclaimable-survey-serves-the-reclaim-pollers-last-good-coord-pull`).
/// 120 s, not 60 s: the plan's Phase 1 measurement (coord finding `72816329`)
/// put coord's reclaim route at p50 18.4 s and p90 41.3 s with one sample at
/// 58.9 s, which a 60 s bound clears by about a second. The pull runs off the request path once per
/// 300 s tick, so the longer bound costs no caller anything.
/// Override via `QONTINUI_WORKTREE_RECLAIM_PULL_TIMEOUT_SECS`, clamped to
/// [`POLLER_PULL_TIMEOUT_FLOOR_SECS`]..=[`POLLER_PULL_TIMEOUT_CEILING_SECS`].
const DEFAULT_POLLER_PULL_TIMEOUT_SECS: u64 = 120;
/// Never shorter than the on-demand bound.
const POLLER_PULL_TIMEOUT_FLOOR_SECS: u64 = 15;
/// Always under the 300 s default cadence, so one pull never outlives its tick.
const POLLER_PULL_TIMEOUT_CEILING_SECS: u64 = 240;

/// The poller's pull timeout, from the env override when it parses.
fn poller_pull_timeout() -> Duration {
    poller_pull_timeout_from(
        std::env::var("QONTINUI_WORKTREE_RECLAIM_PULL_TIMEOUT_SECS")
            .ok()
            .as_deref(),
    )
}

/// Pure core of [`poller_pull_timeout`].
fn poller_pull_timeout_from(raw: Option<&str>) -> Duration {
    let secs = raw
        .and_then(|s| s.trim().parse::<u64>().ok())
        .unwrap_or(DEFAULT_POLLER_PULL_TIMEOUT_SECS)
        .clamp(
            POLLER_PULL_TIMEOUT_FLOOR_SECS,
            POLLER_PULL_TIMEOUT_CEILING_SECS,
        );
    Duration::from_secs(secs)
}

/// Which caller took a pull. Stored with the last-good pull so a reused pull
/// is labelled by who actually made it — an on-demand pull reused by a later
/// survey must never read as the poller's.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PullTaker {
    /// The background reclaim poller ([`tick_once`]).
    Poller,
    /// A survey's live arm ([`super::on_demand::survey`]) or `reclaim_now`.
    OnDemand,
}

/// The most recent pull coord ANSWERED (2xx, body parsed), from either caller.
///
/// Keyed on `(device_id, coord_base)`: the base comes from
/// `profiles::connected_coord_base()`, so after a profile switch a
/// device-only key would serve the previous coord's decision.
#[derive(Debug, Clone)]
pub struct LastGoodPull {
    pub device_id: Uuid,
    pub coord_base: String,
    pub pull: std::sync::Arc<ReclaimPull>,
    pub taken_at: chrono::DateTime<chrono::Utc>,
    pub taker: PullTaker,
}

static LAST_GOOD_PULL: std::sync::RwLock<Option<LastGoodPull>> = std::sync::RwLock::new(None);

/// The last-good pull, whatever its age. The reader bounds the age.
pub(super) fn last_good_pull() -> Option<LastGoodPull> {
    #[cfg(test)]
    LAST_GOOD_PULL_READS.with(|c| c.set(c.get() + 1));
    LAST_GOOD_PULL.read().ok().and_then(|g| g.clone())
}

#[cfg(test)]
thread_local! {
    /// How many times THIS thread has read [`LAST_GOOD_PULL`], so a test can
    /// pin that a caller never reads the store at all. Per-thread so a
    /// concurrent test elsewhere in the process cannot move it.
    static LAST_GOOD_PULL_READS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// This thread's [`last_good_pull`] read count. See [`LAST_GOOD_PULL_READS`].
/// Only meaningful under a `current_thread` runtime, where the code under test
/// runs on the test's own thread.
#[cfg(test)]
pub(super) fn last_good_pull_reads_on_this_thread() -> usize {
    LAST_GOOD_PULL_READS.with(|c| c.get())
}

/// Seed the process-wide last-good pull, as a 2xx would have.
#[cfg(test)]
pub(super) fn seed_last_good_pull_for_test(pull: LastGoodPull) {
    if let Ok(mut g) = LAST_GOOD_PULL.write() {
        *g = Some(pull);
    }
}

/// Serializes the tests that touch [`LAST_GOOD_PULL`], which is process-wide.
#[cfg(test)]
pub(super) static LAST_GOOD_PULL_TEST_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// Clear the process-wide last-good pull, so a test cannot pick up a snapshot
/// another test recorded.
#[cfg(test)]
pub(super) fn reset_last_good_pull_for_test() {
    if let Ok(mut g) = LAST_GOOD_PULL.write() {
        *g = None;
    }
}

/// Record a pull coord answered and hand it back, with the time recorded.
/// Every 2xx that [`fetch_pull`] receives goes through here, from both takers.
fn accept_pull(
    device_id: Uuid,
    coord_base: &str,
    pull: ReclaimPull,
    taker: PullTaker,
    now: chrono::DateTime<chrono::Utc>,
) -> (Uuid, ReclaimPull, chrono::DateTime<chrono::Utc>) {
    accept_pull_into(&LAST_GOOD_PULL, device_id, coord_base, pull, taker, now)
}

/// [`accept_pull`] against an injected store, so its recording is testable
/// without the process-wide static.
fn accept_pull_into(
    store: &std::sync::RwLock<Option<LastGoodPull>>,
    device_id: Uuid,
    coord_base: &str,
    pull: ReclaimPull,
    taker: PullTaker,
    now: chrono::DateTime<chrono::Utc>,
) -> (Uuid, ReclaimPull, chrono::DateTime<chrono::Utc>) {
    let recorded = LastGoodPull {
        device_id,
        coord_base: coord_base.to_string(),
        pull: std::sync::Arc::new(pull.clone()),
        taken_at: now,
        taker,
    };
    match store.write() {
        Ok(mut g) => *g = Some(recorded),
        Err(e) => warn!("worktree_reclaim: last-good pull store poisoned, not recorded: {e}"),
    }
    (device_id, pull, now)
}

/// A snapshot of the background poller's health.
///
/// This exists because of the 2026-07-28 → 08-01 outage: the poller failed
/// every pull for five days while the endpoint that REPORTS on reclaim kept
/// answering `coord_reachable: true` — because that field describes the
/// reporting request the endpoint had just made, not the executor. A health
/// signal that reports on its own inputs rather than on the subsystem's output
/// cannot detect that subsystem being dead. These fields describe the EXECUTOR.
#[derive(Debug, Clone, serde::Serialize)]
pub struct PollerHealth {
    /// Consecutive failed pulls. `0` with a recent `last_success_unix` is the
    /// only combination that means "the executor is working".
    pub consecutive_failures: u64,
    /// Unix seconds of the last successful pull; `None` = never, this process.
    pub last_success_unix: Option<u64>,
    /// Last failure, with its full cause chain. `None` while healthy.
    pub last_error: Option<String>,
}

/// Read the poller's health. Cheap; safe from any thread.
pub fn poller_health() -> PollerHealth {
    let last_success = POLLER_LAST_SUCCESS_UNIX.load(std::sync::atomic::Ordering::Relaxed);
    PollerHealth {
        consecutive_failures: POLLER_CONSECUTIVE_FAILURES
            .load(std::sync::atomic::Ordering::Relaxed),
        last_success_unix: (last_success != 0).then_some(last_success),
        last_error: POLLER_LAST_ERROR.lock().ok().and_then(|g| g.clone()),
    }
}

fn now_unix() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// Record a successful pull.
fn note_poll_success() {
    POLLER_CONSECUTIVE_FAILURES.store(0, std::sync::atomic::Ordering::Relaxed);
    POLLER_LAST_SUCCESS_UNIX.store(now_unix(), std::sync::atomic::Ordering::Relaxed);
    if let Ok(mut g) = POLLER_LAST_ERROR.lock() {
        *g = None;
    }
}

/// Record a failed pull and log it at a level that reflects the STREAK, not
/// just the one tick. A lone failure is a blip; an unbroken run of them is an
/// outage, and it must not keep reading as routine noise.
fn note_poll_failure(err: &str) {
    let streak = POLLER_CONSECUTIVE_FAILURES.fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 1;
    if let Ok(mut g) = POLLER_LAST_ERROR.lock() {
        *g = Some(err.to_string());
    }
    if streak >= RECLAIM_FAILURE_ESCALATION_STREAK {
        let since = match POLLER_LAST_SUCCESS_UNIX.load(std::sync::atomic::Ordering::Relaxed) {
            0 => "never succeeded this process".to_string(),
            t => format!("last success {}s ago", now_unix().saturating_sub(t)),
        };
        tracing::error!(
            "worktree_reclaim: RECLAIM POLLER DOWN — {streak} consecutive failed pulls \
             ({since}); NO worktree can be reclaimed while this persists: {err}"
        );
    } else {
        warn!("worktree_reclaim: {err}");
    }
}

// ---------------------------------------------------------------------------
// Wire types — coord serializes these.
// ---------------------------------------------------------------------------

/// The pull-endpoint body: `GET {coord}/coord/worktree-reclaim/{device_id}`.
///
/// `remove_armed` defaults `false` (`#[serde(default)]`), so a missing field
/// — or an older coord that only sends the legacy `dry_run` — fails SAFE: a
/// `Remove` is advisory-only (logged "would do X"), never destructive. An
/// older coord's extra rejunction arming key is an unknown field and ignored.
#[derive(Debug, Clone, Deserialize)]
pub struct ReclaimPull {
    /// Arms the destructive `remove` action. Defaults `false` (fail-safe).
    /// coord drives this from `COORD_WORKTREE_RECLAIM_ENABLED`.
    #[serde(default)]
    pub remove_armed: bool,
    #[serde(default)]
    pub instructions: Vec<ReclaimInstruction>,
    /// Forward-compatible: the candidates coord DEFERRED, with the typed
    /// reason its §4 gate refused them for. Absent on today's coord (the
    /// route only ships cleared instructions), so the runner's on-demand
    /// survey ([`super::on_demand`]) falls back to deriving blocked items
    /// from its own census. `#[serde(default)]` keeps an empty vec the safe
    /// default — never a deserialization failure that would kill the poller.
    #[serde(default)]
    pub blocked: Vec<BlockedWorktree>,
}

/// One coord-deferred worktree: the path plus the gate reason that held it
/// back. `reason` carries coord's `DeferReason` snake_case token — the reason
/// removal was refused; the full list the runner names is
/// [`super::on_demand::KNOWN_COORD_DEFER_TOKENS`].
#[derive(Debug, Clone, Deserialize)]
pub struct BlockedWorktree {
    pub worktree_path: String,
    #[serde(default)]
    pub repo: String,
    #[serde(default)]
    pub reason: String,
    /// Phase-2 retention pin (`auto` | `pinned`). `None` on a pre-Phase-2
    /// coord — treated as unpinned.
    #[serde(default)]
    pub retention: Option<String>,
}

/// What coord wants done to one worktree.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReclaimAction {
    /// Unlink junctions, then remove the worktree.
    Remove,
    /// Forward-compatibility: an action this runner build doesn't know —
    /// including `"rejunction"`, which coord no longer serves and this runner
    /// no longer executes. Treated as a no-op (logged), never destructive.
    Unknown(String),
}

impl<'de> Deserialize<'de> for ReclaimAction {
    fn deserialize<D>(d: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let s = String::deserialize(d)?;
        Ok(match s.as_str() {
            "remove" => ReclaimAction::Remove,
            other => ReclaimAction::Unknown(other.to_string()),
        })
    }
}

/// One reclaim instruction.
#[derive(Debug, Clone, Deserialize)]
pub struct ReclaimInstruction {
    pub worktree_path: String,
    pub repo: String,
    pub action: ReclaimAction,
    /// `worktree:orphan` | `worktree:unjunctioned` (free-form; logged).
    #[serde(default)]
    pub reason: String,
    /// coord's view of dirtiness. The runner ALSO re-checks via git and
    /// refuses to act on a dirty worktree regardless of this flag
    /// (defense in depth).
    #[serde(default)]
    pub is_dirty: bool,
    /// Junctioned sink dirs *relative to the worktree* (e.g.
    /// `["target", "node_modules"]`).
    #[serde(default)]
    pub junctioned_paths: Vec<String>,
    /// Phase-2 retention pin (`auto` | `pinned`), forward-compatible.
    /// `None` on a pre-Phase-2 coord — treated as unpinned. coord's own
    /// gate will withhold a pinned worktree, so this is belt-and-braces for
    /// the on-demand path.
    #[serde(default)]
    pub retention: Option<String>,
    /// RFC3339 time of the census this instruction was decided on (echoed by
    /// coord; plan `2026-10-14-declared-sibling-worktree-reaped-while-its-
    /// allocation-is-held` Phase 2). Informational: the incarnation guard
    /// compares `dir_created_at` and `head_sha`.
    #[serde(default)]
    pub observed_at: Option<String>,
    /// HEAD the census saw at `worktree_path`. `None` (older coord) skips the
    /// head comparison.
    #[serde(default)]
    pub head_sha: Option<String>,
    /// RFC3339 birth time of the directory the census judged (see
    /// [`dir_birth_time`]). `None` (older coord) skips the birth comparison.
    #[serde(default)]
    pub dir_created_at: Option<String>,
}

// ---------------------------------------------------------------------------
// The safe-path plan (pure decision logic — unit-tested without real FS).
// ---------------------------------------------------------------------------

/// One concrete step in the reclaim plan. The ORDER of these in the
/// returned `Vec` is the safety contract: every [`ReclaimStep::UnlinkJunction`]
/// precedes the [`ReclaimStep::RemoveWorktree`] (INV-W4).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReclaimStep {
    /// Unlink the reparse point at this absolute path WITHOUT recursing.
    UnlinkJunction(PathBuf),
    /// Remove the worktree rooted at this absolute path (git worktree
    /// remove --force, falling back to a dir remove). Only emitted AFTER
    /// all `UnlinkJunction` steps.
    RemoveWorktree(PathBuf),
    /// Explicitly do nothing (dirty / unknown action / dry-run). Carries a
    /// human-readable reason for the log.
    Skip(String),
}

/// Compute the ordered step plan for one instruction. PURE — no
/// filesystem mutation, no junction *verification* (that happens at
/// execution time, where we have the real disk). This is the function the
/// unit tests pin: it guarantees junction-unlinks come before the
/// worktree removal, that a dirty instruction yields only a `Skip`, that
/// an UNARMED action yields only `Skip`s, and that an instruction whose
/// worktree root is ABSENT on disk yields only a `Skip`.
///
/// A `Remove` is destructive only when `remove_armed`; unarmed, it logs
/// "would do X" exactly like the old global dry-run path.
///
/// `root_exists` is the caller's dispatch-time `worktree_path` existence
/// probe. `false` means coord's instruction is built on a stale census (the
/// worktree was deleted out-of-band), so the ENTIRE instruction is skipped.
/// The invariant this pins: a reclaim execution must never create a
/// filesystem path.
pub fn plan_reclaim(
    instr: &ReclaimInstruction,
    remove_armed: bool,
    root_exists: bool,
) -> Vec<ReclaimStep> {
    // Absent-root guard — a stale instruction for a worktree that no longer
    // exists must do NOTHING (the next census is the ack that clears it).
    if !root_exists {
        return vec![ReclaimStep::Skip(format!(
            "skipping {} — absent on disk (stale instruction; next census is the ack)",
            instr.worktree_path
        ))];
    }

    // Defense in depth #1 — NEVER act on a dirty worktree.
    if instr.is_dirty {
        return vec![ReclaimStep::Skip(format!(
            "is_dirty worktree {} — refusing all destructive action",
            instr.worktree_path
        ))];
    }

    // Arming — an unarmed Remove is advisory-only. We still emit a Skip so
    // the caller logs "would do X".
    let armed = match &instr.action {
        ReclaimAction::Remove => remove_armed,
        // Unknown actions are never "armed" — they always no-op below.
        ReclaimAction::Unknown(_) => true,
    };
    if !armed {
        return vec![ReclaimStep::Skip(format!(
            "unarmed: would {:?} worktree {} (reason={})",
            instr.action, instr.worktree_path, instr.reason
        ))];
    }

    let worktree = PathBuf::from(&instr.worktree_path);
    match &instr.action {
        ReclaimAction::Remove => {
            let mut steps: Vec<ReclaimStep> = Vec::new();
            // INV-W4: unlink EVERY junction first, in the order coord
            // listed them, BEFORE the recursive worktree removal. Each sink
            // kind expands to every path it may live at (see
            // [`remove_unlink_paths`]), so the unlink cannot miss the junction
            // the census measured.
            for rel in &instr.junctioned_paths {
                for p in remove_unlink_paths(&worktree, rel) {
                    steps.push(ReclaimStep::UnlinkJunction(p));
                }
            }
            // Only now the worktree removal.
            steps.push(ReclaimStep::RemoveWorktree(worktree));
            steps
        }
        ReclaimAction::Unknown(a) => vec![ReclaimStep::Skip(format!(
            "unknown reclaim action {a:?} for {} — ignoring",
            instr.worktree_path
        ))],
    }
}

/// Every path a Remove must unlink for sink kind `rel`, BEFORE the removal.
///
/// `"target"` yields BOTH `src-tauri/target` and `target`, as the backstop
/// sweep does, rather than only the one [`super::census::target_dir_for`]
/// measures: a junction may sit at either path whatever the manifests say, and
/// missing one would let the removal recurse through it. The extra step is free —
/// [`unlink_junction`] is a no-op on an absent path or a real directory —
/// and cannot widen what is deleted. Other kinds are a literal join.
fn remove_unlink_paths(worktree: &Path, rel: &str) -> Vec<PathBuf> {
    if rel == "target" {
        vec![
            worktree.join("src-tauri").join("target"),
            worktree.join("target"),
        ]
    } else {
        vec![worktree.join(rel)]
    }
}

// ---------------------------------------------------------------------------
// Execution (the side-effecting half).
// ---------------------------------------------------------------------------

/// Execute one planned step. Idempotent: a missing worktree / already-
/// unlinked junction is `Ok(())`, not an error.
pub(super) fn execute_step(step: &ReclaimStep) -> Result<(), String> {
    match step {
        ReclaimStep::Skip(reason) => {
            info!("worktree_reclaim: skip — {reason}");
            Ok(())
        }
        ReclaimStep::UnlinkJunction(path) => unlink_junction(path),
        ReclaimStep::RemoveWorktree(path) => remove_worktree(path),
    }
}

/// Unlink a junction WITHOUT recursing into it (INV-W4). Verifies the path
/// is a reparse point BEFORE removing — a path that isn't a junction
/// (already unlinked, or a real dir we didn't expect) is left untouched
/// and reported as a success no-op. The link is removed with
/// [`remove_link`] (NOT `remove_dir_all`): `remove_dir` on a Windows
/// reparse point, `unlink(2)` on a symlink elsewhere — never its target.
fn unlink_junction(path: &Path) -> Result<(), String> {
    if !path.exists() && !is_junction(path) {
        // Already gone (or never existed) — idempotent no-op.
        debug!(
            "worktree_reclaim: junction {} absent — nothing to unlink",
            path.display()
        );
        return Ok(());
    }
    if !is_junction(path) {
        // NOT a reparse point. NEVER recursively delete here — this is the
        // exact case that would gut the canonical tree. Leave it; coord
        // can re-evaluate.
        warn!(
            "worktree_reclaim: {} is NOT a junction (real dir?) — refusing to remove (INV-W4)",
            path.display()
        );
        return Ok(());
    }
    // Confirmed link — remove ONLY the link.
    match remove_link(path) {
        Ok(()) => {
            info!("worktree_reclaim: unlinked junction {}", path.display());
            Ok(())
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(format!("unlink junction {}: {e}", path.display())),
    }
}

/// Remove the worktree dir. Tries `git worktree remove --force` from the
/// worktree itself first (so git prunes its administrative metadata);
/// falls back to a plain `remove_dir_all`. Safe to call only AFTER every
/// junction has been unlinked (the caller's plan guarantees the ordering).
/// Idempotent: a missing dir is `Ok(())`.
///
/// ## INV-W5 — never recursively delete a real clone
///
/// The fallback is unconditional: it does not care WHY `git worktree remove`
/// failed. On a repo root that command always fails ("is a main working tree"),
/// so the `remove_dir_all` below would delete the whole clone, object store
/// included. Neither dirty guard catches it — a clean clone is genuinely clean.
///
/// So prove the structure before destroying it, exactly as [`unlink_junction`]
/// proves a path is a reparse point before unlinking: a linked worktree has
/// `.git` as a FILE, a clone has it as a DIRECTORY. This guard is the last mile
/// and covers every caller — coord-issued instructions, the coord-absent
/// backstop sweep, and anything added later — so a classifier defect upstream
/// can cost a wasted instruction but never a repository.
///
/// ### An independent last mile cannot rest on a two-state predicate
///
/// It used to read `path.join(".git").is_dir()`, which is not a proof of
/// anything: `is_dir()` TRAVERSES symlinks and folds `EACCES` / `ENOTDIR` /
/// `EIO` / `ELOOP` / a dead mount into `false` — and `false` here means "not a
/// clone", i.e. "delete it". A real clone whose `.git` is a symlink to a
/// volume that is no longer mounted read `false`, passed the guard, and had
/// its whole working tree removed by the `remove_dir_all` below. The guard
/// was independent of the upstream classifier but not of the filesystem's
/// error paths, and a last mile that folds errors into permission is not a
/// last mile.
///
/// It now reads [`census::probe_clone_rootness`], which is tri-state for
/// exactly the reason [`super::dirty::GitPresence`] is: only
/// [`CloneRootness::NotCloneRoot`] is a MEASUREMENT of "safe to remove
/// recursively", and it is the only value this gate lets through. A clone
/// refuses; a path whose clone-ness could not be established refuses too, with
/// its own message, because "we could not look" is not "there is nothing
/// there".
pub(super) fn remove_worktree(path: &Path) -> Result<(), String> {
    if !path.exists() {
        debug!(
            "worktree_reclaim: worktree {} already gone — no-op",
            path.display()
        );
        return Ok(());
    }
    // Err, not a silent Ok, on BOTH refusing arms: neither must be counted as a
    // removal, and both must be loud enough to diagnose what stopped it.
    match super::census::probe_clone_rootness(path) {
        CloneRootness::NotCloneRoot => {}
        CloneRootness::CloneRoot => {
            return Err(format!(
                "refusing to remove {} — `.git` is a DIRECTORY, so this is a real \
                 clone, not a linked worktree (INV-W5)",
                path.display()
            ));
        }
        CloneRootness::Undetermined => {
            return Err(format!(
                "refusing to remove {} — could not determine whether `.git` is a \
                 clone's object store: it is a symlink we will not traverse, or \
                 the lookup failed for a reason that is not NotFound (EACCES, \
                 ENOTDIR, EIO, ELOOP, a dead mount). An unmeasured path is not a \
                 measured absence, and this is the last mile before \
                 remove_dir_all (INV-W5)",
                path.display()
            ));
        }
    }
    let path_str = path.to_string_lossy().to_string();
    // `git -C <wt> worktree remove --force <wt>` prunes the registration.
    let mut cmd = crate::process_helpers::no_window("git");
    cmd.args(["-C", &path_str, "worktree", "remove", "--force", &path_str]);
    let git_ok = matches!(
        run_probe(
            cmd,
            RECLAIM_CMD_TIMEOUT,
            "worktree_reclaim: git worktree remove"
        ),
        ProbeOutcome::Captured(_)
    );
    if git_ok {
        info!(
            "worktree_reclaim: git worktree remove --force {} ok",
            path.display()
        );
    }
    // Whether git removed it or not, ensure the dir is gone. At this point
    // all junctions are unlinked, so remove_dir_all can't recurse into a
    // canonical tree.
    if path.exists() {
        std::fs::remove_dir_all(path)
            .map_err(|e| format!("remove worktree dir {}: {e}", path.display()))?;
        info!("worktree_reclaim: removed worktree dir {}", path.display());
    }
    // A session dir we just emptied is garbage — prune it here so husks can
    // never accumulate 1:1 with successful reclaims.
    prune_empty_session_parent(path);
    Ok(())
}

/// Remove `worktree`'s parent when our removal just emptied it.
///
/// Session worktrees live at `<root>/<session-uuid>/<repo>`, so reclaiming the
/// `<repo>` checkout leaves the `<session-uuid>` dir behind as an empty husk.
/// Nothing else ever removed it on the coord-instructed path, so husks grew one
/// per successful reclaim — 1,554 of them observed on the operator's box
/// 2026-08-03 against only 28 populated dirs, which makes any directory-count
/// measurement of "how many worktrees are left" wildly wrong.
///
/// Two guards, mirroring [`backstop_sweep`]'s existing hygiene step (which
/// already did this for its own path — this brings the coord-instructed path
/// to parity):
///
///  1. **Non-recursive `remove_dir`** — never `remove_dir_all`. It fails
///     harmlessly when anything remains, so a sibling repo worktree for the
///     same session (concurrently allocated, or simply not yet reclaimed) is
///     never destroyed. That makes the operation inherently race-safe.
///  2. **UUID-named parents only** — the same scope test `backstop_sweep`
///     applies. The worktree root itself, `qontinui-root`, and operator
///     scratch dirs are not UUID-named, so this can never walk up out of the
///     session layer no matter what path a caller passes.
///
/// Best-effort by construction: every failure is expected traffic (non-empty,
/// already gone, or held), so nothing here can fail a reclaim.
pub(super) fn prune_empty_session_parent(worktree: &Path) {
    let Some(parent) = worktree.parent() else {
        return;
    };
    if !is_session_uuid_dir(parent) {
        debug!(
            "worktree_reclaim: parent {} is not a session-uuid dir — not pruning",
            parent.display()
        );
        return;
    }
    match std::fs::remove_dir(parent) {
        Ok(()) => info!(
            "worktree_reclaim: pruned empty session dir {}",
            parent.display()
        ),
        Err(e) => debug!(
            "worktree_reclaim: session dir {} not pruned ({e}) — expected when \
             siblings remain",
            parent.display()
        ),
    }
}

/// Is `path`'s final segment a session UUID?
///
/// The scope test every session-dir prune shares. The worktree root itself,
/// `qontinui-root`, and operator scratch dirs are not UUID-named, so a prune
/// keyed on this can never walk up out of the session layer no matter what
/// path a caller passes.
fn is_session_uuid_dir(path: &Path) -> bool {
    path.file_name()
        .and_then(|n| n.to_str())
        .is_some_and(|n| Uuid::parse_str(n).is_ok())
}

/// Re-verify dirtiness at execution time (defense in depth — the pull may
/// be stale). Reclaim-scoped: `git status --porcelain` MINUS the runner's own
/// untracked scaffolding, via [`super::dirty::verdict_of_porcelain`] — the same
/// predicate the census reports with, so the two can never disagree and
/// strand a worktree as "clean per coord, dirty per the runner" forever.
///
/// ## A tree we could not read is DIRTY, not clean
///
/// This used to map every probe failure to `false`, on the reasoning that a
/// failed `.output()` had always done so. That reasoning was only half right,
/// and the missing half is a data-loss path:
///
/// * A failed `.output()` DID answer `false` — but a HUNG `git status` never
///   returned at all, so [`execute_pull`]'s `Remove` guard could not be
///   reached with a fabricated "clean". The hang was a (terrible) safety
///   interlock.
/// * Bounding the child removed that interlock. A concurrent `index.lock` —
///   exactly the hang class the bound exists for — now returns
///   [`ProbeOutcome::Degraded`] at [`RECLAIM_CMD_TIMEOUT`], and a `false`
///   here lets the armed `Remove` through. [`remove_worktree`]'s own
///   `git worktree remove --force` is bounded by the same budget and degrades
///   to `std::fs::remove_dir_all` — so the uncommitted work is destroyed and
///   the only trace is a WARN naming a killed pid.
///
/// So an unreadable tree answers `true` (see
/// [`super::dirty::DirtyVerdict::as_conservative_bool`]). The one carve-out is
/// a directory with NO `.git` at all, which cannot be holding uncommitted work
/// — the same distinction [`backstop_dirty_verdict`] has always made.
pub(super) fn worktree_is_dirty(path: &Path) -> bool {
    super::dirty::probe_reclaim_dirty(
        path,
        RECLAIM_CMD_TIMEOUT,
        "worktree_reclaim: git status --porcelain",
    )
    .as_conservative_bool()
}

// ---------------------------------------------------------------------------
// G6 — in-flight-build guard (runner-only). Pure-ish + injectable for tests.
// ---------------------------------------------------------------------------

/// Resolve the G6 activity window (seconds) from the env, default 600s.
fn activity_window_secs() -> u64 {
    std::env::var("QONTINUI_WORKTREE_RECLAIM_ACTIVITY_WINDOW_SECS")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(DEFAULT_ACTIVITY_WINDOW_SECS)
}

/// True iff `path` exists and its mtime is younger than `window`.
/// A missing path → `false` (not active). An unreadable mtime is treated
/// conservatively as active (`true`) — we'd rather skip than reclaim a tree
/// we can't reason about.
fn path_recently_touched(path: &Path, window: Duration) -> bool {
    let meta = match std::fs::metadata(path) {
        Ok(m) => m,
        // Missing path is fine — nothing to be active.
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return false,
        // Any other IO error → conservative: treat as active.
        Err(_) => return true,
    };
    match meta.modified() {
        Ok(mtime) => match mtime.elapsed() {
            // Younger than the window → recently touched.
            Ok(elapsed) => elapsed < window,
            // mtime in the future (clock skew) → treat as recently touched.
            Err(_) => true,
        },
        // Unreadable mtime → conservative: active.
        Err(_) => true,
    }
}

/// True iff a live `cargo` invocation holds a `.cargo-lock` under any profile
/// dir of `target_dir` (`debug`, `release`, and every first-level child —
/// custom profiles and per-triple dirs).
///
/// **Linux:** read from `/proc/locks` ([`super::cargo_locks::target_lock_state`]).
/// cargo's lock there is an advisory `flock`, so the Windows probe below — a
/// write-open that FAILS — always succeeds and could never see a build. A read
/// the answer depends on that fails reads as held: G6 would rather skip a
/// worktree than reclaim one it could not reason about.
#[cfg(target_os = "linux")]
fn cargo_lock_held(target_dir: &Path) -> bool {
    use super::cargo_locks::{target_lock_state, TargetLockState};
    target_lock_state(target_dir) != TargetLockState::Free
}

/// True iff a live `cargo` invocation holds a `.cargo-lock` under any profile
/// dir of `target_dir`.
///
/// We probe `target/debug`, `target/release`, and every `target/*/`
/// directory one level deep (covers custom profiles + per-triple dirs).
///
/// **Windows:** cargo takes its lock with an exclusive `LockFileEx` byte-range
/// lock, not a sharing mode, so an open-with-write of a held `.cargo-lock`
/// SUCCEEDS and could never see a build. The probe is
/// [`super::cargo_locks::lock_file_held`] — a non-blocking `File::try_lock`,
/// which answers `WouldBlock` while cargo holds it. The old write-open test
/// stays as a second signal, so a holder that denies write sharing still reads
/// as building. A lock that cannot be opened or lock-probed reads as building
/// too: G6 would rather skip a worktree than reclaim one it could not reason
/// about. Only a lock a stat positively reports absent reads as not building.
#[cfg(not(target_os = "linux"))]
fn cargo_lock_held(target_dir: &Path) -> bool {
    // Collect candidate profile dirs: the two well-known ones plus any
    // first-level subdir of `target/`.
    let mut profile_dirs: Vec<PathBuf> = vec![target_dir.join("debug"), target_dir.join("release")];
    if let Ok(entries) = std::fs::read_dir(target_dir) {
        for entry in entries.flatten() {
            let p = entry.path();
            if p.is_dir() {
                profile_dirs.push(p);
            }
        }
    }

    for dir in profile_dirs {
        let lock = dir.join(".cargo-lock");
        match std::fs::symlink_metadata(&lock) {
            // No lock file here — this profile isn't building.
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            // Can't even stat it (other error) → conservative: building.
            Err(_) => return true,
            Ok(_) => {}
        }
        // Lock present — try-lock it (cargo's `LockFileEx` lock), then also
        // write-open it (a holder that denies write sharing). Free under both
        // (a stale lock from a crashed build) → not building in this dir.
        match super::cargo_locks::lock_file_held(&lock) {
            Some(true) => return true,
            Some(false) => {}
            // Vanished since the stat → nothing holds it. Only a stat that
            // positively answers "absent" counts; a failed one is conservative.
            None if matches!(lock.try_exists(), Ok(false)) => continue,
            // Unopenable or un-probeable → conservative: building.
            None => return true,
        }
        match std::fs::OpenOptions::new().write(true).open(&lock) {
            Ok(_) => continue,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(_) => return true, // sharing/permission failure → building
        }
    }
    false
}

/// G6 probe with the env-resolved activity window — the shared entrypoint
/// for the executor AND the census shadow-mode report
/// ([`super::census`] pushes the result per worktree per tick as
/// `building`, so coord can gauge would-be G6 skips while arming is OFF).
pub(super) fn probe_building(worktree: &Path) -> bool {
    worktree_is_building(worktree, Duration::from_secs(activity_window_secs()))
}

/// Census-only build signal: a genuinely-held cargo build lock under
/// `<worktree>/target/`, and NOTHING else. Unlike [`probe_building`] (used by
/// the reclaim executor, which legitimately also skips a recently-touched
/// worktree) this DROPS the recent-activity heuristic — an editor save,
/// `git status`, or any write to the worktree root bumps mtime WITHOUT a build
/// in flight. Reporting that as `building` in the FLEET census over-reported
/// coord's build-concurrency gauge (`count_building` climbed across idle/edited
/// dev worktrees with no real builds), pinning `decide_isolation` in rule 3c so
/// every allocate `Wait`-ed and sessions fell back to the shared root. Phase 2
/// of `plans/2026-06-08-coord-build-slot-budget-saturation-fix.md`; coord's
/// building-freshness TTL is the backstop for any flag that still goes stale.
///
/// **Linux observes the build instead of predicting it** (plan
/// `2026-11-19-coord-prices-every-building-linux-agent-worktree-as-a-dedicated-target`
/// D1). A wrapper build in a linked worktree (cargo-guard, cargo-verify) locks
/// the PRIMARY's shared target, not `<worktree>/target`, so a probe of the
/// worktree's own target cannot see it even once it can see a flock. The
/// census instead takes every build process with a `/proc/locks` row
/// ([`super::cargo_locks::build_snapshot`], reused for
/// [`CENSUS_BUILD_SNAPSHOT_MAX_AGE`] across the walk's rows) and attributes
/// each `.cargo-lock` holder to the checkout it builds ([`attribute_build`]);
/// the row then reports `building = Some(true)` AND the target root that
/// build actually locks, which is what coord prices it against.
pub(super) fn probe_building_for_census(worktree: &Path) -> CensusBuild {
    #[cfg(target_os = "linux")]
    {
        let snap = super::cargo_locks::build_snapshot(CENSUS_BUILD_SNAPSHOT_MAX_AGE);
        census_build_from_snapshot(worktree, snap.as_deref())
    }
    #[cfg(not(target_os = "linux"))]
    {
        CensusBuild {
            building: Some(cargo_lock_held(&worktree.join("target"))),
            target_dir: None,
        }
    }
}

/// The Linux census answer for `worktree` from an already-read build
/// snapshot: canonicalize, [`attribute_build`], then re-express an observed
/// in-tree target in the worktree's own spelling ([`relexicalize`]).
///
/// Split out of [`probe_building_for_census`] so a test can hand the row
/// builder a snapshot of ONLY the build processes it spawned: the live
/// snapshot is box-wide, and any other build on a shared CI host whose dir
/// cannot be read makes every row UNKNOWN (finding `b583b390`, job
/// 156399650579 on nawa-sup-3).
#[cfg(target_os = "linux")]
pub(super) fn census_build_from_snapshot(
    worktree: &Path,
    snap: Option<&super::cargo_locks::BuildSnapshot>,
) -> CensusBuild {
    let wt = std::fs::canonicalize(worktree).unwrap_or_else(|_| worktree.to_path_buf());
    let mut observed = attribute_build(&wt, snap, &is_checkout_root);
    observed.target_dir = observed
        .target_dir
        .map(|dir| relexicalize(&dir, &wt, worktree));
    observed
}

/// How long one build snapshot serves the census walk's rows. A walk visits
/// ~1250 worktrees; re-reading `/proc` for every row would cost one read per
/// lock-holding process per row. A build older than this is still seen; one
/// that starts or ends inside the window is reported one window late — or
/// sooner, since any fresher reading (the G6 guard always reads fresh)
/// replaces the cached one.
#[cfg(target_os = "linux")]
const CENSUS_BUILD_SNAPSHOT_MAX_AGE: Duration = Duration::from_secs(10);

/// What the census observed about one worktree's in-flight build.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(super) struct CensusBuild {
    /// `Some(true)` a build is in flight, `Some(false)` observed idle, `None`
    /// UNKNOWN (Linux: `/proc/locks` could not be read, or a build process
    /// that may be this worktree's could not be attributed).
    pub building: Option<bool>,
    /// The target root the observed build locks. Set only when `building` is
    /// `Some(true)` on Linux; `None` leaves the census to its predicted target
    /// dir ([`super::census::resolve_build_target`]).
    pub target_dir: Option<PathBuf>,
}

/// A directory that is the root of a git checkout of its own (`.git` dir or
/// file) — a nested checkout's builds are not its enclosing checkout's.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
fn is_checkout_root(dir: &Path) -> bool {
    std::fs::symlink_metadata(dir.join(".git")).is_ok()
}

/// Re-express a canonical path inside `canonical_wt` in the worktree's own
/// (lexical) spelling, so an observed in-tree `build_target_dir` stays inside
/// the row's `path` when the workspace is reached through a symlink. A path
/// outside the worktree is returned unchanged.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
fn relexicalize(path: &Path, canonical_wt: &Path, lexical_wt: &Path) -> PathBuf {
    path.strip_prefix(canonical_wt)
        .map_or_else(|_| path.to_path_buf(), |rel| lexical_wt.join(rel))
}

/// Pure: does a build of `build_dir` belong to `checkout`? `build_dir` must
/// lie inside `checkout`, and no directory from `build_dir` up to (excluding)
/// `checkout` may itself be a checkout root — a worktree nested inside
/// another checkout (`<repo>/.claude/worktrees/x`) owns its own builds.
/// Both paths must already be canonical.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub(super) fn build_dir_belongs_to_checkout(
    build_dir: &Path,
    checkout: &Path,
    is_checkout_root: &dyn Fn(&Path) -> bool,
) -> bool {
    if !build_dir.starts_with(checkout) {
        return false;
    }
    let mut cur = build_dir;
    while cur != checkout {
        if is_checkout_root(cur) {
            return false;
        }
        match cur.parent() {
            Some(parent) => cur = parent,
            None => return false,
        }
    }
    true
}

/// Pure: the census answer for `worktree` (canonical) from a build snapshot.
///
/// - No snapshot → UNKNOWN.
/// - A `.cargo-lock` holder building this worktree → `Some(true)` and its
///   target root. When several roots are locked, one inside the worktree wins
///   (those bytes land in the worktree and coord prices it dedicated), else
///   the lexically first, so the choice is stable across ticks.
/// - A holder building this worktree whose fds could not be read, or any
///   build process whose build dir could not be read (it may be this
///   worktree's) → UNKNOWN: the census cannot name a target, and cannot say
///   the worktree is idle.
/// - Otherwise observed idle. A waiter — a cargo queued on a target lock —
///   is not yet building and does not make the census row `building`; the G6
///   guard counts it ([`g6_build_in`]).
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub(super) fn attribute_build(
    worktree: &Path,
    snapshot: Option<&super::cargo_locks::BuildSnapshot>,
    is_checkout_root: &dyn Fn(&Path) -> bool,
) -> CensusBuild {
    let Some(snapshot) = snapshot else {
        return CensusBuild::default();
    };
    let mut roots: Vec<&Path> = Vec::new();
    let mut unknown = false;
    for p in &snapshot.procs {
        let Some(dir) = p.build_dir.as_deref() else {
            unknown = true;
            continue;
        };
        if !p.holder || !build_dir_belongs_to_checkout(dir, worktree, is_checkout_root) {
            continue;
        }
        match p.held_roots.as_deref() {
            Some(held) => roots.extend(held.iter().map(PathBuf::as_path)),
            None => unknown = true,
        }
    }
    roots.sort();
    roots.dedup();
    let chosen = roots
        .iter()
        .find(|r| r.starts_with(worktree))
        .or(roots.first())
        .map(|r| r.to_path_buf());
    match chosen {
        Some(dir) => CensusBuild {
            building: Some(true),
            target_dir: Some(dir),
        },
        None if unknown => CensusBuild::default(),
        None => CensusBuild {
            building: Some(false),
            target_dir: None,
        },
    }
}

/// Pure: the G6 answer for `worktree` (canonical) — may a build be running in
/// it? True when there is no snapshot, when any build process's dir could not
/// be read, when another uid's build was seen but could not be attributed
/// and that uid could build in this worktree ([`foreign_build_may_be_in`]),
/// or when
/// any build process — holder or waiter, whatever lock it holds or waits on —
/// builds anywhere UNDER this worktree. The reclaim executor deletes on
/// `false`, so every unattributable reading is `true`.
///
/// Unlike [`attribute_build`], a build in a checkout NESTED inside this
/// worktree (`<wt>/.claude/worktrees/x`) counts: removing the worktree
/// deletes the nested checkout with it, so its build is live work here.
///
/// A cargo the snapshot classified as sweep-driven
/// ([`super::cargo_locks::classify_holder`] `Sweep`) is not in the snapshot,
/// so it does not hold a removal back: a sweep is the fleet's own cleanup,
/// not an agent's build.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub(super) fn g6_build_in(
    worktree: &Path,
    snapshot: Option<&super::cargo_locks::BuildSnapshot>,
    worktree_owner: WorktreeOwner,
) -> bool {
    let Some(snapshot) = snapshot else {
        return true;
    };
    foreign_build_may_be_in(&snapshot.foreign_unattributable_uids, worktree_owner)
        || snapshot.procs.iter().any(|p| match p.build_dir.as_deref() {
            None => true,
            Some(dir) => dir.starts_with(worktree),
        })
}

/// The worktree root as the G6 foreign-build check sees it.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum WorktreeOwner {
    /// `(owner uid, mode bits)` of the worktree root.
    Known(u32, u32),
    /// The root does not exist: no build can run in it.
    Absent,
    /// The root could not be stat'ed for another reason: UNKNOWN.
    Unknown,
}

/// Pure: may an unattributable build by one of `foreign_uids` be running in a
/// worktree whose root is `owner`? Only a uid that can WRITE the worktree can
/// build in it: its owner, or anyone when the worktree is world-writable. An
/// absent root cannot host a build; an unreadable one is UNKNOWN and counts.
///
/// The group-write bit is NOT counted. A worktree group-writable to its
/// owner's private group (umask 002, as measured on device bcf4751a
/// 2026-11-30) grants nothing to another uid, and counting the bit would
/// restore the box-wide hold this narrows away. A foreign uid that shares a
/// non-private group with the owner is residue. Narrowing to writers keeps a
/// CI user's builds from holding back reclaim of every agent worktree on a
/// shared box; an in-tree build is still caught by the inode-matched
/// [`cargo_lock_held`] check, which needs no access to the process.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub(super) fn foreign_build_may_be_in(foreign_uids: &[u32], owner: WorktreeOwner) -> bool {
    if foreign_uids.is_empty() {
        return false;
    }
    match owner {
        WorktreeOwner::Unknown => true,
        WorktreeOwner::Absent => false,
        WorktreeOwner::Known(uid, mode) => foreign_uids.contains(&uid) || mode & 0o002 != 0,
    }
}

/// G6: is this worktree currently being built? Any signal → skip.
/// Injectable (takes the worktree root) so tests drive it with tempdirs.
///
///   (a) a held `.cargo-lock` under `<worktree>/target/`, or
///   (b) (Linux) a build process — holding or queued on a lock — building this
///       worktree, whatever target it locks; or one that could not be
///       attributed; or the snapshot could not be read ([`g6_build_in`],
///       always read fresh), or
///   (c) `target/`, `node_modules/`, or the worktree root touched within
///       `window`.
fn worktree_is_building(worktree: &Path, window: Duration) -> bool {
    let target = worktree.join("target");
    if cargo_lock_held(&target) {
        return true;
    }
    // (c) a build running from ANY checkout of this allocation: all of them
    // build into the one shared target, so it holds every remove in the
    // allocation (Phase 4 of plan `2026-10-14-declared-sibling-worktree-
    // reaped-while-its-allocation-is-held`). Every removal path reaches G6
    // through this function (or `busy_allocation_sibling_with`, which calls it).
    if let Some(agent_dir) = worktree.parent() {
        if is_session_uuid_dir(agent_dir) && shared_build_active_for(agent_dir) {
            info!(
                "worktree_reclaim: {} — building(shared-target): an allocation checkout \
                 has an in-flight cargo run record",
                worktree.display()
            );
            return true;
        }
    }
    #[cfg(target_os = "linux")]
    {
        let snap = super::cargo_locks::build_snapshot(Duration::ZERO);
        #[cfg(test)]
        let snap = snap.map(|s| std::sync::Arc::new(own_descendant_builds_only(&s)));
        let wt = std::fs::canonicalize(worktree).unwrap_or_else(|_| worktree.to_path_buf());
        let owner = {
            use std::os::unix::fs::MetadataExt;
            match std::fs::metadata(&wt) {
                Ok(m) => WorktreeOwner::Known(m.uid(), m.mode()),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => WorktreeOwner::Absent,
                Err(_) => WorktreeOwner::Unknown,
            }
        };
        if g6_build_in(&wt, snap.as_deref(), owner) {
            return true;
        }
    }
    // Recent-activity window across the sink top-levels + the root.
    path_recently_touched(&target, window)
        || path_recently_touched(&worktree.join("node_modules"), window)
        || path_recently_touched(worktree, window)
}

/// Test builds only: narrow a live build snapshot to the builds THIS test
/// process spawned (its descendants), with no foreign uids.
///
/// `build_snapshot` reads the host's real `/proc/locks`. On a shared CI host
/// (the org pool, where other runner registrations compile concurrently) a
/// cargo of another job whose cwd this uid cannot read lands in the snapshot as
/// an unattributable build (`build_dir: None`) or a foreign uid, and G6 then
/// reads EVERY tempdir as building. That made the "not building" tests
/// host-dependent: they went red on nawa-org-24 and green on the dedicated
/// `qontinui-runner-ci` pool. A test's own fake builds
/// (`cargo_locks::tests::spawn_fake_build`) are children of the test process,
/// so the attribution logic they exercise is unchanged. The snapshot being
/// unreadable (`None`) is kept as is.
#[cfg(all(test, target_os = "linux"))]
fn own_descendant_builds_only(
    s: &super::cargo_locks::BuildSnapshot,
) -> super::cargo_locks::BuildSnapshot {
    let me = std::process::id();
    let descends_from_me = |mut pid: u32| {
        // Bounded walk up the ppid chain; an unreadable link is not ours.
        for _ in 0..64 {
            if pid == me {
                return true;
            }
            if pid <= 1 {
                return false;
            }
            match std::fs::read_to_string(format!("/proc/{pid}/stat"))
                .ok()
                .and_then(|stat| super::cargo_locks::ppid_from_stat(&stat))
            {
                Some(parent) => pid = parent,
                None => return false,
            }
        }
        false
    };
    super::cargo_locks::BuildSnapshot {
        procs: s
            .procs
            .iter()
            .filter(|p| descends_from_me(p.pid))
            .cloned()
            .collect(),
        foreign_unattributable_uids: Vec::new(),
    }
}

// ---------------------------------------------------------------------------
// Shared-target build signal (Phase 4b). `cargo-guard.sh` / `cargo-verify.sh`
// write `<git-dir>/cargo-verify-last.json` with `finished_at: null` when a run
// STARTS (before it queues for the build lock) and rewrite it at END; the
// heartbeat (4a) keeps its mtime fresh while the run is in flight. A build in
// one checkout of an allocation compiles against its declared siblings, so it
// holds every remove in the allocation.
// ---------------------------------------------------------------------------

const DEFAULT_BUILD_RECORD_STALE_SECS: u64 = 120;

fn build_record_stale_secs() -> u64 {
    std::env::var("QONTINUI_WORKTREE_RECLAIM_BUILD_LOCK_STALE_SECS")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(DEFAULT_BUILD_RECORD_STALE_SECS)
}

/// Resolve a checkout's git dir from its `.git`: a directory is itself the git
/// dir; a gitlink file is `gitdir: <path>` (relative paths resolve against the
/// checkout). `None` when there is no resolvable `.git`.
fn resolve_git_dir(checkout: &Path) -> Option<PathBuf> {
    let dot_git = checkout.join(".git");
    let meta = std::fs::symlink_metadata(&dot_git).ok()?;
    if meta.is_dir() {
        return Some(dot_git);
    }
    let text = std::fs::read_to_string(&dot_git).ok()?;
    let rel = text
        .lines()
        .find_map(|l| l.trim().strip_prefix("gitdir:"))?;
    let p = PathBuf::from(rel.trim());
    Some(if p.is_absolute() { p } else { checkout.join(p) })
}

/// Liveness of the process a run record names.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PidState {
    /// A live process whose start is consistent with the record.
    Alive,
    /// No such process, or the pid was reused by a later process.
    Dead,
    /// Cannot be established (unparseable pid; on Windows an absent pid, since
    /// the wrapper records a MSYS `$$` that need not be a Windows pid).
    Unknown,
}

/// Hard ceiling for an unfinished record whose pid is Alive or Unknown. The
/// longest wrapper lock wait is 14400 s (cargo-verify), so 6 h bounds a record
/// nothing will ever finish.
const DEFAULT_BUILD_RECORD_MAX_SECS: u64 = 6 * 3600;

fn build_record_max_secs() -> u64 {
    static LOGGED: std::sync::Once = std::sync::Once::new();
    let v = std::env::var("QONTINUI_WORKTREE_RECLAIM_BUILD_RECORD_MAX_SECS")
        .ok()
        .and_then(|s| s.parse::<u64>().ok());
    if let Some(v) = v {
        LOGGED.call_once(|| {
            warn!(
                "worktree_reclaim: QONTINUI_WORKTREE_RECLAIM_BUILD_RECORD_MAX_SECS={v} \
                 overrides the default {DEFAULT_BUILD_RECORD_MAX_SECS}s (floored at the \
                 stale bound)"
            )
        });
    }
    v.unwrap_or(DEFAULT_BUILD_RECORD_MAX_SECS)
}

/// Pure pid classification. `present_start` is the start time (unix secs) of a
/// process holding the pid, `None` when no process does; `rec_start` is the
/// record's `started_at` (unix secs).
///
/// `shared_pid_namespace` is true only where the recorded pid and the prober's
/// pid come from the same namespace. On Windows the wrapper records the MSYS
/// `$$`, which is NOT a Windows pid, so a Windows process that merely shares
/// the number says nothing about the build: there a present process is never
/// Dead (the max-age ceiling bounds the hold) and an absent one is Unknown.
/// Slack, in seconds, between the record's `started_at` and a pid holder's start
/// before the holder counts as a REUSED pid. Wide on purpose: Linux/WSL clock
/// steps can shift either timestamp by minutes, and misreading a live build as
/// Dead releases its allocation.
const PID_REUSE_SLACK_SECS: i64 = 300;

fn classify_pid(
    present_start: Option<i64>,
    rec_start: Option<i64>,
    shared_pid_namespace: bool,
) -> PidState {
    match present_start {
        Some(start) => match rec_start {
            // A later-started holder of the number is a reused pid, but only
            // where that inference is sound.
            Some(rs) if shared_pid_namespace && start > rs + PID_REUSE_SLACK_SECS => PidState::Dead,
            _ => PidState::Alive,
        },
        None if shared_pid_namespace => PidState::Dead,
        None => PidState::Unknown,
    }
}

/// Real pid probe over sysinfo. `started_at` is the record's RFC3339 start.
fn probe_record_pid(pid: u32, started_at: Option<&str>) -> PidState {
    let spid = sysinfo::Pid::from_u32(pid);
    let mut sys = sysinfo::System::new();
    sys.refresh_processes(sysinfo::ProcessesToUpdate::Some(&[spid]), true);
    let rec_start = started_at
        .and_then(|s| chrono::DateTime::parse_from_rfc3339(s).ok())
        .map(|d| d.timestamp());
    classify_pid(
        sys.process(spid).map(|p| p.start_time() as i64),
        rec_start,
        !cfg!(windows),
    )
}

/// Is the run record at `record` an in-flight build?
///
/// `finished_at` null is required. A record whose mtime is within `stale` is
/// active (the claude-config run-record heartbeat keeps a live run's mtime
/// fresh, when the wrapper in use carries it). A record that is
/// mtime-stale is NOT assumed dead, because a build without the heartbeat is
/// silent for its whole length: the recorded pid (with `started_at`) is the
/// independent backstop. Alive or Unknown pid holds (fail closed) up to
/// `max_age`; a Dead pid does not. A fresh record that cannot be read or parsed
/// fails CLOSED; an absent one is not a build.
fn run_record_is_active_with(
    record: &Path,
    stale: Duration,
    max_age: Duration,
    probe: &dyn Fn(u32, Option<&str>) -> PidState,
) -> bool {
    // A ceiling below the stale bound would release a record the heartbeat
    // window still calls fresh.
    let max_age = max_age.max(stale);
    let meta = match std::fs::metadata(record) {
        Ok(m) => m,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return false,
        Err(_) => return true, // present but unstat-able: fail closed
    };
    // An mtime in the future or unreadable cannot be shown stale -> fresh.
    let age = meta.modified().ok().and_then(|m| m.elapsed().ok());
    let is_stale = age.is_some_and(|a| a > stale);
    let Ok(text) = std::fs::read_to_string(record) else {
        return true;
    };
    let Ok(v) = serde_json::from_str::<serde_json::Value>(&text) else {
        return !is_stale || age.is_some_and(|a| a <= max_age);
    };
    // Only a STRING that parses as an RFC3339 timestamp means finished. null,
    // absent, or any other shape (false, 0, "", garbage) is treated as
    // unfinished: fail closed.
    if let Some(serde_json::Value::String(f)) = v.get("finished_at") {
        if chrono::DateTime::parse_from_rfc3339(f).is_ok() {
            return false;
        }
    }
    if !is_stale {
        return true;
    }
    // Unfinished and mtime-stale: ask whether the run is still alive.
    if age.is_some_and(|a| a > max_age) {
        return false;
    }
    let state = match v
        .get("pid")
        .and_then(|p| p.as_u64())
        .and_then(|p| u32::try_from(p).ok())
    {
        Some(pid) => probe(pid, v.get("started_at").and_then(|s| s.as_str())),
        None => PidState::Unknown,
    };
    state != PidState::Dead
}

fn run_record_is_active(record: &Path, stale: Duration) -> bool {
    run_record_is_active_with(
        record,
        stale,
        Duration::from_secs(build_record_max_secs()),
        &probe_record_pid,
    )
}

/// [`shared_build_active_for`] with the staleness bound injected.
fn shared_build_active_for_with(agent_dir: &Path, stale: Duration) -> bool {
    shared_build_active_for_probed(
        agent_dir,
        stale,
        Duration::from_secs(build_record_max_secs()),
        &probe_record_pid,
    )
}

/// [`shared_build_active_for_with`] with the ceiling and pid probe injected.
fn shared_build_active_for_probed(
    agent_dir: &Path,
    stale: Duration,
    max_age: Duration,
    probe: &dyn Fn(u32, Option<&str>) -> PidState,
) -> bool {
    let Ok(entries) = std::fs::read_dir(agent_dir) else {
        return false; // an unreadable agent dir is reported by the sibling scan
    };
    for entry in entries.flatten() {
        if !entry.file_type().map(|t| t.is_dir()).unwrap_or(false) {
            continue;
        }
        let Some(git_dir) = resolve_git_dir(&entry.path()) else {
            continue;
        };
        if run_record_is_active_with(
            &git_dir.join("cargo-verify-last.json"),
            stale,
            max_age,
            probe,
        ) {
            return true;
        }
    }
    false
}

/// Is a cargo run in flight from any checkout under `agent_dir`?
pub(super) fn shared_build_active_for(agent_dir: &Path) -> bool {
    shared_build_active_for_with(agent_dir, Duration::from_secs(build_record_stale_secs()))
}

// ---------------------------------------------------------------------------
// Incarnation guard (Phase 2c). A remove decided for one directory must not
// delete a different directory re-created at the same path.
// ---------------------------------------------------------------------------

/// Birth time of the worktree directory: the mtime of its `.git` gitlink FILE
/// (written once by `git worktree add`; NTFS name tunneling restores a deleted
/// name's creation time but not its mtime), on every OS. Falls back to
/// `metadata.created()` when `.git` is not a regular file. `None` = unreadable.
pub(super) fn dir_birth_time(worktree: &Path) -> Option<chrono::DateTime<chrono::Utc>> {
    if let Ok(m) = std::fs::metadata(worktree.join(".git")) {
        if m.is_file() {
            return m.modified().ok().map(chrono::DateTime::<chrono::Utc>::from);
        }
    }
    std::fs::metadata(worktree)
        .ok()?
        .created()
        .ok()
        .map(chrono::DateTime::<chrono::Utc>::from)
}

/// Bounded `git rev-parse HEAD`.
fn live_head_sha(worktree: &Path) -> Option<String> {
    let wt = worktree.to_str()?;
    let mut cmd = crate::process_helpers::no_window("git");
    cmd.args(["-C", wt, "rev-parse", "HEAD"]);
    match run_probe(
        cmd,
        RECLAIM_CMD_TIMEOUT,
        "worktree_reclaim: git rev-parse HEAD",
    ) {
        ProbeOutcome::Captured(out) => {
            let s = String::from_utf8_lossy(&out).trim().to_string();
            (!s.is_empty()).then_some(s)
        }
        _ => None,
    }
}

/// Pure incarnation decision. `Ok(())` = proceed; `Err(msg)` = refuse.
/// `None` echoed => that comparison is skipped; unreadable live with `Some`
/// echoed => refuse. Birth times compare to within 1 ms, which absorbs
/// sub-microsecond truncation if the value round-tripped through a store of
/// lower precision.
fn incarnation_verdict(
    echoed_born: Option<&str>,
    echoed_head: Option<&str>,
    live_born: Option<chrono::DateTime<chrono::Utc>>,
    live_head: Option<&str>,
) -> Result<(), String> {
    let mut bad = false;
    let mut parts: Vec<String> = Vec::new();
    if let Some(echoed) = echoed_born {
        let parsed = chrono::DateTime::parse_from_rfc3339(echoed)
            .ok()
            .map(|d| d.with_timezone(&chrono::Utc));
        let same = matches!((parsed, live_born), (Some(e), Some(l))
            if (e - l).num_milliseconds().abs() <= 1);
        bad |= !same;
        parts.push(format!(
            "born {} vs {echoed}",
            live_born
                .map(|d| d.to_rfc3339())
                .unwrap_or_else(|| "<unreadable>".into())
        ));
    }
    if let Some(echoed) = echoed_head {
        bad |= live_head != Some(echoed);
        parts.push(format!(
            "head {} vs {echoed}",
            live_head.unwrap_or("<unreadable>")
        ));
    }
    if bad {
        Err(format!(
            "directory is not the incarnation the census judged ({})",
            parts.join(", ")
        ))
    } else {
        Ok(())
    }
}

/// The ONE incarnation guard every removal path calls before an armed remove.
/// Reads live values only for echoed fields that are `Some`. Logs the refusal.
pub(super) fn check_incarnation(
    worktree: &Path,
    echoed_born: Option<&str>,
    echoed_head: Option<&str>,
) -> Result<(), String> {
    let live_born = echoed_born.and_then(|_| dir_birth_time(worktree));
    let live_head = echoed_head.and_then(|_| live_head_sha(worktree));
    let r = incarnation_verdict(echoed_born, echoed_head, live_born, live_head.as_deref());
    if let Err(msg) = &r {
        warn!(
            "worktree_reclaim: {} — skipping remove: {msg}",
            worktree.display()
        );
    }
    r
}

/// [`check_incarnation`] for an instruction.
pub(super) fn check_instruction_incarnation(
    worktree: &Path,
    instr: &ReclaimInstruction,
) -> Result<(), String> {
    check_incarnation(
        worktree,
        instr.dir_created_at.as_deref(),
        instr.head_sha.as_deref(),
    )
}

// ---------------------------------------------------------------------------
// Allocation-sibling guard — a remove waits for the whole allocation.
//
// One coord allocation materialises several checkouts side by side under
// `<worktree-root>/<agent-uuid>/` (the requested repo plus every declared
// sibling build dependency). coord's remove instruction is per-path, and the
// G1/G6 guards above only look at the TARGET — so a remove could proceed while
// the allocation's other checkout held uncommitted work or a live build that
// still compiles against it. Plan
// `2026-10-07-runner-executes-a-coord-remove-without-checking-the-allocations-other-checkouts`
// Phase 1.
// ---------------------------------------------------------------------------

/// Why an allocation sibling holds a removal back.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum SiblingBusy {
    /// `git status --porcelain` answered and reported real work.
    Dirty,
    /// The sibling (or the agent dir itself) could not be read: the dirty
    /// probe did not answer, its `.git` presence is undeterminable, or the
    /// directory listing / an entry's file type errored. Fails closed.
    Unreadable,
    /// G6 — a held `.cargo-lock` or recent activity inside the window.
    Building,
}

impl SiblingBusy {
    pub(super) fn as_str(self) -> &'static str {
        match self {
            SiblingBusy::Dirty => "dirty",
            SiblingBusy::Unreadable => "unreadable",
            SiblingBusy::Building => "building",
        }
    }
}

/// The first checkout beside `worktree` in its allocation that is dirty,
/// unreadable or building — `None` when every sibling is clean and idle, and
/// a removal of `worktree` may proceed as far as the allocation is concerned.
///
/// Scope: the agent dir is `worktree.parent()`, and the guard applies ONLY
/// when that is a session-uuid dir ([`is_session_uuid_dir`]). Any other parent
/// — a sibling-scan worktree at the workspace root — is a no-op, so the guard
/// can never turn into a walk of every canonical checkout.
///
/// Per sibling directory (the target itself, `.cargo/`, stray files and
/// symlinks are skipped): a sibling MEASURED to have no `.git` is not a
/// checkout, so git has nothing to report on it — it is skipped once the
/// activity check finds it idle (a non-git build output can still be
/// building). Skipping it is deliberate rather than leaning on
/// [`super::dirty::verdict_from_outcome`]'s carve-out: the carve-out only fires
/// when `git status` DEGRADES, and a no-`.git` dir nested in an enclosing repo
/// gets that repo's porcelain instead. Otherwise the tri-state dirty probe
/// (only [`super::dirty::DirtyVerdict::permits_removal`] passes) and then
/// [`probe_building`]'s G6 signal.
///
/// Fail-closed: an unreadable agent dir reports the agent dir itself as
/// [`SiblingBusy::Unreadable`]; an entry whose type cannot be read reports
/// that entry.
pub(super) fn busy_allocation_sibling(worktree: &Path) -> Option<(PathBuf, SiblingBusy)> {
    busy_allocation_sibling_with(
        worktree,
        Duration::from_secs(activity_window_secs()),
        super::dirty::RECLAIM_DIRTY_PROBE_TIMEOUT,
    )
}

/// [`busy_allocation_sibling`] with the G6 window and the dirty-probe budget
/// injected, so tests drive it without touching the process environment.
fn busy_allocation_sibling_with(
    worktree: &Path,
    window: Duration,
    dirty_timeout: Duration,
) -> Option<(PathBuf, SiblingBusy)> {
    use super::dirty::{DirtyVerdict, GitPresence};

    let agent_dir = worktree.parent()?;
    if !is_session_uuid_dir(agent_dir) {
        return None;
    }
    let entries = match std::fs::read_dir(agent_dir) {
        Ok(entries) => entries,
        Err(e) => {
            warn!(
                "worktree_reclaim: cannot list allocation dir {} ({e}) — treating it as \
                 unreadable",
                agent_dir.display()
            );
            return Some((agent_dir.to_path_buf(), SiblingBusy::Unreadable));
        }
    };
    let target_name = worktree.file_name();
    for entry in entries {
        let Ok(entry) = entry else {
            return Some((agent_dir.to_path_buf(), SiblingBusy::Unreadable));
        };
        let name = entry.file_name();
        if Some(name.as_os_str()) == target_name || name == ".cargo" {
            continue;
        }
        let path = entry.path();
        match entry.file_type() {
            Ok(ft) if ft.is_dir() => {}
            Ok(_) => continue, // a stray file or a link — not a checkout
            Err(_) => return Some((path, SiblingBusy::Unreadable)),
        }
        match super::dirty::probe_git_presence(&path) {
            // Not a checkout, so there is nothing for git to report — but a
            // non-git build output (or a half-materialised sibling) can still
            // be mid-build, so the activity check runs before it is skipped.
            GitPresence::Absent => {
                if worktree_is_building(&path, window) {
                    return Some((path, SiblingBusy::Building));
                }
                continue;
            }
            GitPresence::Undetermined => return Some((path, SiblingBusy::Unreadable)),
            GitPresence::Present => {}
        }
        match super::dirty::probe_reclaim_dirty(
            &path,
            dirty_timeout,
            "worktree_reclaim: allocation sibling git status --porcelain",
        ) {
            DirtyVerdict::Clean => {}
            DirtyVerdict::Dirty => return Some((path, SiblingBusy::Dirty)),
            DirtyVerdict::Unknown => return Some((path, SiblingBusy::Unreadable)),
        }
        if worktree_is_building(&path, window) {
            return Some((path, SiblingBusy::Building));
        }
    }
    None
}

/// The one log line every removal path emits when [`busy_allocation_sibling`]
/// holds a remove back.
///
/// `unreadable` logs at WARN: a sibling that can never be read holds its whole
/// allocation back indefinitely, and that should be visible, not routine.
pub(super) fn log_busy_sibling_skip(worktree: &Path, sibling: &Path, busy: SiblingBusy) {
    let (w, s, b) = (worktree.display(), sibling.display(), busy.as_str());
    if busy == SiblingBusy::Unreadable {
        warn!("worktree_reclaim: {w} — skipping remove: allocation sibling {s} is {b}");
    } else {
        info!("worktree_reclaim: {w} — skipping remove: allocation sibling {s} is {b}");
    }
}

/// Execute all instructions in one pull.
fn execute_pull(pull: &ReclaimPull) {
    if pull.instructions.is_empty() {
        // INFO, not DEBUG, deliberately: this is the executor's per-tick heartbeat.
        // Every other `worktree_reclaim:` line is downstream of a NON-EMPTY
        // instruction list, so at the default INFO level an idle tick used to emit
        // nothing at all -- and "the executor ran and coord sent no work" (the
        // census-starvation incident) was indistinguishable in the log from "the
        // executor never ran". One line per interval (default 300 s, ~288/day)
        // makes the former directly witnessable. Named follow-up of
        // qontinui-claude-config#859 (/cleanup-steward SS4a-1, control (ii)).
        info!("worktree_reclaim: no instructions");
        return;
    }
    info!(
        "worktree_reclaim: {} instruction(s), remove_armed={}",
        pull.instructions.len(),
        pull.remove_armed
    );
    let window = Duration::from_secs(activity_window_secs());
    for instr in &pull.instructions {
        let wt = PathBuf::from(&instr.worktree_path);

        // Absent-root probe — once per instruction, at dispatch time. A
        // worktree deleted out-of-band (operator cleanup, another machine)
        // leaves coord serving stale instructions until the next census
        // tick; executing one would re-create the root as an empty husk.
        let root_exists = wt.exists();
        if !root_exists {
            warn!(
                "worktree_reclaim: skipping {} — absent on disk (stale instruction; \
                 next census is the ack)",
                instr.worktree_path
            );
        }

        // Whether THIS instruction's action is armed (would actually do
        // something destructive/mutating this tick). Skip the execution-time
        // guards entirely for an unarmed (advisory) instruction so the
        // "would do X" Skip still logs.
        let armed = match &instr.action {
            ReclaimAction::Remove => pull.remove_armed,
            ReclaimAction::Unknown(_) => false,
        };

        // G6 — evaluated for EVERY instruction, armed or not. Unarmed
        // ("shadow mode") logs the would-skip so the census-carried
        // `building` fact + these lines give the Q1 graduation its
        // prove-out data while arming is still OFF; armed skips for real.
        let building = worktree_is_building(&wt, window);
        if building && !armed {
            info!(
                "worktree_reclaim: {} building — WOULD skip (reason=building, shadow/unarmed)",
                instr.worktree_path
            );
            // fall through: the unarmed plan still logs its advisory
            // "would do X" Skip step below.
        }

        if armed {
            // G6 — never act on a worktree that is currently building.
            if building {
                info!(
                    "worktree_reclaim: {} building — skipping (reason=building)",
                    instr.worktree_path
                );
                continue;
            }

            // Execution-time re-check: even if coord said clean, refuse a
            // worktree that's dirty right now (only relevant for Remove).
            if instr.action == ReclaimAction::Remove && worktree_is_dirty(&wt) {
                warn!(
                    "worktree_reclaim: {} dirty at execution time — skipping remove (INV defense)",
                    instr.worktree_path
                );
                continue;
            }

            // Incarnation guard — the directory here must be the one the
            // census judged, not one re-created at the same path since.
            if instr.action == ReclaimAction::Remove
                && root_exists
                && check_instruction_incarnation(&wt, instr).is_err()
            {
                continue;
            }

            // The allocation's OTHER checkouts — a remove waits until every
            // sibling under the same agent dir is clean, readable and idle.
            if instr.action == ReclaimAction::Remove && root_exists {
                if let Some((sibling, busy)) = busy_allocation_sibling(&wt) {
                    log_busy_sibling_skip(&wt, &sibling, busy);
                    continue;
                }
            }
        }

        let canonical = super::canonical_paths::default_canonical_path(&instr.repo).ok();
        let steps = plan_reclaim(instr, pull.remove_armed, root_exists);
        let removed = execute_steps(&instr.worktree_path, &steps).is_ok()
            && steps
                .iter()
                .any(|s| matches!(s, ReclaimStep::RemoveWorktree(_)));
        // Phase 3 registration hygiene: after a SUCCESSFUL removal, prune
        // the parent repo's `.git/worktrees/` registration. Best-effort —
        // a prune failure warns inside `prune_parent_repo`, never fails
        // the removal result.
        if removed {
            if let Some(c) = canonical.as_deref() {
                prune_parent_repo(c);
            } else {
                debug!(
                    "worktree_reclaim: removed {} but no canonical path for repo {} — \
                     registration prune deferred to the daily pass",
                    instr.worktree_path, instr.repo
                );
            }
        }
    }
}

/// Execute an ordered [`ReclaimStep`] plan, honoring the INV-W4 abort rule:
/// a FAILED `UnlinkJunction` stops the plan immediately, because the
/// remaining `RemoveWorktree` would then recurse through a still-live
/// reparse point and gut the canonical tree. Any other step failure is
/// logged and the plan continues (each step is idempotent, so a retry —
/// the next poll tick, or the operator pressing the button again — is
/// safe).
///
/// Returns `Ok(())` when every step succeeded, `Err(msg)` describing the
/// first failure otherwise. Shared by the background poller
/// ([`execute_pull`]) and the on-demand endpoint
/// ([`super::on_demand::reclaim_now`]) so there is exactly ONE place a
/// worktree removal can be carried out.
pub(super) fn execute_steps(worktree_path: &str, steps: &[ReclaimStep]) -> Result<(), String> {
    let mut first_err: Option<String> = None;
    for step in steps {
        if let Err(e) = execute_step(step) {
            warn!("worktree_reclaim: step {step:?} failed: {e}");
            if first_err.is_none() {
                first_err = Some(e);
            }
            if matches!(step, ReclaimStep::UnlinkJunction(_)) {
                warn!(
                    "worktree_reclaim: aborting remaining steps for {worktree_path} — a junction \
                     unlink failed, recursive removal would be unsafe (INV-W4)"
                );
                break;
            }
        }
    }
    match first_err {
        Some(e) => Err(e),
        None => Ok(()),
    }
}

// ---------------------------------------------------------------------------
// Phase 3 — registration hygiene (`git worktree prune`).
//
// `git worktree remove` prunes its own registration, but the `remove_dir_all`
// fallback and every out-of-band deletion (operator cleanup, another machine,
// the Phase 4 backstop below) leave a stale entry in the parent repo's
// `.git/worktrees/` forever — 1,064 had piled up in qontinui-coord by
// 2026-07-19 because nothing ever ran `git worktree prune`. Two surfaces fix
// that: a best-effort prune after every successful reclaim removal, and a
// low-frequency (daily) prune pass over every canonical checkout.
//
// Prune is registration-only: `git worktree prune` deletes ONLY
// `.git/worktrees/<id>` entries whose worktree dir is gone — it never
// creates or deletes a working directory, so it can never resurrect a husk
// (the husk-guard invariant: reclaim never creates filesystem paths).
// ---------------------------------------------------------------------------

/// Parse a seconds value from a raw env string; `None` / unparseable →
/// `default`. Pure (env reading lifted to callers) so tests never mutate
/// the process-global environment.
fn parse_secs_env(raw: Option<&str>, default: u64) -> u64 {
    raw.and_then(|s| s.trim().parse().ok()).unwrap_or(default)
}

/// Cadence of the daily local prune + backstop maintenance pass.
fn prune_interval_secs() -> u64 {
    parse_secs_env(
        std::env::var("QONTINUI_WORKTREE_PRUNE_INTERVAL_SECS")
            .ok()
            .as_deref(),
        DEFAULT_PRUNE_INTERVAL_SECS,
    )
}

/// Age ceiling for the Phase 4 backstop sweep.
fn backstop_max_age_secs() -> u64 {
    parse_secs_env(
        std::env::var("QONTINUI_WORKTREE_BACKSTOP_MAX_AGE_SECS")
            .ok()
            .as_deref(),
        DEFAULT_BACKSTOP_MAX_AGE_SECS,
    )
}

/// Age floor for the empty-session-dir sweep.
fn empty_session_min_age_secs() -> u64 {
    parse_secs_env(
        std::env::var("QONTINUI_WORKTREE_EMPTY_SESSION_MIN_AGE_SECS")
            .ok()
            .as_deref(),
        DEFAULT_EMPTY_SESSION_MIN_AGE_SECS,
    )
}

/// Prune session dirs that are ALREADY empty when the maintenance pass runs.
///
/// [`prune_empty_session_parent`] closes the husk trap going FORWARD, but only
/// for a dir *this process* just emptied. Two husk classes it cannot reach:
///
///  1. **Pre-existing** — emptied by a build older than that prune, or while
///     the runner was down. Their `<repo>` child is already gone, so
///     `remove_worktree` will never run for them again and the forward-only
///     prune can never see them. 10 such husks were on the operator's box
///     2026-08-03 against 20 populated dirs.
///  2. **Allocated, never populated** — [`super::allocate_and_materialize_with_claim`] creates
///     `<session-uuid>/` *before* the parent-commit fetch and `git worktree add`,
///     so a failure in either leaves the empty parent behind. 494 of these
///     were measured 2026-07-27 against a 6,666-dir root; no removal path is
///     ever invoked for them at all.
///
/// Both classes had exactly one sweeper — [`backstop_sweep`]'s hygiene step —
/// and that sweep returns early whenever coord has ever been live, which, now
/// that reclaim is armed in production, is always. So the husk backlog was
/// permanent in the steady state the fleet actually runs in. This pass runs
/// UNCONDITIONALLY instead.
///
/// Unconditional is safe here because, unlike the backstop, this destroys
/// nothing: `remove_dir` is non-recursive, so a dir holding ANY entry — a live
/// worktree, a half-finished checkout, a stray file — fails harmlessly and is
/// left alone. That also makes it inherently race-safe against a concurrent
/// allocation rather than race-checked. No dirty guard is needed for the same
/// reason: an empty dir has no work to lose. Two guards remain:
///
///  1. **UUID-named only** ([`is_session_uuid_dir`]) — the shared scope test.
///  2. **An age floor** — allocation creates the parent and only then runs a
///     network fetch, so a legitimately empty session dir exists for as long
///     as that fetch takes. An unreadable mtime is never old enough
///     (conservative, matching [`dir_age_secs`]'s contract).
fn prune_empty_session_dirs() {
    let Some(root) = session_worktree_root() else {
        debug!("worktree_husk_prune: no session-worktree root resolved — skipping");
        return;
    };
    let pruned = prune_empty_session_dirs_in(&root, empty_session_min_age_secs());
    if pruned > 0 {
        info!(
            "worktree_husk_prune: pruned {pruned} empty session dir(s) under {}",
            root.display()
        );
    }
}

/// Pure-ish core of [`prune_empty_session_dirs`]: `root` and the age floor are
/// resolved by the caller so tests can drive a tempdir without mutating the
/// process-global environment (which would be flaky under parallel tests —
/// the same split [`super::canonical_paths`] uses). Returns the count pruned.
fn prune_empty_session_dirs_in(root: &Path, min_age_secs: u64) -> usize {
    let entries = match std::fs::read_dir(root) {
        Ok(r) => r,
        Err(_) => return 0, // root absent → nothing leaked
    };
    let mut pruned = 0usize;
    for entry in entries.flatten() {
        let dir = entry.path();
        if !dir.is_dir() || !is_session_uuid_dir(&dir) {
            continue;
        }
        // Unmeasurable age is never old enough.
        let Some(age) = dir_age_secs(&dir) else {
            continue;
        };
        if age < min_age_secs {
            continue;
        }
        // Non-recursive: succeeds ONLY if the dir is genuinely empty, so a
        // populated session is never touched.
        match std::fs::remove_dir(&dir) {
            Ok(()) => {
                debug!(
                    "worktree_husk_prune: pruned empty session dir {}",
                    dir.display()
                );
                pruned += 1;
            }
            Err(e) => debug!(
                "worktree_husk_prune: {} not pruned ({e}) — expected when populated",
                dir.display()
            ),
        }
    }
    pruned
}

/// The exact git argv (after the `git` binary) for a registration prune of
/// `repo_root`. Pure — unit tests pin the invocation shape.
fn prune_command_args(repo_root: &Path) -> Vec<String> {
    vec![
        "-C".to_string(),
        repo_root.to_string_lossy().to_string(),
        "worktree".to_string(),
        "prune".to_string(),
    ]
}

/// Best-effort `git worktree prune` in a parent repo's canonical checkout.
/// NEVER fails the caller: a missing dir / non-repo / git failure logs a
/// warning and returns. Creates nothing, deletes no working directory —
/// registration metadata only.
pub(super) fn prune_parent_repo(repo_root: &Path) {
    if !repo_root.is_dir() {
        debug!(
            "worktree_reclaim: prune skipped — {} is not a directory",
            repo_root.display()
        );
        return;
    }
    let args = prune_command_args(repo_root);
    let mut cmd = crate::process_helpers::no_window("git");
    cmd.args(&args);
    match run_probe(
        cmd,
        RECLAIM_CMD_TIMEOUT,
        "worktree_reclaim: git worktree prune",
    ) {
        ProbeOutcome::Captured(_) => {
            debug!(
                "worktree_reclaim: git worktree prune ok in {}",
                repo_root.display()
            );
        }
        // One arm for all three failure modes (non-zero exit, spawn error,
        // timeout) — `run_probe` already WARNed the details, and prune is
        // best-effort either way.
        ProbeOutcome::Degraded(reason) => {
            warn!(
                "worktree_reclaim: git worktree prune in {} failed: {reason:?}",
                repo_root.display(),
            );
        }
    }
}

/// Enumerate every canonical repo checkout under the workspace root —
/// reuses the census's discovery contract exactly (`qontinui_root()` for the
/// root, [`super::census::is_canonical_repo_root`] for the repo-root test) so
/// there is no second repo-discovery notion to drift from.
fn enumerate_canonical_checkouts() -> Vec<PathBuf> {
    let Some(root) = super::census::qontinui_root() else {
        return Vec::new();
    };
    let mut out = Vec::new();
    if let Ok(entries) = std::fs::read_dir(&root) {
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() && super::census::is_canonical_repo_root(&path) {
                out.push(path);
            }
        }
    }
    out
}

/// The daily prune pass: `git worktree prune` in every canonical checkout.
/// Covers registrations orphaned by manual deletions that never went
/// through [`remove_worktree`].
fn prune_all_canonical_checkouts() {
    let repos = enumerate_canonical_checkouts();
    if repos.is_empty() {
        debug!("worktree_reclaim: prune pass — no canonical checkouts resolved");
        return;
    }
    info!(
        "worktree_reclaim: daily prune pass over {} canonical checkout(s)",
        repos.len()
    );
    for repo in repos {
        prune_parent_repo(&repo);
    }
}

// ---------------------------------------------------------------------------
// Phase 4 — coord-absent local backstop sweep (LAST RESORT).
//
// 2,873 leaked session-worktree dirs (~60 GB) filled the disk on 2026-07-19:
// coord's reclaim was unarmed + blind to the `<root>/<session-uuid>/<repo>`
// path shape, the leaked dirs had no coord ledger rows, and the coord census
// has a 24 h retention — so nothing anywhere would EVER delete them. This
// sweep is the machine-local defense-in-depth for exactly that state: it
// deletes a session-worktree dir only when BOTH
//   (a) its mtime age exceeds a generous ceiling (default 14 days), AND
//   (b) coord has been unreachable for this poller's ENTIRE session (a
//       monotonic boolean that flips permanently to "coord was live" on the
//       first answered-and-parsed pull, whatever its arming flags say — see
//       the module doc).
// (b) guarantees the backstop can never race a coord-issued instruction:
// the moment coord's lifecycle is live, the backstop is suppressed for the
// rest of the process lifetime. Dirty trees are never touched, and deletion
// goes through the same INV-W4 plan machinery (junction-unlink-first via
// [`execute_steps`]) as coord-issued removals.
// ---------------------------------------------------------------------------

/// Pure eligibility for one backstop deletion. `true` only when the dir's
/// age STRICTLY exceeds the ceiling, coord was never seen live this
/// session, and the tree is clean. This is the function the unit tests pin.
pub(super) fn backstop_eligible(
    age_secs: u64,
    ceiling_secs: u64,
    coord_ever_live: bool,
    is_dirty: bool,
) -> bool {
    !coord_ever_live && !is_dirty && age_secs > ceiling_secs
}

/// Tri-state dirtiness verdict for the backstop.
///
/// Historically this was the STRICTER of the two paths, because
/// [`worktree_is_dirty`] mapped every failure to "not dirty". It no longer is:
/// both now run on [`super::dirty::probe_reclaim_dirty`], so a degraded probe
/// refuses a delete on the coord-instructed path too. This enum remains
/// because the backstop's caller wants to LOG the three cases apart.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BackstopDirty {
    /// `git status --porcelain` succeeded and reported no real work (empty,
    /// or only the runner's own untracked scaffolding — see
    /// [`super::dirty`]), OR the dir has no `.git` at all (plain leaked dir —
    /// nothing to be dirty).
    Clean,
    /// `git status --porcelain` succeeded and reported real work — WIP, never
    /// delete.
    Dirty,
    /// A `.git` file/dir is present but `git status` failed (corrupt or
    /// unreadable repo) — we can't prove it's clean, so skip and log.
    CorruptSkip,
}

/// Execution-time dirtiness check for one backstop candidate.
///
/// Now expressed on the SHARED tri-state probe
/// ([`super::dirty::probe_reclaim_dirty`]) rather than its own copy of the
/// match arms, so this path and [`worktree_is_dirty`] cannot drift: the
/// reclaim-scoped predicate, the `.git`-absent carve-out and the
/// "degrade is never clean" rule are decided in exactly one place.
fn backstop_dirty_verdict(path: &Path) -> BackstopDirty {
    match super::dirty::probe_reclaim_dirty(
        path,
        RECLAIM_CMD_TIMEOUT,
        "worktree_reclaim: backstop git status",
    ) {
        super::dirty::DirtyVerdict::Clean => BackstopDirty::Clean,
        super::dirty::DirtyVerdict::Dirty => BackstopDirty::Dirty,
        // A `.git` is present but the probe did not answer (timeout, spawn
        // failure, corrupt repo) — we cannot prove it is clean, so skip.
        super::dirty::DirtyVerdict::Unknown => BackstopDirty::CorruptSkip,
    }
}

/// mtime age of `path` in whole seconds. `None` when the metadata / mtime
/// is unreadable or the mtime is in the future (clock skew) — callers skip
/// (conservative: an unmeasurable age is never "old enough").
fn dir_age_secs(path: &Path) -> Option<u64> {
    let mtime = std::fs::metadata(path).ok()?.modified().ok()?;
    mtime.elapsed().ok().map(|d| d.as_secs())
}

/// The session-worktree root (`<workspace-parent>/qontinui-worktrees`, or
/// the env override) under which `<session-uuid>/<repo>` dirs materialize.
/// Resolved through [`super::canonical_paths::agent_worktree_root`] so the
/// sweep honors the same `QONTINUI_WORKTREE_ROOT` / `COORD_WORKTREE_ROOT`
/// override as materialization; only the canonical's PARENT feeds the
/// default, so any direct child of the workspace root anchors it.
fn session_worktree_root() -> Option<PathBuf> {
    let root = super::census::qontinui_root()?;
    Some(super::canonical_paths::agent_worktree_root(
        &root.join("qontinui-runner"),
    ))
}

/// One backstop sweep over `<session_root>/<session-uuid>/<repo>` dirs.
/// `coord_ever_live` is the poller's monotonic liveness boolean — `true`
/// suppresses the entire sweep (last-resort contract). Best-effort: every
/// failure logs and moves on; the sweep never propagates an error.
fn backstop_sweep(coord_ever_live: bool) {
    if coord_ever_live {
        debug!("worktree_backstop: coord seen live this session — sweep suppressed");
        return;
    }
    let ceiling = backstop_max_age_secs();
    let Some(root) = session_worktree_root() else {
        debug!("worktree_backstop: no session-worktree root resolved — skipping");
        return;
    };
    let sessions = match std::fs::read_dir(&root) {
        Ok(r) => r,
        Err(_) => return, // root absent → nothing leaked
    };
    for session in sessions.flatten() {
        let session_dir = session.path();
        if !session_dir.is_dir() {
            continue;
        }
        // Only session-UUID dirs are governed — anything else under the
        // root (operator scratch, unrelated tooling) is out of scope.
        if !is_session_uuid_dir(&session_dir) {
            debug!(
                "worktree_backstop: {} is not a session-uuid dir — out of scope",
                session_dir.display()
            );
            continue;
        }
        let repos = match std::fs::read_dir(&session_dir) {
            Ok(r) => r,
            Err(_) => continue,
        };
        for repo_entry in repos.flatten() {
            let repo_dir = repo_entry.path();
            if !repo_dir.is_dir() {
                continue;
            }
            backstop_consider_one(&repo_dir, ceiling, coord_ever_live);
        }
        // Hygiene: a session dir left empty by the sweep (or by earlier
        // partial cleanup) is removed non-recursively — fails harmlessly
        // when anything remains inside.
        let _ = std::fs::remove_dir(&session_dir);
    }
}

/// Evaluate + (maybe) delete ONE session-worktree repo dir. Split out of
/// [`backstop_sweep`] so the per-dir guard ordering reads linearly.
fn backstop_consider_one(repo_dir: &Path, ceiling: u64, coord_ever_live: bool) {
    // Age first — unmeasurable age is never old enough.
    let Some(age) = dir_age_secs(repo_dir) else {
        debug!(
            "worktree_backstop: {} mtime unreadable — skipping",
            repo_dir.display()
        );
        return;
    };
    // Dirtiness (WIP is sacred; corrupt-but-present .git is skipped).
    let dirty = match backstop_dirty_verdict(repo_dir) {
        BackstopDirty::Clean => false,
        BackstopDirty::Dirty => true,
        BackstopDirty::CorruptSkip => {
            warn!(
                "worktree_backstop: {} has a .git but `git status` failed (corrupt?) — skipping",
                repo_dir.display()
            );
            return;
        }
    };
    if !backstop_eligible(age, ceiling, coord_ever_live, dirty) {
        return;
    }
    // G6 — never touch a tree that is currently building (belt-and-braces:
    // a >14-day-old mtime makes this near-impossible, but the probe is
    // cheap and the reclaim executor's contract is uniform).
    if probe_building(repo_dir) {
        info!(
            "worktree_backstop: {} building — skipping this pass",
            repo_dir.display()
        );
        return;
    }
    // Never remove one checkout of an allocation while another is busy.
    if let Some((sibling, busy)) = busy_allocation_sibling(repo_dir) {
        log_busy_sibling_skip(repo_dir, &sibling, busy);
        return;
    }
    // Incarnation guard, DELIBERATELY compare-nothing here: this age-ceiling
    // path acts on no coord/census judgement of a specific directory, so there
    // is no echoed incarnation to compare (compat fail-open, like an older
    // coord that echoes nothing). Only `execute_pull` (coord's echoed fields)
    // and on-demand (the cached census row) perform a real comparison. The
    // call keeps all three removal paths on the one shared guard.
    if check_incarnation(repo_dir, None, None).is_err() {
        return;
    }
    // INV-W4: unlink every top-level junction (plus the Tauri-layout
    // `src-tauri/target`) BEFORE the recursive removal, via the same step
    // machinery as coord-issued removals ([`execute_steps`] aborts the plan
    // on a failed unlink so the removal can never recurse through a live
    // reparse point).
    let mut steps: Vec<ReclaimStep> = Vec::new();
    if let Ok(entries) = std::fs::read_dir(repo_dir) {
        for entry in entries.flatten() {
            let p = entry.path();
            if is_junction(&p) {
                steps.push(ReclaimStep::UnlinkJunction(p));
            }
        }
    }
    let st_target = repo_dir.join("src-tauri").join("target");
    if is_junction(&st_target) {
        steps.push(ReclaimStep::UnlinkJunction(st_target));
    }
    steps.push(ReclaimStep::RemoveWorktree(repo_dir.to_path_buf()));

    let wt_str = repo_dir.to_string_lossy().to_string();
    match execute_steps(&wt_str, &steps) {
        Ok(()) => {
            warn!(
                "worktree_backstop: DELETED {} (age={}d > ceiling {}d; coord never answered \
                 for entire poller session — last-resort local backstop)",
                repo_dir.display(),
                age / 86_400,
                ceiling / 86_400
            );
            // Phase 3 hygiene: prune the parent repo's registration.
            if let Some(repo_name) = repo_dir.file_name().and_then(|n| n.to_str()) {
                if let Ok(canonical) = super::canonical_paths::default_canonical_path(repo_name) {
                    prune_parent_repo(&canonical);
                }
            }
        }
        Err(e) => {
            warn!(
                "worktree_backstop: failed to delete {}: {e}",
                repo_dir.display()
            );
        }
    }
}

// ---------------------------------------------------------------------------
// Pull + tick + spawn (mirrors census.rs identity/base resolution).
// ---------------------------------------------------------------------------

/// Fetch this device's pending reclaim decision from coord.
///
/// `Ok(None)` = cleanly not applicable (no `device_id` in
/// `~/.qontinui/machine.json`, or no coord base configured) — the caller
/// skips without treating it as an error. `Err` = a real transport / non-2xx
/// failure.
///
/// This is coord's DECISION surface and the single source of reap
/// eligibility for BOTH triggers: the background poller ([`tick_once`]) and
/// the on-demand endpoint ([`super::on_demand`]). Note the instruction list
/// is computed by coord's G1–G5 gate **regardless of arming** — the
/// `remove_armed` boolean only tells the *silent background* path whether it
/// may act. The consented on-demand path reads
/// the same cleared set without needing the silent path armed.
///
/// `timeout` bounds the whole request; `taker` labels the pull when it is
/// recorded as the last-good one ([`accept_pull`]), which every 2xx is. The
/// returned time is the `taken_at` that record carries, so a caller labels
/// the pull with the same timestamp the store holds.
pub(super) async fn fetch_pull(
    timeout: Duration,
    taker: PullTaker,
) -> Result<Option<(Uuid, ReclaimPull, chrono::DateTime<chrono::Utc>)>, String> {
    let device_id = match super::census::load_device_id_pub() {
        Some(id) => id,
        None => {
            debug!("worktree_reclaim: no device_id — skipping");
            return Ok(None);
        }
    };
    let base = match qontinui_runner_lib::profiles::connected_coord_base() {
        Some(b) => b,
        None => {
            debug!("worktree_reclaim: no coord_url configured — skipping");
            return Ok(None);
        }
    };

    let url = format!(
        "{}/coord/worktree-reclaim/{}",
        base.trim_end_matches('/'),
        device_id
    );
    let client = qontinui_runner_lib::outbound_net::client_builder()
        .timeout(timeout)
        .build()
        .map_err(|e| format!("build reclaim http client: {}", error_chain(&e)))?;
    let resp = crate::coord_http::coord_get(&client, &url)
        .send()
        .await
        .map_err(|e| format!("GET {url}: {}", error_chain(&e)))?;
    let status = resp.status();
    if !status.is_success() {
        let body = resp.text().await.unwrap_or_default();
        let excerpt: String = body.chars().take(200).collect();
        return Err(format!("coord returned {status} for GET {url}: {excerpt}"));
    }
    let pull: ReclaimPull = resp
        .json()
        .await
        .map_err(|e| format!("decode reclaim pull: {e}"))?;
    Ok(Some(accept_pull(
        device_id,
        &base,
        pull,
        taker,
        chrono::Utc::now(),
    )))
}

/// The FULL-source-chain renderer, now shared rather than private here.
///
/// Between 2026-07-28 and 2026-08-01 this poller failed 100 % of its pulls for
/// five days and emitted ~140 identical WARN lines per day, every one of them
/// cause-free — the box reached coord fine over the same URL throughout, and
/// the on-demand path calling the same function succeeded the whole time. The
/// outage was undiagnosable from the logs by construction, because `reqwest`'s
/// `Display` names a symptom and no cause.
///
/// The fix was cloned into three modules before it was promoted; see
/// [`crate::util::error_chain`] for the whole history.
use crate::util::error_chain::error_chain;

/// What one reclaim cycle actually did.
///
/// This used to be a bare `bool` meaning "live and armed", which made a SUCCESSFUL
/// pull with arming off (the default posture) indistinguishable from "no
/// device_id configured — did nothing". Any health signal built on that bool
/// would report a perfectly healthy unarmed poller as never having succeeded.
/// The two cases are different facts, so they get different variants.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TickOutcome {
    /// No device_id / no coord_url — nothing was attempted. Not a success and
    /// not a failure.
    Skipped,
    /// coord answered and the body parsed. This alone — never an arming flag
    /// — flips the poller's monotonic `coord_ever_live` and permanently
    /// suppresses the Phase 4 backstop (see the module doc for why).
    Pulled,
}

/// The poller's monotonic coord-liveness latch: once any tick is
/// [`TickOutcome::Pulled`], coord stays live for the rest of the process.
fn latch_coord_live(coord_ever_live: bool, outcome: &TickOutcome) -> bool {
    coord_ever_live || matches!(outcome, TickOutcome::Pulled)
}

/// One reclaim cycle: pull + execute. `Err` only on a transport / non-2xx
/// failure.
pub async fn tick_once() -> Result<TickOutcome, String> {
    // The longer poller timeout: nobody waits on this pull, and the survey
    // answers from it ([`last_good_pull`]) while coord is too slow for 15 s.
    let Some((_device_id, pull, _taken_at)) =
        fetch_pull(poller_pull_timeout(), PullTaker::Poller).await?
    else {
        return Ok(TickOutcome::Skipped);
    };
    // execute_pull runs synchronous git/cmd subprocesses and filesystem
    // removals — potentially long (junction unlinks + worktree deletes).
    // Run it on the blocking pool so the shared fleet-publishers runtime's
    // async worker isn't pinned for the duration (the starvation class
    // PR #391 isolated the heartbeat from).
    spawn_blocking_tracked(move || execute_pull(&pull))
        .await
        .map_err(|e| format!("reclaim execution panicked: {e}"))?;
    Ok(TickOutcome::Pulled)
}

/// Spawn the periodic reclaim poller. Interval from
/// `QONTINUI_WORKTREE_RECLAIM_INTERVAL_SECS` (default 300s, floored 30s).
/// `MissedTickBehavior::Skip` + warn-and-retry, like
/// [`super::census::spawn_census`].
///
/// Census-before-reclaim boot ordering (R3, the stale-census husk-guard):
/// the FIRST pull of each boot waits for the census publisher to land ≥1
/// successful POST, so coord decides from this boot's disk truth rather
/// than the previous boot's last census (the window where a worktree
/// deleted while the runner was down draws husk-creating instructions).
/// Bounded by one reclaim interval so a census-disabled config never
/// deadlocks the poller.
pub fn spawn_reclaim() {
    let secs: u64 = std::env::var("QONTINUI_WORKTREE_RECLAIM_INTERVAL_SECS")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(DEFAULT_RECLAIM_INTERVAL_SECS)
        .max(30);

    info!(
        "worktree_reclaim: starting periodic reclaim poller, interval={}s",
        secs
    );

    tokio::spawn(async move {
        if super::census::wait_first_census_posted(Duration::from_secs(secs)).await {
            debug!("worktree_reclaim: census posted this boot — reclaim pulls may begin");
        } else {
            warn!(
                "worktree_reclaim: no census POST within {secs}s — proceeding without the \
                 boot-ordering gate (census disabled or slow; coord's staleness degrade is \
                 the backstop)"
            );
        }
        let mut tick = tokio::time::interval(Duration::from_secs(secs));
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

        // Phase 4: monotonic coord-liveness. Flips to `true` on the FIRST
        // answered pull (arming flags are irrelevant), and never back — from
        // that moment the local backstop sweep is suppressed for the rest
        // of the process lifetime (coord's lifecycle owns reclaim).
        let mut coord_ever_live = false;
        // Phase 3/4: the daily maintenance pass (registration prune +
        // backstop sweep). The FIRST pass is deliberately deferred one full
        // interval after boot: a runner that boots during a coord outage
        // must not mass-delete on its first tick, and with a 14-day ceiling
        // a one-day deferral is immaterial.
        let mut last_maintenance = Instant::now();
        loop {
            tick.tick().await;
            match tick_once().await {
                Ok(outcome @ TickOutcome::Pulled) => {
                    // coord answered: a success for health purposes whether or
                    // not anything was armed.
                    note_poll_success();
                    if !coord_ever_live {
                        info!(
                            "worktree_reclaim: coord live — local backstop permanently \
                             suppressed for this poller session"
                        );
                    }
                    coord_ever_live = latch_coord_live(coord_ever_live, &outcome);
                }
                // Nothing attempted (unconfigured). Not a success — it must not
                // reset a failure streak — and not a failure either.
                Ok(TickOutcome::Skipped) => {}
                Err(e) => note_poll_failure(&e),
            }

            let interval = Duration::from_secs(prune_interval_secs());
            if last_maintenance.elapsed() >= interval {
                last_maintenance = Instant::now();
                let ever_live = coord_ever_live;
                // Blocking pool: the pass runs git subprocesses + dir walks.
                if let Err(e) = spawn_blocking_tracked(move || {
                    prune_all_canonical_checkouts();
                    // Unconditional (unlike the backstop below): removing an
                    // ALREADY-empty dir destroys nothing, and the backstop —
                    // the only other sweeper — is suppressed whenever coord
                    // has answered a pull, i.e. always in the steady state.
                    prune_empty_session_dirs();
                    backstop_sweep(ever_live);
                })
                .await
                {
                    warn!("worktree_reclaim: maintenance pass panicked: {e}");
                }
            }
        }
    });
}

// ---------------------------------------------------------------------------
// Tests — the INV-W4 ordering is the load-bearing assertion.
// ---------------------------------------------------------------------------

#[cfg(test)]
pub(in crate::agent_worktree) mod tests {
    use super::*;

    /// The health signal must separate "idle" from "dead". This is the single
    /// test that touches the poller-health statics; keep it that way, they are
    /// process-global.
    #[test]
    fn poller_health_distinguishes_dead_from_healthy() {
        // Fresh process state: never succeeded, no failures.
        let h = poller_health();
        assert_eq!(h.consecutive_failures, 0);
        assert_eq!(h.last_success_unix, None);

        for _ in 0..RECLAIM_FAILURE_ESCALATION_STREAK {
            note_poll_failure("GET https://coord…: error sending request: os error 10054");
        }
        let h = poller_health();
        assert_eq!(h.consecutive_failures, RECLAIM_FAILURE_ESCALATION_STREAK);
        assert!(
            h.last_error.as_deref().is_some_and(|e| e.contains("10054")),
            "the cause chain must survive into the health signal"
        );
        // Still zero successes — the state the 5-day outage was actually in,
        // and the one `coord_reachable: true` could not express.
        assert_eq!(h.last_success_unix, None);

        note_poll_success();
        let h = poller_health();
        assert_eq!(h.consecutive_failures, 0, "a success clears the streak");
        assert!(h.last_success_unix.is_some());
        assert_eq!(h.last_error, None);
    }

    /// `reqwest`'s Display names a symptom; the cause lives in `source()`.
    #[test]
    fn error_chain_includes_causes() {
        #[derive(Debug)]
        struct Inner;
        impl std::fmt::Display for Inner {
            fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                write!(f, "os error 10054")
            }
        }
        impl std::error::Error for Inner {}

        #[derive(Debug)]
        struct Outer(Inner);
        impl std::fmt::Display for Outer {
            fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                write!(f, "error sending request for url")
            }
        }
        impl std::error::Error for Outer {
            fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
                Some(&self.0)
            }
        }

        let rendered = error_chain(&Outer(Inner));
        assert_eq!(rendered, "error sending request for url: os error 10054");
    }

    /// INV-W5. A dir whose `.git` is a DIRECTORY is a real clone: refuse, and
    /// prove the tree is still on disk afterwards. `git worktree remove` fails
    /// on a repo root, and before this guard the unconditional `remove_dir_all`
    /// fallback deleted the whole clone.
    #[test]
    fn remove_worktree_refuses_a_real_clone() {
        let dir = tempfile::tempdir().unwrap();
        let clone = dir.path().join("qontinui-coord-wt-prcreate-fix");
        std::fs::create_dir_all(clone.join(".git")).unwrap();
        std::fs::write(clone.join("src.rs"), b"work").unwrap();

        let err = remove_worktree(&clone).expect_err("a real clone must not be removable");
        assert!(err.contains("INV-W5"), "unexpected error: {err}");
        assert!(clone.join(".git").is_dir(), "object store must survive");
        assert!(clone.join("src.rs").exists(), "worktree files must survive");
    }

    /// The pre-fix predicate, reproduced verbatim so every case below can be
    /// shown to have gone the OTHER way under it. `true` here meant "a clone —
    /// refuse"; `false` meant "not a clone — fall through to `remove_dir_all`".
    fn legacy_is_dir_clone_root(path: &Path) -> bool {
        path.join(".git").is_dir()
    }

    /// INV-W5, the case the tri-state exists for. A REAL CLONE whose `.git` is
    /// a symlink to a gitdir that is gone (volume unmounted, store moved).
    ///
    /// NEUTER CHECK: `is_dir()` traverses, the target is absent, so it says
    /// `false` = "not a clone" = delete — and `remove_dir_all` then succeeds,
    /// because the *files* were always readable. The whole working tree goes.
    #[cfg(unix)]
    #[test]
    fn remove_worktree_refuses_a_dangling_git_symlink() {
        let dir = tempfile::tempdir().unwrap();
        let clone = dir.path().join("qontinui-coord");
        std::fs::create_dir_all(&clone).unwrap();
        std::os::unix::fs::symlink("/nonexistent/moved-gitdir", clone.join(".git")).unwrap();
        std::fs::write(clone.join("src.rs"), b"work").unwrap();

        assert!(
            !legacy_is_dir_clone_root(&clone),
            "pre-fix predicate said NOT-a-clone, i.e. it authorized the delete"
        );
        assert_eq!(
            super::super::census::probe_clone_rootness(&clone),
            CloneRootness::Undetermined
        );

        let err = remove_worktree(&clone).expect_err("an unmeasurable path must not be removed");
        assert!(err.contains("INV-W5"), "unexpected error: {err}");
        assert!(clone.join("src.rs").exists(), "worktree files must survive");
    }

    /// A `.git` symlink that resolves to a real object store is refused for the
    /// same reason: we do not traverse, so it is `Undetermined`, not
    /// `CloneRoot`. Outcome-identical to the old predicate here (which said
    /// "clone" and refused) — recorded so the change of REASON is deliberate
    /// rather than accidental.
    #[cfg(unix)]
    #[test]
    fn remove_worktree_refuses_a_git_symlink_to_a_live_object_store() {
        let dir = tempfile::tempdir().unwrap();
        let store = dir.path().join("elsewhere.git");
        std::fs::create_dir_all(&store).unwrap();
        let clone = dir.path().join("qontinui-coord");
        std::fs::create_dir_all(&clone).unwrap();
        std::os::unix::fs::symlink(&store, clone.join(".git")).unwrap();

        assert!(legacy_is_dir_clone_root(&clone));
        assert_eq!(
            super::super::census::probe_clone_rootness(&clone),
            CloneRootness::Undetermined
        );
        let err = remove_worktree(&clone).expect_err("refuse");
        assert!(err.contains("INV-W5"), "unexpected error: {err}");
        assert!(clone.exists());
    }

    /// The `.git` lookup fails with `EACCES` because the candidate directory
    /// itself is mode 000.
    ///
    /// NEUTER CHECK: `is_dir()` maps EACCES to `false` exactly as it maps
    /// ENOENT — indistinguishable — so the old guard fell through to
    /// `remove_dir_all` on a directory it had never managed to look inside.
    #[cfg(unix)]
    #[test]
    fn remove_worktree_refuses_an_unreadable_directory() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let wt = dir.path().join("qontinui-coord-wt-x");
        std::fs::create_dir_all(&wt).unwrap();
        std::fs::write(wt.join(".git"), "gitdir: /x/.git/worktrees/y").unwrap();
        std::fs::set_permissions(&wt, std::fs::Permissions::from_mode(0o000)).unwrap();

        let rootness = super::super::census::probe_clone_rootness(&wt);
        let legacy = legacy_is_dir_clone_root(&wt);
        let verdict = remove_worktree(&wt);
        // Restore BEFORE asserting so a failure still lets the tempdir clean up.
        std::fs::set_permissions(&wt, std::fs::Permissions::from_mode(0o755)).unwrap();

        if rootness != CloneRootness::Undetermined {
            // root / CAP_DAC_OVERRIDE ignores mode bits: nothing to assert.
            eprintln!("skipping: this process can read a mode-000 directory (root?)");
            return;
        }
        assert!(
            !legacy,
            "precondition: is_dir() maps EACCES to false, exactly like ENOENT"
        );
        let err = verdict.expect_err("an unreadable candidate must not be removed");
        assert!(err.contains("INV-W5"), "unexpected error: {err}");
        assert!(wt.exists(), "the tree must survive");
    }

    /// `ENOTDIR`: the candidate is a regular FILE, so `<path>/.git` cannot even
    /// be looked up.
    ///
    /// NEUTER CHECK: `is_dir()` folds ENOTDIR into `false` too, so the old
    /// guard passed it to `remove_dir_all` — which fails with a raw io error
    /// rather than the named invariant.
    #[test]
    fn remove_worktree_refuses_a_path_that_is_not_a_directory() {
        let dir = tempfile::tempdir().unwrap();
        let f = dir.path().join("qontinui-coord-wt-file");
        std::fs::write(&f, b"not a directory").unwrap();

        assert!(!legacy_is_dir_clone_root(&f));
        assert_eq!(
            super::super::census::probe_clone_rootness(&f),
            CloneRootness::Undetermined
        );
        let err = remove_worktree(&f).expect_err("refuse");
        assert!(err.contains("INV-W5"), "unexpected error: {err}");
        assert!(f.exists());
    }

    /// The guard must NOT become a blanket refusal. A directory MEASURED to
    /// have no `.git` at all is a plain dir, not a repository, and the backstop
    /// sweep's whole job is removing those.
    #[test]
    fn remove_worktree_still_removes_a_genuinely_non_clone_directory() {
        let dir = tempfile::tempdir().unwrap();
        let plain = dir.path().join("qontinui-coord-wt-husk");
        std::fs::create_dir_all(plain.join("nested")).unwrap();
        std::fs::write(plain.join("nested").join("a.txt"), b"junk").unwrap();

        assert_eq!(
            super::super::census::probe_clone_rootness(&plain),
            CloneRootness::NotCloneRoot
        );
        remove_worktree(&plain).expect("a plain directory is still removable");
        assert!(!plain.exists());
    }

    /// The guard must not block the case reclaim actually exists for: a linked
    /// worktree, whose `.git` is a FILE.
    #[test]
    fn remove_worktree_still_removes_a_linked_worktree() {
        let dir = tempfile::tempdir().unwrap();
        let wt = dir.path().join("qontinui-coord-wt-real");
        std::fs::create_dir_all(&wt).unwrap();
        std::fs::write(wt.join(".git"), "gitdir: /x/.git/worktrees/y").unwrap();

        // `git worktree remove` fails here (not a registered worktree); the
        // `remove_dir_all` fallback is what completes it — exactly the path
        // INV-W5 must leave intact.
        remove_worktree(&wt).expect("a linked worktree is still removable");
        assert!(!wt.exists());
    }

    /// Build `<root>/<session-uuid>/<repo>` with `.git` as a FILE (a linked
    /// worktree, the shape `remove_worktree` accepts).
    fn session_worktree(root: &Path, session: &str, repo: &str) -> PathBuf {
        let wt = root.join(session).join(repo);
        std::fs::create_dir_all(&wt).unwrap();
        std::fs::write(wt.join(".git"), "gitdir: /x/.git/worktrees/y").unwrap();
        wt
    }

    /// The husk regression: reclaiming the only repo under a session dir must
    /// leave NO empty `<session-uuid>` dir behind. Before this, husks grew one
    /// per successful reclaim (1,554 observed vs 28 populated, 2026-08-03).
    #[test]
    fn removing_the_last_repo_prunes_the_empty_session_dir() {
        let dir = tempfile::tempdir().unwrap();
        let session = "019fbb21-e55d-7ef2-bbc1-5c371871e41b";
        let wt = session_worktree(dir.path(), session, "qontinui-coord");

        remove_worktree(&wt).expect("removable");

        assert!(!wt.exists(), "repo dir removed");
        assert!(
            !dir.path().join(session).exists(),
            "empty session dir must be pruned, not left as a husk"
        );
    }

    /// Race safety: a sibling repo worktree under the same session must never
    /// be destroyed. `remove_dir` is non-recursive, so a non-empty parent
    /// simply fails and is left alone.
    #[test]
    fn session_dir_with_a_surviving_sibling_is_left_alone() {
        let dir = tempfile::tempdir().unwrap();
        let session = "019fbb22-ee8c-7193-9fb5-dfe211e55579";
        let a = session_worktree(dir.path(), session, "qontinui-coord");
        let b = session_worktree(dir.path(), session, "qontinui-runner");

        remove_worktree(&a).expect("removable");

        assert!(!a.exists(), "target removed");
        assert!(b.exists(), "sibling worktree MUST survive");
        assert!(
            dir.path().join(session).exists(),
            "session dir with a surviving sibling must not be pruned"
        );
    }

    // -----------------------------------------------------------------
    // Allocation-sibling guard (`busy_allocation_sibling`). Real `git init`
    // repos rather than `session_worktree`'s fake gitfile, which makes
    // `git status` fail and would read every sibling as Unreadable.
    // -----------------------------------------------------------------

    const ALLOC_SESSION: &str = "019fbb23-0b1c-7a2d-8e3f-4a5b6c7d8e9f";
    const NO_WINDOW: Duration = Duration::from_secs(0);
    const PROBE_BUDGET: Duration = Duration::from_secs(30);

    /// A `git` command that cannot reach an outer repository: an inherited
    /// `GIT_DIR` / `GIT_WORK_TREE` / `GIT_INDEX_FILE` / object-directory
    /// override (a test run from a git hook exports them) overrides `-C`, and would point `init`/`add` at the
    /// enclosing repo instead of the temp dir.
    pub(in crate::agent_worktree) fn hermetic_git() -> std::process::Command {
        let mut cmd = std::process::Command::new("git");
        for key in [
            "GIT_DIR",
            "GIT_WORK_TREE",
            "GIT_INDEX_FILE",
            "GIT_COMMON_DIR",
            "GIT_OBJECT_DIRECTORY",
            "GIT_ALTERNATE_OBJECT_DIRECTORIES",
        ] {
            cmd.env_remove(key);
        }
        cmd.env("GIT_CONFIG_NOSYSTEM", "1");
        cmd
    }

    /// `git init` a repo at `dir` — hermetic: no commit is made, so no
    /// identity or ambient config is consulted beyond `git status`'s own.
    fn git_init(dir: &Path) {
        std::fs::create_dir_all(dir).unwrap();
        let out = hermetic_git()
            .args(["-c", "init.defaultBranch=main", "init", "-q"])
            .arg(dir)
            .output()
            .expect("git on PATH");
        assert!(out.status.success(), "git init: {out:?}");
    }

    /// Make `repo` dirty with a STAGED file — visible to `git status` even
    /// under an ambient `status.showUntrackedFiles=no`.
    fn make_dirty(repo: &Path) {
        std::fs::write(repo.join("wip.txt"), "uncommitted").unwrap();
        let out = hermetic_git()
            .arg("-C")
            .arg(repo)
            .args(["add", "wip.txt"])
            .output()
            .unwrap();
        assert!(out.status.success(), "git add: {out:?}");
    }

    /// `<tmp>/<uuid>/{a,b}`, both real, clean repos. Returns (a, b).
    fn allocation_pair(root: &Path) -> (PathBuf, PathBuf) {
        let a = root.join(ALLOC_SESSION).join("a");
        let b = root.join(ALLOC_SESSION).join("b");
        git_init(&a);
        git_init(&b);
        (a, b)
    }

    #[test]
    fn a_dirty_allocation_sibling_holds_the_remove() {
        let dir = tempfile::tempdir().unwrap();
        let (a, b) = allocation_pair(dir.path());
        make_dirty(&b);
        assert_eq!(
            busy_allocation_sibling_with(&a, NO_WINDOW, PROBE_BUDGET),
            Some((b, SiblingBusy::Dirty))
        );
    }

    #[test]
    fn clean_idle_allocation_siblings_permit_the_remove() {
        let dir = tempfile::tempdir().unwrap();
        let (a, _b) = allocation_pair(dir.path());
        // Stray files and `.cargo/` beside the checkouts are not siblings.
        std::fs::write(dir.path().join(ALLOC_SESSION).join("stray.txt"), "x").unwrap();
        std::fs::create_dir_all(dir.path().join(ALLOC_SESSION).join(".cargo")).unwrap();
        assert_eq!(
            busy_allocation_sibling_with(&a, NO_WINDOW, PROBE_BUDGET),
            None
        );
    }

    #[test]
    fn a_sibling_whose_git_cannot_be_read_holds_the_remove() {
        let dir = tempfile::tempdir().unwrap();
        let a = dir.path().join(ALLOC_SESSION).join("a");
        git_init(&a);
        let b = dir.path().join(ALLOC_SESSION).join("b");
        std::fs::create_dir_all(&b).unwrap();
        std::fs::write(b.join(".git"), "gitdir: /nonexistent/.git/worktrees/b").unwrap();
        assert_eq!(
            busy_allocation_sibling_with(&a, NO_WINDOW, PROBE_BUDGET),
            Some((b, SiblingBusy::Unreadable))
        );
    }

    #[test]
    fn a_building_allocation_sibling_holds_the_remove() {
        let dir = tempfile::tempdir().unwrap();
        let (a, b) = allocation_pair(dir.path());
        // Freshly created ⇒ root mtime is inside a 600 s window ⇒ G6.
        assert_eq!(
            busy_allocation_sibling_with(&a, Duration::from_secs(600), PROBE_BUDGET),
            Some((b, SiblingBusy::Building))
        );
    }

    #[test]
    fn a_sibling_with_no_git_is_not_a_checkout() {
        let dir = tempfile::tempdir().unwrap();
        let a = dir.path().join(ALLOC_SESSION).join("a");
        git_init(&a);
        std::fs::create_dir_all(dir.path().join(ALLOC_SESSION).join("scratch")).unwrap();
        assert_eq!(
            busy_allocation_sibling_with(&a, NO_WINDOW, PROBE_BUDGET),
            None
        );
    }

    #[test]
    fn a_building_sibling_with_no_git_still_holds_the_remove() {
        let dir = tempfile::tempdir().unwrap();
        let a = dir.path().join(ALLOC_SESSION).join("a");
        git_init(&a);
        let old = filetime::FileTime::from_unix_time(1_000_000_000, 0);
        filetime::set_file_mtime(&a, old).unwrap();
        let scratch = dir.path().join(ALLOC_SESSION).join("scratch");
        std::fs::create_dir_all(&scratch).unwrap();
        assert_eq!(
            busy_allocation_sibling_with(&a, Duration::from_secs(600), PROBE_BUDGET),
            Some((scratch, SiblingBusy::Building))
        );
    }

    #[test]
    fn a_non_uuid_parent_never_walks_its_siblings() {
        let dir = tempfile::tempdir().unwrap();
        let a = dir.path().join("qontinui-root").join("a");
        let b = dir.path().join("qontinui-root").join("b");
        git_init(&a);
        git_init(&b);
        make_dirty(&b);
        assert_eq!(
            busy_allocation_sibling_with(&a, Duration::from_secs(600), PROBE_BUDGET),
            None,
            "a sibling-scan worktree at the workspace root must not trigger a walk"
        );
    }

    /// Scope guard: only UUID-named parents are governed, so the prune can
    /// never walk up into the worktree root, `qontinui-root`, or an operator
    /// scratch dir — no matter what path a caller passes.
    #[test]
    fn non_uuid_parent_is_never_pruned() {
        let dir = tempfile::tempdir().unwrap();
        let parent = dir.path().join("qontinui-root");
        let wt = parent.join("qr-wt-p2b");
        std::fs::create_dir_all(&wt).unwrap();
        std::fs::write(wt.join(".git"), "gitdir: /x/.git/worktrees/y").unwrap();

        remove_worktree(&wt).expect("removable");

        assert!(!wt.exists(), "worktree removed");
        assert!(
            parent.exists(),
            "a non-UUID parent must never be pruned even when empty"
        );
    }

    /// Idempotent + harmless on the paths that are not session-shaped at all.
    #[test]
    fn prune_empty_session_parent_is_safe_on_odd_inputs() {
        let dir = tempfile::tempdir().unwrap();
        // Already-absent parent: no panic, no error.
        prune_empty_session_parent(&dir.path().join("019fbb26-3b3b-7361-bd98-f11c7d4131e0/gone"));
        // A path with no parent at all.
        prune_empty_session_parent(Path::new("x"));
        // Root-ish path.
        prune_empty_session_parent(Path::new("/"));
    }

    // -----------------------------------------------------------------------
    // The BACKLOG sweep — husks that already exist when the pass runs, which
    // the forward-only `prune_empty_session_parent` can never reach.
    // -----------------------------------------------------------------------

    /// The gap `prune_empty_session_parent` leaves: a husk whose `<repo>`
    /// child is ALREADY gone (emptied by an older build, by a removal that
    /// happened while the runner was down, or by an allocation that created
    /// the parent and never populated it). `remove_worktree` never runs for
    /// these again, and the only other sweeper — `backstop_sweep` — is
    /// suppressed whenever coord is live. So this pass must reach them.
    #[test]
    fn already_empty_session_dirs_are_pruned() {
        let root = tempfile::tempdir().unwrap();
        let a = root.path().join("019fbb27-1111-7111-8111-111111111111");
        let b = root.path().join("019fbb28-2222-7222-8222-222222222222");
        std::fs::create_dir_all(&a).unwrap();
        std::fs::create_dir_all(&b).unwrap();

        // floor 0 — every dir is old enough.
        assert_eq!(prune_empty_session_dirs_in(root.path(), 0), 2);
        assert!(!a.exists(), "husk pruned");
        assert!(!b.exists(), "husk pruned");
    }

    /// A populated session dir must survive untouched. `remove_dir` is
    /// non-recursive, so this holds no matter what the dir contains — the
    /// guard is the syscall itself, not a check that could go stale between
    /// look and leap.
    #[test]
    fn populated_session_dir_survives_the_sweep() {
        let root = tempfile::tempdir().unwrap();
        let live = session_worktree(
            root.path(),
            "019fbb29-3333-7333-8333-333333333333",
            "qontinui-runner",
        );
        let husk = root.path().join("019fbb2a-4444-7444-8444-444444444444");
        std::fs::create_dir_all(&husk).unwrap();

        assert_eq!(prune_empty_session_dirs_in(root.path(), 0), 1);
        assert!(live.exists(), "a live worktree MUST survive");
        assert!(!husk.exists(), "the husk beside it is still pruned");
    }

    /// Scope guard: a non-UUID child of the root is never touched, even when
    /// empty — operator scratch dirs live beside the session dirs.
    #[test]
    fn non_uuid_dirs_are_never_swept() {
        let root = tempfile::tempdir().unwrap();
        let scratch = root.path().join("qr-wt-p2b");
        std::fs::create_dir_all(&scratch).unwrap();

        assert_eq!(prune_empty_session_dirs_in(root.path(), 0), 0);
        assert!(scratch.exists(), "a non-UUID dir must never be swept");
    }

    /// Race guard: allocation creates `<session-uuid>/` and only THEN runs a
    /// network fetch + `git worktree add`, so a legitimately empty session dir
    /// exists for as long as that takes. The age floor keeps the sweep off it.
    #[test]
    fn freshly_allocated_empty_session_dir_is_below_the_age_floor() {
        let root = tempfile::tempdir().unwrap();
        let allocating = root.path().join("019fbb2b-5555-7555-8555-555555555555");
        std::fs::create_dir_all(&allocating).unwrap();

        // Just created, so far below the 1h default floor.
        assert_eq!(
            prune_empty_session_dirs_in(root.path(), DEFAULT_EMPTY_SESSION_MIN_AGE_SECS),
            0
        );
        assert!(
            allocating.exists(),
            "an in-flight allocation must not be swept out from under itself"
        );
    }

    /// An absent root is "nothing leaked", not an error.
    #[test]
    fn sweep_on_an_absent_root_is_a_no_op() {
        let root = tempfile::tempdir().unwrap();
        assert_eq!(prune_empty_session_dirs_in(&root.path().join("gone"), 0), 0);
    }

    fn instr(action: ReclaimAction, junctioned: &[&str], is_dirty: bool) -> ReclaimInstruction {
        ReclaimInstruction {
            worktree_path: "D:/qontinui-root/qontinui-runner-wt-foo".to_string(),
            repo: "qontinui-runner".to_string(),
            action,
            reason: "worktree:orphan".to_string(),
            is_dirty,
            junctioned_paths: junctioned.iter().map(|s| s.to_string()).collect(),
            retention: None,
            observed_at: None,
            head_sha: None,
            dir_created_at: None,
        }
    }

    #[test]
    fn remove_unlinks_every_junction_before_removing_worktree() {
        let i = instr(ReclaimAction::Remove, &["target", "node_modules"], false);
        // remove_armed=true.
        let steps = plan_reclaim(&i, true, true);

        // Exactly: both `target` candidates, then node_modules, then
        // RemoveWorktree(path) — junctions first, in coord's order.
        assert_eq!(
            steps,
            vec![
                ReclaimStep::UnlinkJunction(
                    PathBuf::from("D:/qontinui-root/qontinui-runner-wt-foo")
                        .join("src-tauri")
                        .join("target")
                ),
                ReclaimStep::UnlinkJunction(PathBuf::from(
                    "D:/qontinui-root/qontinui-runner-wt-foo/target"
                )),
                ReclaimStep::UnlinkJunction(PathBuf::from(
                    "D:/qontinui-root/qontinui-runner-wt-foo/node_modules"
                )),
                ReclaimStep::RemoveWorktree(PathBuf::from(
                    "D:/qontinui-root/qontinui-runner-wt-foo"
                )),
            ]
        );
    }

    #[test]
    fn every_unlink_precedes_the_removal() {
        // Stronger property: regardless of how many junctions, the
        // RemoveWorktree index is strictly after every UnlinkJunction.
        let i = instr(
            ReclaimAction::Remove,
            &["a", "b", "c", "node_modules", "target"],
            false,
        );
        let steps = plan_reclaim(&i, true, true);
        let remove_idx = steps
            .iter()
            .position(|s| matches!(s, ReclaimStep::RemoveWorktree(_)))
            .expect("must contain a RemoveWorktree step");
        let last_unlink_idx = steps
            .iter()
            .rposition(|s| matches!(s, ReclaimStep::UnlinkJunction(_)))
            .expect("must contain UnlinkJunction steps");
        assert!(
            last_unlink_idx < remove_idx,
            "INV-W4: every junction unlink must precede the worktree removal"
        );
        // Exactly one removal, and it's last.
        assert_eq!(remove_idx, steps.len() - 1);
    }

    #[test]
    fn remove_with_no_junctions_is_just_a_removal() {
        let i = instr(ReclaimAction::Remove, &[], false);
        let steps = plan_reclaim(&i, true, true);
        assert_eq!(
            steps,
            vec![ReclaimStep::RemoveWorktree(PathBuf::from(
                "D:/qontinui-root/qontinui-runner-wt-foo"
            ))]
        );
    }

    #[test]
    fn dirty_instruction_yields_no_destructive_steps() {
        let i = instr(ReclaimAction::Remove, &["target", "node_modules"], true);
        // Even armed, a dirty worktree yields only a Skip.
        let steps = plan_reclaim(&i, true, true);
        assert_eq!(steps.len(), 1);
        assert!(matches!(steps[0], ReclaimStep::Skip(_)));
        // No unlink / remove anywhere.
        assert!(!steps.iter().any(|s| matches!(
            s,
            ReclaimStep::UnlinkJunction(_) | ReclaimStep::RemoveWorktree(_)
        )));
    }

    #[test]
    fn unarmed_remove_yields_no_destructive_steps() {
        // remove_armed=false → advisory-only Skip even though it's clean.
        let i = instr(ReclaimAction::Remove, &["target", "node_modules"], false);
        let steps = plan_reclaim(&i, /* remove */ false, true);
        assert_eq!(steps.len(), 1);
        assert!(matches!(steps[0], ReclaimStep::Skip(_)));
        assert!(!steps.iter().any(|s| matches!(
            s,
            ReclaimStep::UnlinkJunction(_) | ReclaimStep::RemoveWorktree(_)
        )));
    }

    #[test]
    fn unknown_action_is_a_skip_not_a_destructive_step() {
        // `"rejunction"` from an older coord lands here too (it deserializes
        // to `Unknown`): armed or not, only a Skip.
        for action in [
            ReclaimAction::Unknown("nuke".to_string()),
            ReclaimAction::Unknown("rejunction".to_string()),
        ] {
            let i = instr(action, &["target"], false);
            for armed in [false, true] {
                let steps = plan_reclaim(&i, armed, true);
                assert_eq!(steps.len(), 1);
                assert!(matches!(steps[0], ReclaimStep::Skip(_)));
            }
        }
    }

    #[test]
    fn absent_root_skips_entire_instruction_for_every_action() {
        // The stale-census husk-guard (R1): a worktree missing on disk must
        // yield ONLY a Skip — for every action, armed and unarmed — never a
        // step that could create a filesystem path.
        for action in [
            ReclaimAction::Remove,
            ReclaimAction::Unknown("rejunction".to_string()),
        ] {
            for rm_armed in [false, true] {
                let i = instr(action.clone(), &["target", "node_modules"], false);
                let steps = plan_reclaim(&i, rm_armed, /* root */ false);
                assert_eq!(steps.len(), 1, "{action:?} armed={rm_armed}");
                assert!(
                    matches!(&steps[0], ReclaimStep::Skip(r) if r.contains("absent on disk")),
                    "absent root must be a Skip carrying the absent-on-disk reason"
                );
            }
        }
    }

    #[test]
    fn unlink_junction_on_a_plain_dir_is_a_noop_not_a_delete() {
        // A real (non-reparse-point) dir must NOT be removed by
        // unlink_junction — this is the core INV-W4 guard.
        let dir = tempfile::tempdir().unwrap();
        let real = dir.path().join("node_modules");
        std::fs::create_dir(&real).unwrap();
        std::fs::write(real.join("keep.txt"), b"data").unwrap();

        // Not a junction → unlink is a no-op success and the dir survives.
        let res = unlink_junction(&real);
        assert!(res.is_ok());
        assert!(real.exists(), "a real dir must survive an unlink_junction");
        assert!(real.join("keep.txt").exists(), "contents must survive");
    }

    /// The Linux reclaim defect: a worktree's `node_modules` is a symlink
    /// into the canonical checkout, and the old `remove_dir` answered
    /// ENOTDIR ("Not a directory (os error 20)"), so every removal aborted
    /// under INV-W4. The link must go; the canonical tree must not.
    #[cfg(unix)]
    #[test]
    fn unlink_junction_on_a_symlink_removes_only_the_link() {
        use std::os::unix::fs::symlink;
        let dir = tempfile::tempdir().unwrap();
        let canonical = dir.path().join("canonical-node_modules");
        std::fs::create_dir(&canonical).unwrap();
        std::fs::write(canonical.join("keep.txt"), b"shared").unwrap();
        let link = dir.path().join("node_modules");
        symlink(&canonical, &link).unwrap();

        let res = unlink_junction(&link);
        assert!(res.is_ok(), "unlinking a symlink must succeed: {res:?}");
        assert!(
            std::fs::symlink_metadata(&link).is_err(),
            "the link itself must be gone"
        );
        assert!(canonical.is_dir(), "the link's target must survive");
        assert_eq!(
            std::fs::read(canonical.join("keep.txt")).unwrap(),
            b"shared",
            "the target's contents must survive"
        );

        // Idempotent: the second call finds nothing and still succeeds.
        assert!(unlink_junction(&link).is_ok());
    }

    /// A symlink to a regular FILE is unlinked the same way, and the file
    /// it points at survives.
    #[cfg(unix)]
    #[test]
    fn unlink_junction_on_a_file_symlink_removes_only_the_link() {
        use std::os::unix::fs::symlink;
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("real.txt");
        std::fs::write(&file, b"keep").unwrap();
        let link = dir.path().join("link.txt");
        symlink(&file, &link).unwrap();

        assert!(unlink_junction(&link).is_ok());
        assert!(
            std::fs::symlink_metadata(&link).is_err(),
            "the link itself must be gone"
        );
        assert_eq!(
            std::fs::read(&file).unwrap(),
            b"keep",
            "the target must survive"
        );
    }

    /// A dangling symlink (its target already gone) is still a link, and
    /// is still removable — `exists()` is false for it, so only the
    /// `is_junction` half of the absent-check keeps it from being skipped.
    #[cfg(unix)]
    #[test]
    fn unlink_junction_removes_a_dangling_symlink() {
        use std::os::unix::fs::symlink;
        let dir = tempfile::tempdir().unwrap();
        let link = dir.path().join("node_modules");
        symlink(dir.path().join("gone"), &link).unwrap();

        assert!(unlink_junction(&link).is_ok());
        assert!(
            std::fs::symlink_metadata(&link).is_err(),
            "a dangling link must be removed too"
        );
    }

    #[test]
    fn unlink_missing_junction_is_idempotent_success() {
        let dir = tempfile::tempdir().unwrap();
        let missing = dir.path().join("node_modules");
        assert!(unlink_junction(&missing).is_ok());
    }

    #[test]
    fn remove_missing_worktree_is_idempotent_success() {
        let dir = tempfile::tempdir().unwrap();
        let missing = dir.path().join("gone-wt");
        assert!(remove_worktree(&missing).is_ok());
    }

    #[test]
    fn reclaim_action_deserializes_known_and_unknown() {
        let j = r#"{"worktree_path":"p","repo":"r","action":"remove"}"#;
        let i: ReclaimInstruction = serde_json::from_str(j).unwrap();
        assert_eq!(i.action, ReclaimAction::Remove);
        assert!(!i.is_dirty);
        assert!(i.junctioned_paths.is_empty());

        // An older coord's `"rejunction"` is no longer a known action: it
        // lands in `Unknown` and plans a Skip.
        let j2 = r#"{"worktree_path":"p","repo":"r","action":"rejunction"}"#;
        let i2: ReclaimInstruction = serde_json::from_str(j2).unwrap();
        assert_eq!(i2.action, ReclaimAction::Unknown("rejunction".to_string()));

        let j3 = r#"{"worktree_path":"p","repo":"r","action":"frobnicate"}"#;
        let i3: ReclaimInstruction = serde_json::from_str(j3).unwrap();
        assert_eq!(i3.action, ReclaimAction::Unknown("frobnicate".to_string()));
    }

    #[test]
    fn pull_arming_defaults_off_when_absent() {
        // A pull body missing `remove_armed` must fail SAFE (advisory-only).
        // Also covers an OLD coord that only ships the legacy `dry_run`
        // field — unknown fields are ignored and arming stays off.
        let j = r#"{"instructions":[]}"#;
        let p: ReclaimPull = serde_json::from_str(j).unwrap();
        assert!(!p.remove_armed, "missing remove_armed → false (safe)");

        let legacy = r#"{"dry_run": false, "instructions": []}"#;
        let lp: ReclaimPull = serde_json::from_str(legacy).unwrap();
        assert!(!lp.remove_armed, "old-coord dry_run ignored → unarmed");
    }

    #[test]
    fn pull_parses_full_shape() {
        let j = r#"{
            "remove_armed": false,
            "instructions": [
                {
                    "worktree_path": "D:/qontinui-root/qontinui-runner-wt-x",
                    "repo": "qontinui-runner",
                    "action": "remove",
                    "reason": "worktree:orphan",
                    "is_dirty": false,
                    "junctioned_paths": ["target", "node_modules"]
                }
            ]
        }"#;
        let p: ReclaimPull = serde_json::from_str(j).unwrap();
        assert!(!p.remove_armed);
        assert_eq!(p.instructions.len(), 1);
        assert_eq!(p.instructions[0].action, ReclaimAction::Remove);
        assert_eq!(
            p.instructions[0].junctioned_paths,
            vec!["target".to_string(), "node_modules".to_string()]
        );
    }

    /// D2's backstop decision: coord liveness is "a pull was answered and
    /// parsed", never an arming flag. A coord that answers with remove
    /// DISARMED (the fleet kill switch) and no rejunction flag at all must
    /// still latch `coord_ever_live`, so the local 14-day backstop stays
    /// suppressed — the kill switch must never switch a second deletion path
    /// on.
    #[test]
    fn a_disarmed_answered_pull_still_latches_coord_live() {
        let body = r#"{"remove_armed": false, "instructions": []}"#;
        let pull: ReclaimPull = serde_json::from_str(body).unwrap();
        assert!(!pull.remove_armed);

        // `tick_once` maps any parsed pull to `Pulled`, whatever its flags.
        let live = latch_coord_live(false, &TickOutcome::Pulled);
        assert!(live, "an answered pull must latch coord live");
        // ...and a latched coord suppresses even an ancient, clean dir.
        assert!(!backstop_eligible(u64::MAX, 14 * 86_400, live, false));

        // Monotonic: a later unconfigured tick never un-latches it.
        assert!(latch_coord_live(live, &TickOutcome::Skipped));
        // Never-answered stays unlatched.
        assert!(!latch_coord_live(false, &TickOutcome::Skipped));
    }

    // -----------------------------------------------------------------
    // G6 — in-flight-build guard.
    // -----------------------------------------------------------------

    #[test]
    fn g6_missing_paths_are_not_building() {
        // A worktree dir that doesn't exist (no target, no node_modules,
        // root absent) → not building.
        let dir = tempfile::tempdir().unwrap();
        let ghost = dir.path().join("does-not-exist");
        assert!(!worktree_is_building(&ghost, Duration::from_secs(600)));
    }

    #[test]
    fn g6_recent_root_mtime_is_building() {
        // A freshly-created worktree root (mtime = now) is within any
        // reasonable window → active.
        let dir = tempfile::tempdir().unwrap();
        assert!(
            worktree_is_building(dir.path(), Duration::from_secs(600)),
            "a just-touched root must read as building"
        );
    }

    #[test]
    fn g6_old_tree_with_no_lock_is_not_building() {
        // Zero-length window makes "recent" impossible; with no .cargo-lock
        // the tree reads as not building.
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join("target")).unwrap();
        std::fs::create_dir(dir.path().join("node_modules")).unwrap();
        assert!(
            !worktree_is_building(dir.path(), Duration::from_secs(0)),
            "no lock + window 0 → not building"
        );
    }

    #[cfg(windows)]
    #[test]
    fn g6_held_cargo_lock_is_building() {
        // Simulate cargo holding the lock: open the .cargo-lock with a
        // share mode that denies write (FILE_SHARE_READ only), mirroring
        // cargo's exclusive build lock, then probe.
        use std::os::windows::fs::OpenOptionsExt;
        const FILE_SHARE_READ: u32 = 0x1;

        let dir = tempfile::tempdir().unwrap();
        let debug = dir.path().join("target").join("debug");
        std::fs::create_dir_all(&debug).unwrap();
        let lock = debug.join(".cargo-lock");
        std::fs::write(&lock, b"").unwrap();

        // Hold it open with write-denied sharing.
        let _held = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .share_mode(FILE_SHARE_READ)
            .open(&lock)
            .unwrap();

        // Window 0 isolates the lock signal from the mtime signal.
        assert!(
            worktree_is_building(dir.path(), Duration::from_secs(0)),
            "a held .cargo-lock must read as building"
        );
        drop(_held);
        // Once released, the lock opens cleanly → not building (window 0).
        assert!(!worktree_is_building(dir.path(), Duration::from_secs(0)));
    }

    /// Windows: cargo holds `.cargo-lock` with an exclusive `LockFileEx`
    /// byte-range lock, not a sharing mode, so a write-open of it SUCCEEDS —
    /// the old probe read a live build as free and the census `building`
    /// signal never fired (coord finding 61c3fe43). The try-lock probe sees it.
    #[cfg(windows)]
    #[test]
    fn g6_cargo_lock_held_sees_a_lockfileex_lock_an_open_cannot() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("target");
        std::fs::create_dir_all(target.join("debug")).unwrap();
        let lock = target.join("debug").join(".cargo-lock");
        std::fs::write(&lock, b"").unwrap();
        assert!(!cargo_lock_held(&target), "unheld → not building");
        let holder = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(&lock)
            .unwrap();
        holder.lock().expect("exclusive lock, as cargo takes it");
        // Falsifier for the old probe: the write-open succeeds.
        assert!(std::fs::OpenOptions::new().write(true).open(&lock).is_ok());
        assert!(
            cargo_lock_held(&target),
            "a LockFileEx-held lock must read as held"
        );
        assert_eq!(
            probe_building_for_census(dir.path()).building,
            Some(true),
            "and the census `building` signal must fire"
        );
        // Release explicitly: Windows may delay an unlock-on-close.
        holder.unlock().unwrap();
        drop(holder);
        assert!(!cargo_lock_held(&target), "released → not held");
        assert!(!worktree_is_building(dir.path(), Duration::from_secs(0)));
    }

    #[test]
    fn g6_unheld_cargo_lock_is_not_building() {
        // A present-but-unheld .cargo-lock (crashed build) + window 0 →
        // not building (openable).
        let dir = tempfile::tempdir().unwrap();
        let release = dir.path().join("target").join("release");
        std::fs::create_dir_all(&release).unwrap();
        std::fs::write(release.join(".cargo-lock"), b"").unwrap();
        assert!(!worktree_is_building(dir.path(), Duration::from_secs(0)));
    }

    /// (c) Linux: cargo's lock is an advisory `flock`, so the write-open probe
    /// could never see it. A held flock on `<target>/debug/.cargo-lock` reads
    /// as held, and released it reads free.
    #[cfg(target_os = "linux")]
    #[test]
    fn g6_cargo_lock_held_sees_a_linux_flock() {
        use std::os::unix::io::AsRawFd;
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("target");
        std::fs::create_dir_all(target.join("debug")).unwrap();
        let lock = target.join("debug").join(".cargo-lock");
        std::fs::write(&lock, b"").unwrap();
        let f = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(&lock)
            .unwrap();
        // SAFETY: valid fd owned by `f` for the duration of the calls.
        assert_eq!(
            unsafe { libc::flock(f.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) },
            0
        );
        assert!(cargo_lock_held(&target), "a held flock must read as held");
        assert!(
            worktree_is_building(dir.path(), Duration::from_secs(0)),
            "and G6 must skip the worktree"
        );
        assert_eq!(unsafe { libc::flock(f.as_raw_fd(), libc::LOCK_UN) }, 0);
        assert!(!cargo_lock_held(&target), "released → not held");
        assert!(!worktree_is_building(dir.path(), Duration::from_secs(0)));
    }

    /// Linux: a wrapper build in a worktree locks the PRIMARY's shared target,
    /// not `<worktree>/target`. G6 must still see the worktree as building.
    #[cfg(target_os = "linux")]
    #[test]
    fn g6_sees_a_build_in_the_worktree_that_locks_a_shared_target() {
        let tmp = tempfile::tempdir().unwrap();
        let base = std::fs::canonicalize(tmp.path()).unwrap();
        let shared = base.join("primary").join("target-agent").join("debug");
        std::fs::create_dir_all(&shared).unwrap();
        let lock = shared.join(".cargo-lock");
        std::fs::write(&lock, b"").unwrap();
        let wt = base.join("wt");
        std::fs::create_dir_all(wt.join("src-tauri")).unwrap();
        let other = base.join("other");
        std::fs::create_dir_all(&other).unwrap();

        let fake = super::super::cargo_locks::tests::spawn_fake_build(&lock, &wt.join("src-tauri"));
        assert!(
            worktree_is_building(&wt, Duration::from_secs(0)),
            "the worktree the build runs in is building"
        );
        assert!(
            !worktree_is_building(&other, Duration::from_secs(0)),
            "a worktree the build does not run in is not"
        );
        drop(fake);
        assert!(!worktree_is_building(&wt, Duration::from_secs(0)));
    }

    /// (d) The pure build-dir → checkout attribution.
    #[test]
    fn a_build_belongs_to_the_innermost_checkout_its_dir_is_in() {
        let roots = [
            PathBuf::from("/w/repo"),
            PathBuf::from("/w/repo/.claude/worktrees/x"),
            PathBuf::from("/w/agent/1/qontinui-runner"),
        ];
        let is_root = |p: &Path| roots.iter().any(|r| r == p);
        let belongs = |dir: &str, wt: &str| {
            build_dir_belongs_to_checkout(Path::new(dir), Path::new(wt), &is_root)
        };
        // Inside, including a non-checkout subdir.
        assert!(belongs(
            "/w/agent/1/qontinui-runner/src-tauri",
            "/w/agent/1/qontinui-runner"
        ));
        assert!(belongs(
            "/w/agent/1/qontinui-runner",
            "/w/agent/1/qontinui-runner"
        ));
        // A nested checkout owns its builds; its enclosing checkout does not.
        assert!(belongs(
            "/w/repo/.claude/worktrees/x/sub",
            "/w/repo/.claude/worktrees/x"
        ));
        assert!(!belongs("/w/repo/.claude/worktrees/x/sub", "/w/repo"));
        assert!(!belongs("/w/repo/.claude/worktrees/x", "/w/repo"));
        // A dir in no worktree, and a mere name prefix, belong to nothing.
        assert!(!belongs("/w/elsewhere", "/w/repo"));
        assert!(!belongs("/w/repo-other/src", "/w/repo"));
    }

    use super::super::cargo_locks::{BuildProc, BuildSnapshot};

    fn build_proc(dir: Option<&str>, holder: bool, roots: Option<&[&str]>) -> BuildProc {
        BuildProc {
            pid: 1,
            build_dir: dir.map(PathBuf::from),
            holder,
            held_roots: roots.map(|r| r.iter().map(PathBuf::from).collect()),
        }
    }

    fn snapshot(procs: Vec<BuildProc>) -> BuildSnapshot {
        BuildSnapshot {
            procs,
            foreign_unattributable_uids: Vec::new(),
        }
    }

    #[test]
    fn attribute_build_reports_the_locked_target_and_every_unknown() {
        let never = |_: &Path| false;
        let wt = Path::new("/w/agent/1/qontinui-runner");
        let idle = CensusBuild {
            building: Some(false),
            target_dir: None,
        };
        // Unreadable snapshot → UNKNOWN, never idle.
        assert_eq!(attribute_build(wt, None, &never), CensusBuild::default());
        // No build here → observed idle; a queued cargo here is not building yet.
        let elsewhere = snapshot(vec![
            build_proc(Some("/w/x"), true, Some(&["/w/x/target"])),
            build_proc(Some("/w/agent/1/qontinui-runner"), false, Some(&[])),
        ]);
        assert_eq!(attribute_build(wt, Some(&elsewhere), &never), idle);
        // A wrapper build reports the shared target it locks.
        let shared = build_proc(
            Some("/w/agent/1/qontinui-runner/src-tauri"),
            true,
            Some(&["/w/qontinui-runner/target-agent"]),
        );
        assert_eq!(
            attribute_build(wt, Some(&snapshot(vec![shared.clone()])), &never),
            CensusBuild {
                building: Some(true),
                target_dir: Some(PathBuf::from("/w/qontinui-runner/target-agent"))
            }
        );
        // An in-tree build wins over a shared one.
        let both = snapshot(vec![
            shared.clone(),
            build_proc(
                Some("/w/agent/1/qontinui-runner"),
                true,
                Some(&["/w/agent/1/qontinui-runner/target"]),
            ),
        ]);
        assert_eq!(
            attribute_build(wt, Some(&both), &never).target_dir,
            Some(PathBuf::from("/w/agent/1/qontinui-runner/target"))
        );
        // A holder here whose fds could not be read → UNKNOWN.
        let blind_fds = snapshot(vec![build_proc(
            Some("/w/agent/1/qontinui-runner"),
            true,
            None,
        )]);
        assert_eq!(
            attribute_build(wt, Some(&blind_fds), &never),
            CensusBuild::default()
        );
        // A build whose dir could not be read may be this worktree's → UNKNOWN,
        // unless a confirmed build here already answers it.
        let blind_dir = snapshot(vec![build_proc(None, true, Some(&["/w/y/target"]))]);
        assert_eq!(
            attribute_build(wt, Some(&blind_dir), &never),
            CensusBuild::default()
        );
        let mut answered = blind_dir.clone();
        answered.procs.push(shared);
        assert_eq!(
            attribute_build(wt, Some(&answered), &never).building,
            Some(true)
        );
    }

    #[test]
    fn g6_counts_waiters_and_every_unattributable_build_as_building() {
        const MINE: WorktreeOwner = WorktreeOwner::Known(1000, 0o40700);
        let wt = Path::new("/w/agent/1/qontinui-runner");
        assert!(g6_build_in(wt, None, MINE), "no snapshot → skip");
        let queued = snapshot(vec![build_proc(
            Some("/w/agent/1/qontinui-runner/src-tauri"),
            false,
            Some(&[]),
        )]);
        assert!(g6_build_in(wt, Some(&queued), MINE), "a queued cargo here");
        let blind = snapshot(vec![build_proc(None, true, Some(&[]))]);
        assert!(
            g6_build_in(wt, Some(&blind), MINE),
            "an unreadable build dir"
        );
        let elsewhere = snapshot(vec![build_proc(Some("/w/x"), true, None)]);
        assert!(!g6_build_in(wt, Some(&elsewhere), MINE));
        assert!(!g6_build_in(wt, Some(&snapshot(vec![])), MINE));
        // Another uid's unattributable build counts only where that uid could
        // build: a worktree it owns, a world-writable one, or an owner that
        // could not be read (not an absent one). Group-writable does not count.
        let mut foreign = snapshot(vec![]);
        foreign.foreign_unattributable_uids = vec![2000];
        assert!(
            !g6_build_in(wt, Some(&foreign), MINE),
            "a foreign build cannot be in a 0700 worktree it does not own"
        );
        assert!(g6_build_in(
            wt,
            Some(&foreign),
            WorktreeOwner::Known(2000, 0o40700)
        ));
        assert!(!g6_build_in(
            wt,
            Some(&foreign),
            WorktreeOwner::Known(1000, 0o40775)
        ));
        assert!(g6_build_in(
            wt,
            Some(&foreign),
            WorktreeOwner::Known(1000, 0o40777)
        ));
        assert!(g6_build_in(wt, Some(&foreign), WorktreeOwner::Unknown));
        assert!(
            !g6_build_in(wt, Some(&foreign), WorktreeOwner::Absent),
            "no build can run in an absent worktree"
        );
        // A build in a checkout NESTED inside the worktree is deleted with it,
        // so G6 counts it even though the census attributes it elsewhere.
        let nested = snapshot(vec![build_proc(
            Some("/w/agent/1/qontinui-runner/.claude/worktrees/x"),
            true,
            Some(&[]),
        )]);
        assert!(
            g6_build_in(wt, Some(&nested), MINE),
            "a build in a nested checkout"
        );
    }

    #[test]
    fn an_observed_in_tree_target_keeps_the_worktrees_own_spelling() {
        let canon = Path::new("/real/agent/1/r");
        let lexical = Path::new("/link/agent/1/r");
        assert_eq!(
            relexicalize(Path::new("/real/agent/1/r/target"), canon, lexical),
            PathBuf::from("/link/agent/1/r/target")
        );
        assert_eq!(
            relexicalize(Path::new("/real/r/target-agent"), canon, lexical),
            PathBuf::from("/real/r/target-agent")
        );
    }

    // -----------------------------------------------------------------
    // Phase 3 — registration hygiene (`git worktree prune`).
    // -----------------------------------------------------------------

    #[test]
    fn prune_invocation_shape_is_registration_only() {
        // The exact argv pins the invocation: `git -C <repo> worktree prune`
        // — a registration-metadata operation with no path-creating or
        // recursive-delete flags.
        let args = prune_command_args(Path::new("D:/qontinui-root/qontinui-runner"));
        assert_eq!(
            args,
            vec![
                "-C".to_string(),
                "D:/qontinui-root/qontinui-runner".to_string(),
                "worktree".to_string(),
                "prune".to_string(),
            ]
        );
    }

    #[test]
    fn prune_on_missing_dir_is_a_noop_that_creates_nothing() {
        // Husk-guard regression class: pruning must NEVER resurrect (or
        // create) a directory. A missing repo root stays missing.
        let dir = tempfile::tempdir().unwrap();
        let missing = dir.path().join("gone-repo");
        prune_parent_repo(&missing);
        assert!(!missing.exists(), "prune must not create the repo dir");
    }

    #[test]
    fn prune_on_non_repo_dir_creates_no_entries() {
        // Best-effort contract: a non-git dir warns (git fails) but the
        // dir's contents are untouched and nothing new appears — a pruned
        // registration can never re-materialize a worktree dir.
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("keep.txt"), b"data").unwrap();
        prune_parent_repo(dir.path());
        let entries: Vec<_> = std::fs::read_dir(dir.path())
            .unwrap()
            .flatten()
            .map(|e| e.file_name())
            .collect();
        assert_eq!(entries, vec![std::ffi::OsString::from("keep.txt")]);
    }

    #[test]
    fn secs_env_parses_and_defaults() {
        // Good value → parsed; bad/missing → default.
        assert_eq!(parse_secs_env(Some("120"), 86_400), 120);
        assert_eq!(parse_secs_env(Some(" 120 "), 86_400), 120);
        assert_eq!(parse_secs_env(Some("not-a-number"), 86_400), 86_400);
        assert_eq!(parse_secs_env(Some(""), 86_400), 86_400);
        assert_eq!(parse_secs_env(Some("-5"), 86_400), 86_400);
        assert_eq!(parse_secs_env(None, 86_400), 86_400);
    }

    // -----------------------------------------------------------------
    // Phase 4 — coord-absent local backstop sweep.
    // -----------------------------------------------------------------

    #[test]
    fn backstop_ceiling_boundary() {
        let ceiling = DEFAULT_BACKSTOP_MAX_AGE_SECS;
        // Just-under and exactly-at the ceiling → NOT eligible (strictly
        // greater required).
        assert!(!backstop_eligible(ceiling - 1, ceiling, false, false));
        assert!(!backstop_eligible(ceiling, ceiling, false, false));
        // Just-over → eligible.
        assert!(backstop_eligible(ceiling + 1, ceiling, false, false));
    }

    #[test]
    fn backstop_suppressed_once_coord_seen_live() {
        // The monotonic boolean: coord seen live ONCE suppresses the
        // backstop for the whole session, regardless of age.
        let ceiling = DEFAULT_BACKSTOP_MAX_AGE_SECS;
        assert!(!backstop_eligible(ceiling * 10, ceiling, true, false));
    }

    #[test]
    fn backstop_never_deletes_dirty_trees() {
        let ceiling = DEFAULT_BACKSTOP_MAX_AGE_SECS;
        assert!(!backstop_eligible(ceiling * 10, ceiling, false, true));
        // And dirty + coord-live together is doubly ineligible.
        assert!(!backstop_eligible(ceiling * 10, ceiling, true, true));
    }

    #[test]
    fn backstop_dirty_verdict_no_git_is_clean() {
        // A plain leaked dir with no `.git` at all: `git status` fails, but
        // there is nothing to be dirty → Clean (deletable).
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("leftover.txt"), b"x").unwrap();
        assert_eq!(backstop_dirty_verdict(dir.path()), BackstopDirty::Clean);
    }

    #[test]
    fn backstop_dirty_verdict_corrupt_git_skips() {
        // A `.git` dir is PRESENT but empty/corrupt → `git status` fails →
        // CorruptSkip (we can't prove it's clean, so never delete).
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join(".git")).unwrap();
        assert_eq!(
            backstop_dirty_verdict(dir.path()),
            BackstopDirty::CorruptSkip
        );
    }

    #[test]
    fn backstop_env_override_bad_value_falls_back_to_default() {
        // The env plumbing shares parse_secs_env; pin the two defaults.
        assert_eq!(
            parse_secs_env(Some("garbage"), DEFAULT_BACKSTOP_MAX_AGE_SECS),
            14 * 86_400
        );
        assert_eq!(parse_secs_env(None, DEFAULT_PRUNE_INTERVAL_SECS), 86_400);
    }

    #[test]
    fn backstop_sweep_suppressed_when_coord_ever_live() {
        // With coord seen live, the sweep is a pure no-op — safe to call
        // directly in tests (it must return before touching any real root).
        backstop_sweep(true);
    }

    // ── CRITICAL-1 regression: an unreadable tree is never "clean" ──────────
    //
    // The data-loss path these pin: coord issues an armed `Remove`;
    // `execute_pull`'s execution-time re-check calls `worktree_is_dirty`; a
    // concurrent `index.lock` makes `git status` overrun `RECLAIM_CMD_TIMEOUT`
    // and get killed; the pre-review code mapped that to `false`, the `Remove`
    // was NOT skipped, `remove_worktree`'s own bounded `git worktree remove`
    // also degraded, and `std::fs::remove_dir_all` destroyed the WIP.

    /// A `.git`-bearing tree whose `git status` cannot answer must report
    /// DIRTY, so the `Remove` guard skips it.
    ///
    /// The `.git` file points at a directory that does not exist, so real git
    /// exits non-zero — the same `Degraded` arm a killed, timed-out child
    /// takes. Against the pre-review `ProbeOutcome::Degraded(_) => false`
    /// this assertion fails.
    #[test]
    fn an_unreadable_git_bearing_worktree_reads_as_dirty() {
        let dir = tempfile::tempdir().unwrap();
        // Linked-worktree shape: `.git` is a FILE naming an admin dir that
        // isn't there, so `git -C <dir> status` fails instead of walking up.
        std::fs::write(
            dir.path().join(".git"),
            "gitdir: /nonexistent/admin/dir/for/this/test\n",
        )
        .unwrap();

        assert!(
            worktree_is_dirty(dir.path()),
            "a worktree whose `git status` could not answer must NEVER read as \
             clean — that verdict is what authorizes `remove_dir_all`"
        );
    }

    /// The same input through the backstop sweep's verdict: `CorruptSkip`,
    /// never `Clean`.
    #[test]
    fn backstop_refuses_an_unreadable_git_bearing_candidate() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join(".git"),
            "gitdir: /nonexistent/admin/dir/for/this/test\n",
        )
        .unwrap();

        assert_eq!(
            backstop_dirty_verdict(dir.path()),
            BackstopDirty::CorruptSkip
        );
    }

    /// The carve-out must survive the fix: a leaked plain directory with no
    /// `.git` has nothing to lose, so it stays removable. Without this the
    /// fail-closed change would strand every plain leaked dir forever.
    #[test]
    fn a_dir_with_no_git_is_still_removable() {
        let dir = tempfile::tempdir().unwrap();
        assert!(
            !worktree_is_dirty(dir.path()),
            "a directory with no `.git` cannot hold uncommitted work"
        );
        assert_eq!(backstop_dirty_verdict(dir.path()), BackstopDirty::Clean);
    }

    /// The predicate the `Remove` guard actually keys on, stated directly:
    /// only a proven-clean tree authorizes a destructive removal.
    #[test]
    fn only_a_proven_clean_verdict_permits_removal() {
        use super::super::dirty::DirtyVerdict;
        assert!(DirtyVerdict::Clean.permits_removal());
        assert!(!DirtyVerdict::Dirty.permits_removal());
        assert!(!DirtyVerdict::Unknown.permits_removal());
    }

    // --- INV-W4: a `target` sink unlinks every candidate path ------------

    /// INV-W4 on a Tauri worktree: `"target"` unlinks BOTH candidate paths
    /// (so an `exists()` flip between census and execution cannot miss the
    /// junction), all before the removal.
    #[test]
    fn remove_unlinks_tauri_target_junction_before_removal() {
        let dir = tempfile::tempdir().unwrap();
        let wt = dir.path().join("wt");
        std::fs::create_dir_all(wt.join("src-tauri/target")).unwrap();
        let mut i = instr(ReclaimAction::Remove, &["target", "node_modules"], false);
        i.worktree_path = wt.to_string_lossy().into_owned();
        let expected = vec![
            ReclaimStep::UnlinkJunction(wt.join("src-tauri").join("target")),
            ReclaimStep::UnlinkJunction(wt.join("target")),
            ReclaimStep::UnlinkJunction(wt.join("node_modules")),
            ReclaimStep::RemoveWorktree(wt.clone()),
        ];
        assert_eq!(plan_reclaim(&i, true, true), expected);

        // Both paths present: the plan is identical — it does not depend on
        // which one `target_dir_for` would pick.
        std::fs::create_dir_all(wt.join("target")).unwrap();
        assert_eq!(plan_reclaim(&i, true, true), expected);
    }

    // -----------------------------------------------------------------------
    // Plan 2026-11-28-reclaimable-survey-serves-the-reclaim-pollers-last-good-coord-pull
    // -----------------------------------------------------------------------

    fn empty_pull() -> ReclaimPull {
        serde_json::from_value(serde_json::json!({"remove_armed": true}))
            .expect("pull fixture parses")
    }

    /// (6) Every accepted pull is recorded with its taker and key, and the
    /// pull itself is handed back unchanged.
    #[test]
    fn accept_pull_records_the_last_good_pull_with_its_taker() {
        let store = std::sync::RwLock::new(None);
        let dev = Uuid::from_u128(7);
        let now = chrono::Utc::now();

        let (id, pull, taken_at) = accept_pull_into(
            &store,
            dev,
            "https://coord.example.test",
            empty_pull(),
            PullTaker::Poller,
            now,
        );
        assert_eq!(id, dev);
        assert!(pull.remove_armed);
        // The caller gets the SAME timestamp the store recorded.
        assert_eq!(taken_at, now);
        let got = store.read().unwrap().clone().expect("recorded");
        assert_eq!(got.taker, PullTaker::Poller);
        assert_eq!(got.device_id, dev);
        assert_eq!(got.coord_base, "https://coord.example.test");
        assert_eq!(got.taken_at, now);
        assert!(got.pull.remove_armed);

        // A later on-demand pull replaces it, and is labelled as on-demand.
        let later = now + chrono::Duration::seconds(5);
        accept_pull_into(
            &store,
            dev,
            "https://coord.example.test",
            empty_pull(),
            PullTaker::OnDemand,
            later,
        );
        let got = store.read().unwrap().clone().expect("recorded");
        assert_eq!(got.taker, PullTaker::OnDemand);
        assert_eq!(got.taken_at, later);
    }

    /// (6, the process-wide store) `accept_pull` writes what `last_good_pull`
    /// reads.
    #[test]
    fn accept_pull_feeds_last_good_pull() {
        let _lock = LAST_GOOD_PULL_TEST_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        reset_last_good_pull_for_test();
        assert!(last_good_pull().is_none());
        let now = chrono::Utc::now();
        accept_pull(
            Uuid::from_u128(9),
            "https://coord.example.test",
            empty_pull(),
            PullTaker::OnDemand,
            now,
        );
        let got = last_good_pull().expect("recorded");
        assert_eq!(got.taker, PullTaker::OnDemand);
        assert_eq!(got.device_id, Uuid::from_u128(9));
        reset_last_good_pull_for_test();
    }

    /// The poller's timeout: 120 s by default, clamped to 15..=240.
    #[test]
    fn poller_pull_timeout_defaults_to_120s_and_is_clamped() {
        assert_eq!(poller_pull_timeout_from(None), Duration::from_secs(120));
        assert_eq!(
            poller_pull_timeout_from(Some("garbage")),
            Duration::from_secs(120)
        );
        assert_eq!(
            poller_pull_timeout_from(Some("90")),
            Duration::from_secs(90)
        );
        assert_eq!(poller_pull_timeout_from(Some("1")), Duration::from_secs(15));
        assert_eq!(
            poller_pull_timeout_from(Some("9999")),
            Duration::from_secs(240)
        );
        assert_eq!(ON_DEMAND_PULL_TIMEOUT, Duration::from_secs(15));
    }
}

/// Phase 2c (incarnation guard) and Phase 4b (shared-target build signal) of
/// plan `2026-10-14-declared-sibling-worktree-reaped-while-its-allocation-is-held`.
#[cfg(test)]
mod incarnation_and_shared_build_tests {
    use super::*;
    use chrono::{DateTime, Utc};

    const SRC_RECLAIM: &str = include_str!("reclaim.rs");
    const SRC_ON_DEMAND: &str = include_str!("on_demand.rs");

    fn t(s: &str) -> DateTime<Utc> {
        DateTime::parse_from_rfc3339(s).unwrap().with_timezone(&Utc)
    }

    // ---- pure verdict ----------------------------------------------------

    #[test]
    fn verdict_allows_when_everything_matches() {
        let born = "2026-10-14T10:00:00.123456+00:00";
        assert!(incarnation_verdict(Some(born), Some("abc"), Some(t(born)), Some("abc")).is_ok());
    }

    #[test]
    fn verdict_allows_when_both_echoed_none() {
        // Even with unreadable live values: an older coord echoes nothing.
        assert!(incarnation_verdict(None, None, None, None).is_ok());
    }

    #[test]
    fn verdict_refuses_born_mismatch() {
        let r = incarnation_verdict(
            Some("2026-10-14T10:00:00+00:00"),
            None,
            Some(t("2026-10-14T10:00:05+00:00")),
            None,
        );
        assert!(r.unwrap_err().contains("not the incarnation"));
    }

    #[test]
    fn verdict_refuses_head_mismatch() {
        let born = "2026-10-14T10:00:00+00:00";
        assert!(incarnation_verdict(Some(born), Some("aaa"), Some(t(born)), Some("bbb")).is_err());
    }

    #[test]
    fn verdict_refuses_unreadable_live_while_echoed_is_some() {
        let born = "2026-10-14T10:00:00+00:00";
        assert!(incarnation_verdict(Some(born), None, None, None).is_err());
        assert!(incarnation_verdict(None, Some("aaa"), None, None).is_err());
        // An echoed value that does not parse cannot be compared: refuse.
        assert!(incarnation_verdict(Some("garbage"), None, Some(t(born)), None).is_err());
    }

    #[test]
    fn verdict_none_echoed_field_skips_only_that_comparison() {
        let born = "2026-10-14T10:00:00+00:00";
        // born echoed + matching, head not echoed + unreadable: allowed.
        assert!(incarnation_verdict(Some(born), None, Some(t(born)), None).is_ok());
        // head echoed + matching, born not echoed + unreadable: allowed.
        assert!(incarnation_verdict(None, Some("aaa"), None, Some("aaa")).is_ok());
    }

    #[test]
    fn verdict_tolerates_microsecond_truncation_only() {
        let live = t("2026-10-14T10:00:00.1234567+00:00");
        assert!(incarnation_verdict(
            Some("2026-10-14T10:00:00.123456+00:00"),
            None,
            Some(live),
            None
        )
        .is_ok());
        // 2 ms and 5 ms apart must be refused.
        for echoed in [
            "2026-10-14T10:00:00.125457+00:00",
            "2026-10-14T10:00:00.128457+00:00",
        ] {
            assert!(incarnation_verdict(Some(echoed), None, Some(live), None).is_err());
        }
    }

    // ---- real tempdir ----------------------------------------------------

    fn make_checkout(root: &Path, name: &str) -> PathBuf {
        let wt = root.join(name);
        std::fs::create_dir_all(&wt).unwrap();
        std::fs::write(wt.join(".git"), "gitdir: nowhere\n").unwrap();
        wt
    }

    #[test]
    fn birth_time_is_the_gitlink_mtime() {
        let d = tempfile::tempdir().unwrap();
        let wt = make_checkout(d.path(), "wt");
        let when = filetime::FileTime::from_unix_time(1_700_000_000, 0);
        filetime::set_file_mtime(wt.join(".git"), when).unwrap();
        assert_eq!(dir_birth_time(&wt).unwrap().timestamp(), 1_700_000_000);
    }

    #[test]
    fn birth_time_of_an_absent_path_is_none() {
        let d = tempfile::tempdir().unwrap();
        assert!(dir_birth_time(&d.path().join("absent")).is_none());
        // No `.git`: falls back to created() of the directory itself. Some
        // filesystems expose no birth time; then None is a census-time
        // "unknown" (the guard refuses only when a value WAS echoed and the
        // live read fails).
        let fallback = dir_birth_time(d.path());
        assert_eq!(
            fallback.is_some(),
            std::fs::metadata(d.path()).unwrap().created().is_ok()
        );
    }

    #[test]
    fn recreated_directory_within_seconds_is_not_the_judged_incarnation() {
        // Assumption (from the plan, not re-measured here): NTFS name tunneling
        // can give a quickly re-created name its old creation time. The
        // gitlink mtime is a fresh write, so the guard separates incarnations
        // even then. This test pins the mtime-based behavior, not tunneling.
        let d = tempfile::tempdir().unwrap();
        let wt = make_checkout(d.path(), "wt");
        let echoed = dir_birth_time(&wt).unwrap().to_rfc3339();
        assert!(check_incarnation(&wt, Some(&echoed), None).is_ok());

        std::fs::remove_dir_all(&wt).unwrap();
        std::thread::sleep(Duration::from_millis(80));
        let wt2 = make_checkout(d.path(), "wt");
        assert_eq!(wt, wt2);
        assert!(
            check_incarnation(&wt2, Some(&echoed), None).is_err(),
            "a directory re-created at the same path must be refused"
        );
    }

    // ---- all three removal paths use the one guard -----------------------

    fn body_of<'a>(src: &'a str, start_marker: &str, len: usize) -> &'a str {
        let i = src.find(start_marker).expect(start_marker);
        let mut end = (i + len).min(src.len());
        while !src.is_char_boundary(end) {
            end -= 1;
        }
        src.get(i..end).expect("slice")
    }

    #[test]
    fn all_three_removal_paths_call_the_shared_guards() {
        // execute_pull
        let pull = body_of(SRC_RECLAIM, "fn execute_pull(", 6000);
        assert!(pull.contains("check_instruction_incarnation(&wt, instr)"));
        assert!(pull.contains("worktree_is_building(&wt, window)"));
        // backstop
        let backstop = body_of(SRC_RECLAIM, "fn backstop_consider_one(", 3000);
        assert!(backstop.contains("check_incarnation(repo_dir, None, None)"));
        assert!(backstop.contains("probe_building(repo_dir)"));
        // on-demand
        let od = body_of(SRC_ON_DEMAND, "fn execute_targets(", 8000);
        assert!(od.contains("reclaim::check_instruction_incarnation(&path, &instr)"));
        assert!(od.contains("reclaim::probe_building(&path)"));
        assert!(od.contains("head_sha: item.census_head_sha.clone()"));
        assert!(od.contains("dir_created_at: item.census_dir_created_at.clone()"));
        // probe_building / the sibling scan both reach the shared signal
        // through worktree_is_building.
        assert!(body_of(SRC_RECLAIM, "pub(super) fn probe_building(", 300)
            .contains("worktree_is_building"));
        assert!(body_of(SRC_RECLAIM, "fn worktree_is_building(", 1500)
            .contains("shared_build_active_for(agent_dir)"));
    }

    #[test]
    fn instruction_fields_default_to_none_when_absent() {
        let i: ReclaimInstruction = serde_json::from_value(serde_json::json!({
            "worktree_path": "x", "repo": "r", "action": "remove"
        }))
        .unwrap();
        assert!(i.observed_at.is_none() && i.head_sha.is_none() && i.dir_created_at.is_none());
    }

    // ---- Phase 4b: shared-target build signal ----------------------------

    const UUID_A: &str = "01a13e32-3f66-7713-a091-0ffc6ed09951";
    const UUID_B: &str = "11a13e32-3f66-7713-a091-0ffc6ed09951";

    /// `<root>/<uuid>/{repo,sib}` each with a gitlink to `<root>/gitdirs/..`.
    /// Returns (target checkout, sibling checkout, sibling git dir).
    fn allocation(root: &Path, uuid: &str) -> (PathBuf, PathBuf, PathBuf) {
        let agent = root.join(uuid);
        let mk = |name: &str| {
            let wt = agent.join(name);
            std::fs::create_dir_all(&wt).unwrap();
            let gd = root.join("gitdirs").join(format!("{uuid}-{name}"));
            std::fs::create_dir_all(&gd).unwrap();
            std::fs::write(wt.join(".git"), format!("gitdir: {}\n", gd.display())).unwrap();
            (wt, gd)
        };
        let (a, _) = mk("repo");
        let (b, bgd) = mk("sib");
        (a, b, bgd)
    }

    fn write_record(gitdir: &Path, body: &str, age_secs: u64) -> PathBuf {
        let rec = gitdir.join("cargo-verify-last.json");
        std::fs::write(&rec, body).unwrap();
        let when = std::time::SystemTime::now() - Duration::from_secs(age_secs);
        filetime::set_file_mtime(&rec, filetime::FileTime::from_system_time(when)).unwrap();
        rec
    }

    fn building(wt: &Path) -> bool {
        // Zero window: the activity heuristic can never fire, isolating (c).
        worktree_is_building(wt, Duration::ZERO)
    }

    const RUNNING: &str = r#"{"pid":1,"finished_at":null}"#;
    const FINISHED: &str = r#"{"pid":1,"finished_at":"2026-10-14T10:00:00Z"}"#;

    #[test]
    fn fresh_unfinished_record_holds_the_allocation() {
        let d = tempfile::tempdir().unwrap();
        let (a, _b, bgd) = allocation(d.path(), UUID_A);
        assert!(!building(&a), "no record -> not building");
        write_record(&bgd, RUNNING, 5);
        assert!(building(&a), "a build in the SIBLING holds the target");
    }

    #[test]
    fn stale_record_does_not_hold() {
        let d = tempfile::tempdir().unwrap();
        let (a, _b, bgd) = allocation(d.path(), UUID_A);
        write_record(&bgd, RUNNING, 600);
        assert!(!shared_build_active_for_probed(
            a.parent().unwrap(),
            Duration::from_secs(120),
            Duration::from_secs(6 * 3600),
            &|_, _| PidState::Dead
        ));
    }

    #[test]
    fn finished_record_does_not_hold() {
        let d = tempfile::tempdir().unwrap();
        let (a, _b, bgd) = allocation(d.path(), UUID_A);
        write_record(&bgd, FINISHED, 1);
        assert!(!building(&a));
    }

    #[test]
    fn fresh_unparseable_record_fails_closed() {
        let d = tempfile::tempdir().unwrap();
        let (a, _b, bgd) = allocation(d.path(), UUID_A);
        write_record(&bgd, "{not json", 1);
        assert!(building(&a));
    }

    #[test]
    fn fresh_record_in_another_allocation_does_not_hold() {
        let d = tempfile::tempdir().unwrap();
        let (a, _b, _bgd) = allocation(d.path(), UUID_A);
        let (_a2, _b2, other_gd) = allocation(d.path(), UUID_B);
        write_record(&other_gd, RUNNING, 1);
        assert!(!building(&a));
    }

    #[test]
    fn staleness_bound_is_injectable() {
        let d = tempfile::tempdir().unwrap();
        let (a, _b, bgd) = allocation(d.path(), UUID_A);
        write_record(&bgd, RUNNING, 30);
        let agent = a.parent().unwrap();
        let max = Duration::from_secs(6 * 3600);
        let dead = |_: u32, _: Option<&str>| PidState::Dead;
        assert!(shared_build_active_for_probed(
            agent,
            Duration::from_secs(120),
            max,
            &dead
        ));
        assert!(!shared_build_active_for_probed(
            agent,
            Duration::from_secs(10),
            max,
            &dead
        ));
    }

    #[test]
    fn non_session_parent_is_never_scanned() {
        // A sibling-scan worktree at the workspace root: parent is not a uuid dir.
        let d = tempfile::tempdir().unwrap();
        let wt = make_checkout(d.path(), "repo-wt");
        let gd = d.path().join("gd");
        std::fs::create_dir_all(&gd).unwrap();
        std::fs::write(wt.join(".git"), format!("gitdir: {}\n", gd.display())).unwrap();
        write_record(&gd, RUNNING, 1);
        assert!(!building(&wt));
    }

    // ---- pid backstop for mtime-stale unfinished records -----------------

    fn rec_with(gitdir: &Path, pid: u64, age_secs: u64) -> PathBuf {
        let body =
            format!(r#"{{"pid":{pid},"started_at":"2026-10-14T10:00:00Z","finished_at":null}}"#);
        write_record(gitdir, &body, age_secs)
    }

    fn active_with(rec: &Path, state: PidState) -> bool {
        run_record_is_active_with(
            rec,
            Duration::from_secs(120),
            Duration::from_secs(6 * 3600),
            &move |_, _| state,
        )
    }

    #[test]
    fn stale_record_with_live_pid_still_holds() {
        let d = tempfile::tempdir().unwrap();
        let (_a, _b, bgd) = allocation(d.path(), UUID_A);
        let rec = rec_with(&bgd, 4242, 3000);
        assert!(active_with(&rec, PidState::Alive));
    }

    #[test]
    fn stale_record_with_dead_pid_does_not_hold() {
        let d = tempfile::tempdir().unwrap();
        let (_a, _b, bgd) = allocation(d.path(), UUID_A);
        let rec = rec_with(&bgd, 4242, 3000);
        assert!(!active_with(&rec, PidState::Dead));
    }

    #[test]
    fn stale_record_with_unreadable_pid_fails_closed() {
        let d = tempfile::tempdir().unwrap();
        let (_a, _b, bgd) = allocation(d.path(), UUID_A);
        let rec = rec_with(&bgd, 4242, 3000);
        assert!(active_with(&rec, PidState::Unknown));
        // No pid field at all.
        let rec = write_record(&bgd, r#"{"finished_at":null}"#, 3000);
        assert!(run_record_is_active_with(
            &rec,
            Duration::from_secs(120),
            Duration::from_secs(6 * 3600),
            &|_, _| PidState::Dead
        ));
    }

    #[test]
    fn record_older_than_the_ceiling_does_not_hold_even_if_pid_alive() {
        let d = tempfile::tempdir().unwrap();
        let (_a, _b, bgd) = allocation(d.path(), UUID_A);
        let rec = rec_with(&bgd, 4242, 7 * 3600);
        assert!(!active_with(&rec, PidState::Alive));
    }

    #[test]
    fn classify_pid_namespace_choice_is_injectable() {
        // Linux-like (shared namespace): absent => Dead; later-started holder
        // => reused pid => Dead; earlier-started holder => Alive.
        assert_eq!(classify_pid(None, Some(1000), true), PidState::Dead);
        assert_eq!(classify_pid(Some(2000), Some(1000), true), PidState::Dead);
        assert_eq!(classify_pid(Some(900), Some(1000), true), PidState::Alive);
        // Within the reuse slack (60 s after the record) is still Alive;
        // 600 s after it is a reused pid.
        assert_eq!(classify_pid(Some(1060), Some(1000), true), PidState::Alive);
        assert_eq!(classify_pid(Some(1600), Some(1000), true), PidState::Dead);
        assert_eq!(classify_pid(Some(2000), None, true), PidState::Alive);
        // Windows-like (MSYS pid is not a Windows pid): a present process that
        // started later must NOT be Dead; absent is Unknown.
        assert_eq!(classify_pid(Some(2000), Some(1000), false), PidState::Alive);
        assert_eq!(classify_pid(Some(900), Some(1000), false), PidState::Alive);
        assert_eq!(classify_pid(None, Some(1000), false), PidState::Unknown);
    }

    #[test]
    fn real_probe_follows_the_platform_namespace() {
        let me = std::process::id();
        let expect_later = if cfg!(windows) {
            PidState::Alive
        } else {
            PidState::Dead
        };
        assert_eq!(
            probe_record_pid(me, Some("2000-01-01T00:00:00Z")),
            expect_later
        );
        assert_eq!(
            probe_record_pid(me, Some("2100-01-01T00:00:00Z")),
            PidState::Alive
        );
    }

    #[test]
    fn unknown_pid_past_the_ceiling_is_released() {
        let d = tempfile::tempdir().unwrap();
        let (_a, _b, bgd) = allocation(d.path(), UUID_A);
        let rec = rec_with(&bgd, 4242, 7 * 3600);
        assert!(!active_with(&rec, PidState::Unknown));
    }

    #[test]
    fn dead_pid_inside_the_ceiling_is_not_held() {
        let d = tempfile::tempdir().unwrap();
        let (_a, _b, bgd) = allocation(d.path(), UUID_A);
        let rec = rec_with(&bgd, 4242, 1000);
        assert!(!active_with(&rec, PidState::Dead));
    }

    #[test]
    fn ceiling_is_floored_at_the_stale_bound() {
        let d = tempfile::tempdir().unwrap();
        let (_a, _b, bgd) = allocation(d.path(), UUID_A);
        let rec = rec_with(&bgd, 4242, 300);
        // ceiling 10 s < stale 120 s: floored to 120, so a 300 s record is
        // past it and released; a 60 s record is still fresh and held.
        let f = |r: &Path| {
            run_record_is_active_with(
                r,
                Duration::from_secs(120),
                Duration::from_secs(10),
                &|_, _| PidState::Alive,
            )
        };
        assert!(!f(&rec));
        let fresh = rec_with(&bgd, 4242, 60);
        assert!(f(&fresh));
    }

    #[test]
    fn only_a_string_finished_at_counts_as_finished() {
        let d = tempfile::tempdir().unwrap();
        let (a, _b, bgd) = allocation(d.path(), UUID_A);
        for bad in ["false", "0", "\"\"", "[]", "{}", "\"garbage\""] {
            write_record(&bgd, &format!(r#"{{"pid":1,"finished_at":{bad}}}"#), 1);
            assert!(building(&a), "finished_at={bad} must hold");
        }
        write_record(&bgd, FINISHED, 1);
        assert!(!building(&a));
    }

    #[test]
    fn worktree_is_building_holds_on_stale_record_with_live_pid() {
        let d = tempfile::tempdir().unwrap();
        let (a, _b, bgd) = allocation(d.path(), UUID_A);
        // This test process's own pid, started_at in the future => Alive.
        let body = format!(
            r#"{{"pid":{},"started_at":"2100-01-01T00:00:00Z","finished_at":null}}"#,
            std::process::id()
        );
        write_record(&bgd, &body, 3000);
        assert!(building(&a));
    }
}
