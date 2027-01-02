//! Ξ_Worktree census collector (Phase 1, runner side).
//!
//! coord cannot see the operator's Windows disk — it has no host
//! filesystem access. The runner is the only component that can
//! enumerate the on-disk git worktrees, measure their footprint, detect
//! junctioned `node_modules`/`target` dirs (so a 165 GB junctioned
//! `target` costs ~0 to "size" and is attributed to the canonical tree,
//! not the worktree), and read the volume's free space. This module
//! periodically collects that census and POSTs it to coord's
//! `POST /coord/worktree-census/{device_id}` (anonymous, device-keyed — same
//! machine-wide posture as `/coord/trees/upsert`) in bounded CHUNKS as the
//! walk progresses (every `QONTINUI_CENSUS_CHUNK_ROWS` rows or
//! `QONTINUI_CENSUS_CHUNK_SECS` seconds, whichever first) — on a large
//! population a walk takes HOURS, and a single end-of-walk POST left coord
//! with no recent rows (and thus zero actionable reclaim instructions) for
//! the entire walk. Volume reports ride ONLY the final chunk of a walk.
//!
//! ## Free space is DECOUPLED from the walk (disk-monitoring Phase 1)
//!
//! Because volumes rode only the walk's final chunk, "how much disk is left"
//! was sampled once per multi-HOUR walk (one measured at 12.25 h). That is not
//! monitoring. [`spawn_volume_publisher`] therefore samples every mounted
//! volume on its OWN short tick (default 60 s,
//! `QONTINUI_VOLUME_SAMPLE_INTERVAL_SECS`, floored 60 s), publishes it to a
//! process-local cell ([`latest_volume_sample`]) and POSTs a **volumes-only**
//! census body (`worktrees: []`) to the same
//! `POST /coord/worktree-census/{device_id}` endpoint — zero schema change,
//! coord already persists `volumes` and `worktrees` independently.
//!
//! Two invariants govern that publisher (INV-D1 of
//! `plans/2026-08-07-product-disk-monitoring-and-cleanup.md`):
//!
//! 1. **It answers under every condition** — mid-walk, mid-build,
//!    coord-unreachable, cold start, secondary instance. The local sample is
//!    published BEFORE any network attempt, so a telemetry outage costs the
//!    reading nothing, and a failed POST is DROPPED (never retried, never
//!    buffered) exactly like a census chunk.
//! 2. **Absent data is UNKNOWN, never zero.** A probe that returns no volumes
//!    leaves the previous sample in place and logs; it never publishes an
//!    empty "0 bytes free" reading, and a volume reporting `total_bytes == 0`
//!    (no media in the drive) is dropped rather than rendered as full.
//!
//! ## Mirrors the machine-wide pollers, not the per-agent ones
//!
//! Unlike [`crate::dirty_poller`] (per-agent, JWT-gated, one task per
//! allocated agent), the census is **machine-wide**: one task per
//! runner process, keyed by the device's identity from
//! `~/.qontinui/machine.json`. The closest precedent is
//! [`crate::fleet::spawn_tree_publisher`] — same identity source
//! (`device_id` from machine.json), same coord-base resolver
//! (`COORD_HTTP_URL` env → active profile `coord_url`, ws→http), same
//! `tokio::time::interval` + `MissedTickBehavior::Skip` posture, same
//! best-effort "warn and retry next tick, never panic" contract.
//!
//! ## Enumeration
//!
//! For each governed repo root under [`qontinui_root`] (the same parent
//! dir `fleet::tree_publisher` walks), the census finds worktrees three
//! ways and dedups by canonical path:
//!
//! 1. `git -C <canonical> worktree list --porcelain` — git-registered
//!    worktrees (incl. the canonical tree itself).
//! 2. Sibling `<repo>-wt-*` directories in the parent dir — agent /
//!    operator worktrees that may not be registered with the main repo
//!    (e.g. a `git worktree add` from a different checkout, or a manual
//!    clone).
//! 3. Per-repo `.claude/worktrees/*` directories.
//!
//! ## Sizing
//!
//! `node_modules` and the build `target` dir (resolved from the checked-in
//! cargo manifests by [`target_dir_for`]: `<root>/target` for a root
//! `Cargo.toml` — including the runner, whose cargo WORKSPACE is the repo
//! root — `src-tauri/target` only for a Tauri-only layout) are measured with a
//! recursive walk that **skips any reparse point** (junction) — it
//! reports 0 bytes for a junctioned dir and never traverses it. This is
//! the load-bearing safety property: junctioned build dirs (the runner
//! junctions `node_modules`/`dist`/`target` into worktrees to avoid
//! re-downloading/re-compiling) are shared with the canonical tree, so
//! attributing their bytes to the worktree would massively over-count.

use std::collections::{BTreeMap, HashSet};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock, RwLock};
use std::time::{Duration, Instant};

use crate::process_helpers::{run_probe, run_probe_quiet, DegradeReason, ProbeOutcome};

/// Budget for a LOCAL git command inside the census walk (`worktree list`,
/// `status --porcelain`, `rev-parse`, `merge-base`, `cherry`, `symbolic-ref`).
///
/// The walk visits every worktree on the machine and issues several of these
/// per worktree, all on one blocking-pool thread. A healthy call is
/// milliseconds; the hang class is an `index.lock` held by a concurrent git,
/// which clears in seconds when it clears at all. 30s absorbs a busy tree and
/// still guarantees the walk's thread returns.
const CENSUS_GIT_LOCAL_TIMEOUT: Duration = Duration::from_secs(30);

/// Budget for the once-per-repo-per-tick trunk `git fetch`.
///
/// Larger than [`CENSUS_GIT_LOCAL_TIMEOUT`] because this one crosses the
/// network and a legitimate fetch on a repo that has not been refreshed in
/// days can take a while; still far below the 300s census interval, so a
/// wedged remote can never make ticks overlap.
const CENSUS_GIT_FETCH_TIMEOUT: Duration = Duration::from_secs(120);

use serde::Serialize;
use tracing::{debug, info, warn};
use uuid::Uuid;

/// The runner's connected-vs-isolated decision, imported (not re-wrapped)
/// from its single definition in `profiles`.
use qontinui_runner_lib::profiles::connected_coord_base;

use super::canonical_paths::{
    agent_worktree_root, default_canonical_path, path_is_within, SCRIPT_WORKTREE_ROOT_DIRNAME,
};
use super::fs_capacity::{fs_capacity, InodeReading};
use super::temp_volumes::{probe_temp_volumes, TempVolumeReport};
use super::walk_proof::{
    mutant, read_store_ack, ChunkOutcome, WalkComplete, WalkProof, WalkWholeness,
};
use crate::ci_node::admission::MountReading;
// The trunk resolver used to live here, private. It now backs four call sites
// across the binary (this census, the reclaim-safety probe, the fleet tree
// publisher, the build-drift baseline), so it lives in one module instead.
use crate::git_trunk::resolve_trunk_ref;
use qontinui_runner_lib::wedge_diagnostics::spawn_blocking_tracked;

/// Default census cadence — 300s (5 min). The census is a heavy-ish
/// walk (it stats every real file in `node_modules`/`target`), so it
/// runs an order of magnitude slower than the 5s dirty poller and the
/// 30s fleet heartbeat. Override via `QONTINUI_WORKTREE_CENSUS_INTERVAL_SECS`.
const DEFAULT_CENSUS_INTERVAL_SECS: u64 = 300;

/// Default chunk-flush row bound. The walk emits a chunk after this many
/// rows OR after [`DEFAULT_CENSUS_CHUNK_SECS`] seconds, whichever comes
/// first, so coord always holds recent rows for recently-walked paths even
/// while a multi-hour walk is still in flight. Override via
/// `QONTINUI_CENSUS_CHUNK_ROWS`.
const DEFAULT_CENSUS_CHUNK_ROWS: usize = 500;

/// Default chunk-flush time bound (seconds). Override via
/// `QONTINUI_CENSUS_CHUNK_SECS`.
const DEFAULT_CENSUS_CHUNK_SECS: u64 = 60;

/// Default per-chunk POST timeout (seconds). Chunks are bounded (~500 rows)
/// so coord's server-side persist stays well inside this; the old whole-walk
/// POST could exceed its 15s timeout on a 5901-row body. Override via
/// `QONTINUI_CENSUS_POST_TIMEOUT_SECS`.
const DEFAULT_CENSUS_POST_TIMEOUT_SECS: u64 = 30;

fn census_chunk_rows() -> usize {
    std::env::var("QONTINUI_CENSUS_CHUNK_ROWS")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(DEFAULT_CENSUS_CHUNK_ROWS)
        .max(1)
}

fn census_chunk_secs() -> u64 {
    std::env::var("QONTINUI_CENSUS_CHUNK_SECS")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(DEFAULT_CENSUS_CHUNK_SECS)
        .max(1)
}

fn census_post_timeout_secs() -> u64 {
    std::env::var("QONTINUI_CENSUS_POST_TIMEOUT_SECS")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(DEFAULT_CENSUS_POST_TIMEOUT_SECS)
        .max(1)
}

/// Env override (seconds) for the dedicated volume publisher's cadence.
pub const VOLUME_INTERVAL_SECS_ENV: &str = "QONTINUI_VOLUME_SAMPLE_INTERVAL_SECS";

/// Default volume-sample cadence — 60 s (plan D9 `sample_interval_secs`).
/// Three orders of magnitude faster than the walk it was extracted from.
const DEFAULT_VOLUME_INTERVAL_SECS: u64 = 60;

/// Floor for [`VOLUME_INTERVAL_SECS_ENV`], mirroring the orphan reaper's
/// `QONTINUI_ORPHAN_TARGET_INTERVAL_SECS` floored-60s pattern. It equals the
/// default deliberately: the knob exists to make the publisher QUIETER on a
/// machine that wants less telemetry, and can never be used to hammer coord
/// with sub-minute POSTs.
const MIN_VOLUME_INTERVAL_SECS: u64 = 60;

/// Ceiling for [`VOLUME_INTERVAL_SECS_ENV`] — one hour.
///
/// A floor alone only bounds the knob in the direction that costs coord
/// requests. In the other direction it silently DISABLES the feature:
/// `QONTINUI_VOLUME_SAMPLE_INTERVAL_SECS=999999999` is a well-formed `u64`,
/// so it used to be accepted verbatim — monitoring off for 31 years,
/// announced by a single `info!` at boot, with every disk surface rendering
/// `pending`/`stale` forever and nothing anywhere saying the publisher was
/// configured never to run again. An hour is already three orders of
/// magnitude quieter than the default; past that the honest configuration is
/// "don't spawn the publisher", not "spawn one that never ticks".
const MAX_VOLUME_INTERVAL_SECS: u64 = 3600;

/// Compile-time: the default must sit INSIDE the clamp band, or the ordinary
/// unconfigured boot logs a spurious "CLAMPED" warning at every start.
const _: () = assert!(
    MIN_VOLUME_INTERVAL_SECS <= DEFAULT_VOLUME_INTERVAL_SECS
        && DEFAULT_VOLUME_INTERVAL_SECS <= MAX_VOLUME_INTERVAL_SECS,
    "DEFAULT_VOLUME_INTERVAL_SECS must lie within [MIN_VOLUME_INTERVAL_SECS, MAX_VOLUME_INTERVAL_SECS]"
);

/// Resolved volume-sample cadence: env override, clamped to
/// `[MIN_VOLUME_INTERVAL_SECS, MAX_VOLUME_INTERVAL_SECS]`.
fn volume_sample_interval_secs() -> u64 {
    resolve_volume_interval(std::env::var(VOLUME_INTERVAL_SECS_ENV).ok().as_deref())
}

/// PURE resolution of the cadence from a raw env value — unparseable and
/// absent both fall back to the default, and every value is CLAMPED to the
/// floor/ceiling band. Split out because env-driven assertions flake in this
/// crate's test harness (other threads mutate the process environment).
///
/// Clamping is announced at `warn!`: a knob that was silently rewritten is
/// how an operator ends up debugging "the disk panel never updates" against
/// a value they believe is in force.
fn resolve_volume_interval(raw: Option<&str>) -> u64 {
    let requested = raw
        .and_then(|s| s.trim().parse::<u64>().ok())
        .unwrap_or(DEFAULT_VOLUME_INTERVAL_SECS);
    let clamped = requested.clamp(MIN_VOLUME_INTERVAL_SECS, MAX_VOLUME_INTERVAL_SECS);
    if clamped != requested {
        warn!(
            "worktree_census: {VOLUME_INTERVAL_SECS_ENV}={requested}s is outside the supported \
             band [{MIN_VOLUME_INTERVAL_SECS}s, {MAX_VOLUME_INTERVAL_SECS}s] — CLAMPED to \
             {clamped}s. A cadence above the ceiling does not make the publisher quieter, it \
             turns disk monitoring OFF while every surface keeps rendering `pending`."
        );
    }
    clamped
}

/// Minimum spacing between low-disk log emissions from the volume publisher.
/// The publisher ticks every 60 s; the alarm is a LEADING signal, not a
/// heartbeat, and an `error!` per minute for hours during a real disk
/// emergency buries the logs that diagnose it.
const LOW_DISK_LOG_THROTTLE_SECS: u64 = 300;

// ---------------------------------------------------------------------------
// Census-before-reclaim boot ordering (the stale-census husk-guard, R3).
//
// The boot-time reclaim pull must not race ahead of the boot-time census:
// coord's view between the two is whatever the LAST census of the previous
// boot reported, so any worktree deleted while the runner was down generates
// stale instructions for the whole window. The reclaim poller therefore
// gates its FIRST pull of each boot on this signal (with a one-interval
// timeout fallback so a census-disabled config never deadlocks reclaim).
// ---------------------------------------------------------------------------

/// Set once the first census POST of this boot has succeeded (2xx).
static FIRST_CENSUS_POSTED: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

/// Wakes reclaim's boot-ordering wait the moment the flag flips.
static FIRST_CENSUS_NOTIFY: std::sync::OnceLock<tokio::sync::Notify> = std::sync::OnceLock::new();

fn first_census_notify() -> &'static tokio::sync::Notify {
    FIRST_CENSUS_NOTIFY.get_or_init(tokio::sync::Notify::new)
}

/// Record that a census POST landed (called from [`ChunkPoster::post`] on the
/// first 2xx chunk POST of a walk). Chunked emission releases this gate as
/// soon as coord holds SOME rows — the reclaim poller's boot gate only needs
/// "coord has a recent census", not a completed walk.
fn mark_first_census_posted() {
    FIRST_CENSUS_POSTED.store(true, std::sync::atomic::Ordering::Release);
    first_census_notify().notify_waiters();
}

/// Wait up to `timeout` for the first successful census POST of this boot.
/// Returns `true` when a census has been posted (possibly before the call),
/// `false` on timeout (census disabled, no coord configured, or slow walk —
/// the caller proceeds and relies on coord's staleness degrade).
pub(super) async fn wait_first_census_posted(timeout: Duration) -> bool {
    // Register the waiter BEFORE the flag check so a mark between the check
    // and the await can't be missed (Notify::notified buffers a permit only
    // for already-registered waiters via notify_waiters).
    let notified = first_census_notify().notified();
    if FIRST_CENSUS_POSTED.load(std::sync::atomic::Ordering::Acquire) {
        return true;
    }
    tokio::select! {
        _ = notified => true,
        _ = tokio::time::sleep(timeout) => {
            FIRST_CENSUS_POSTED.load(std::sync::atomic::Ordering::Acquire)
        }
    }
}

// ---------------------------------------------------------------------------
// The shared census SNAPSHOT (the on-demand survey's data source).
//
// The census walk ([`build_census_chunked`]) is a MULTI-HOUR walk on a real
// machine: thousands of worktrees under `D:/qontinui-root`, each costing ~7
// `git` subprocess spawns for the worktree plus 3 for its canonical checkout
// (~2s/row measured), plus a recursive file walk of every non-junctioned
// `node_modules`/`target`. Running it INLINE per HTTP request made
// `GET /agent-worktrees/reclaimable` hang for the whole walk — a UI panel's
// primary fetch must never do that.
//
// So the walk publishes here and the on-demand survey READS this snapshot.
// Chunked emission keeps the snapshot PROGRESSIVE: every chunk is upsert-
// merged by `(repo, path)` as the walk advances, and the completed walk then
// REPLACES the whole snapshot (which is what drops rows for paths that
// vanished — chunk merges between completions only ever add/update). A
// snapshot is only ever used for DISPLAY: the survey always reports how old
// it is (`census_age_secs`), and the removal path re-evaluates every runner
// guard against LIVE disk before deleting anything (see
// `on_demand::execute_targets`) — a stale census can never authorize a
// deletion.
// ---------------------------------------------------------------------------

/// The most recent census state. Cheap to clone (the payload is behind an
/// `Arc`) so readers never hold the lock across `await`.
///
/// * `taken_at` — wall-clock time of the NEWEST data merged in: the newest
///   chunk while a walk is in flight, the walk-completion instant otherwise.
///   `census_age_secs` in the survey therefore reflects how recently ANY rows
///   were refreshed, which is the honest freshness signal under chunked
///   emission (individual rows can be older; the removal path re-checks live
///   disk regardless).
/// * `build_ms` — duration of the last COMPLETED walk; `0` when only chunk
///   merges have landed so far this boot (no walk has completed yet).
#[derive(Debug, Clone)]
pub(super) struct CensusSnapshot {
    pub(super) req: Arc<WorktreeCensusReq>,
    pub(super) taken_at: chrono::DateTime<chrono::Utc>,
    pub(super) build_ms: u64,
}

static LATEST_CENSUS: OnceLock<RwLock<Option<CensusSnapshot>>> = OnceLock::new();

/// Wakes survey waiters the moment a new snapshot lands (same idiom as
/// [`FIRST_CENSUS_NOTIFY`], one level up: that one fires on a successful POST,
/// this one on a completed WALK — the survey does not care whether coord
/// accepted the census).
static CENSUS_SNAPSHOT_NOTIFY: OnceLock<tokio::sync::Notify> = OnceLock::new();

/// A census walk is running right now. Guards against piling a second
/// multi-minute disk walk on top of the first (a `?refresh=1` spam, or a
/// periodic tick landing mid-refresh).
static CENSUS_BUILD_ACTIVE: AtomicBool = AtomicBool::new(false);

/// How many census walks this process has STARTED. Purely observational — the
/// regression test asserts the survey does not increment it.
static CENSUS_BUILDS_STARTED: AtomicU64 = AtomicU64::new(0);

fn latest_census_cell() -> &'static RwLock<Option<CensusSnapshot>> {
    LATEST_CENSUS.get_or_init(|| RwLock::new(None))
}

fn snapshot_notify() -> &'static tokio::sync::Notify {
    CENSUS_SNAPSHOT_NOTIFY.get_or_init(tokio::sync::Notify::new)
}

/// The most recent snapshot, or `None` before the first walk of this boot
/// completes. NEVER blocks and NEVER triggers a walk.
pub(super) fn latest_census() -> Option<CensusSnapshot> {
    latest_census_cell()
        .read()
        .ok()
        .and_then(|g| g.as_ref().cloned())
}

/// True while a census walk is in flight.
pub(super) fn census_build_active() -> bool {
    CENSUS_BUILD_ACTIVE.load(Ordering::Acquire)
}

/// Count of census walks STARTED in this process (test observability).
pub(super) fn census_builds_started() -> u64 {
    CENSUS_BUILDS_STARTED.load(Ordering::Acquire)
}

/// Replace the snapshot in `cell` with a COMPLETED walk result. This is the
/// only operation that can DROP rows (paths that vanished since the previous
/// walk) — chunk merges only ever add/update. Cell-parametrized so tests can
/// exercise the replace semantics on a local cell without racing the global.
fn publish_census_to_cell(
    cell: &RwLock<Option<CensusSnapshot>>,
    req: WorktreeCensusReq,
    build_ms: u64,
) -> Arc<WorktreeCensusReq> {
    let arc = Arc::new(req);
    let snapshot = CensusSnapshot {
        req: Arc::clone(&arc),
        taken_at: chrono::Utc::now(),
        build_ms,
    };
    if let Ok(mut g) = cell.write() {
        *g = Some(snapshot);
    }
    arc
}

/// Publish a completed walk and wake every waiter.
fn publish_census(req: WorktreeCensusReq, build_ms: u64) -> Arc<WorktreeCensusReq> {
    let arc = publish_census_to_cell(latest_census_cell(), req, build_ms);
    snapshot_notify().notify_waiters();
    arc
}

/// Build the snapshot that results from upsert-merging `chunk_rows` into
/// `prev`, keyed on `(repo, path)`:
///
/// * a row whose `(repo, path)` already exists is REPLACED in place;
/// * a new `(repo, path)` is appended;
/// * rows of `prev` not mentioned by the chunk are KEPT (vanished paths are
///   only dropped by the complete-walk replace, [`publish_census_to_cell`]);
/// * `volumes` and `build_ms` carry over from `prev` (volumes are refreshed
///   only by a completed walk; `build_ms` stays the last completed walk's
///   duration, `0` before the first completion);
/// * `taken_at` becomes `now` — the newest merged chunk defines snapshot
///   freshness (see [`CensusSnapshot`]).
fn merged_snapshot(
    prev: Option<&CensusSnapshot>,
    chunk_rows: &[WorktreeCensus],
    device_id: Uuid,
    tenant_id: Option<Uuid>,
    now: chrono::DateTime<chrono::Utc>,
) -> CensusSnapshot {
    let (mut worktrees, volumes, build_ms) = match prev {
        Some(p) => (p.req.worktrees.clone(), p.req.volumes.clone(), p.build_ms),
        None => (Vec::new(), Vec::new(), 0),
    };
    for row in chunk_rows {
        match worktrees
            .iter_mut()
            .find(|w| w.repo == row.repo && w.path == row.path)
        {
            Some(existing) => *existing = row.clone(),
            None => worktrees.push(row.clone()),
        }
    }
    CensusSnapshot {
        req: Arc::new(WorktreeCensusReq {
            device_id,
            tenant_id,
            volumes,
            worktrees,
            cargo_locks: None,
            temp_volumes: None,
            walk_complete: None,
        }),
        taken_at: now,
        build_ms,
    }
}

/// Upsert-merge one chunk into `cell` (see [`merged_snapshot`]). No-op on an
/// empty chunk. Cell-parametrized for the same test-isolation reason as
/// [`publish_census_to_cell`].
fn merge_chunk_into_cell(
    cell: &RwLock<Option<CensusSnapshot>>,
    chunk_rows: &[WorktreeCensus],
    device_id: Uuid,
    tenant_id: Option<Uuid>,
) {
    if chunk_rows.is_empty() {
        return;
    }
    if let Ok(mut g) = cell.write() {
        let snap = merged_snapshot(
            g.as_ref(),
            chunk_rows,
            device_id,
            tenant_id,
            chrono::Utc::now(),
        );
        *g = Some(snap);
    }
}

/// Merge one chunk into the shared snapshot and wake survey waiters, so the
/// on-demand survey improves continuously while a walk is in flight instead
/// of being all-or-nothing.
fn merge_chunk_into_latest(
    chunk_rows: &[WorktreeCensus],
    device_id: Uuid,
    tenant_id: Option<Uuid>,
) {
    if chunk_rows.is_empty() {
        return;
    }
    merge_chunk_into_cell(latest_census_cell(), chunk_rows, device_id, tenant_id);
    snapshot_notify().notify_waiters();
}

/// Test-only publisher so the survey's cache path is exercisable without a
/// multi-minute disk walk.
#[cfg(test)]
pub(super) fn publish_census_for_test(req: WorktreeCensusReq) {
    publish_census(req, 0);
}

// ---------------------------------------------------------------------------
// Chunked emission — the walk hands out bounded chunks as it progresses.
//
// The walk is a synchronous multi-hour function on the blocking pool; chunks
// travel over a tokio unbounded mpsc channel (the sync side's `send` never
// blocks and needs no runtime), and the async side of `build_and_publish`
// drains the channel concurrently with the walk: each chunk is upsert-merged
// into `LATEST_CENSUS` and POSTed to coord. Failed POSTs are dropped, not
// retried — the next walk re-observes every path, and per-row freshness on
// the coord side means a dropped chunk only leaves that slice unactionable
// until the next pass. The channel is bounded in practice by the walk's total
// row count (rows are small; the walk itself is the rate limiter).
// ---------------------------------------------------------------------------

/// One bounded slice of a census walk.
struct CensusChunk {
    rows: Vec<WorktreeCensus>,
    /// `Some` ONLY on the final chunk of a walk. Volumes are deliberately
    /// withheld from intermediate chunks: coord's `worktree_volume` table has
    /// no retention prune, so per-chunk volume rows would bloat it (~12k rows
    /// already).
    volumes: Option<Vec<VolumeReport>>,
    /// `Some` ONLY on the final chunk: whether the walk read everything it
    /// looked at.
    wholeness: Option<WalkWholeness>,
}

/// Accumulates rows and flushes a chunk after `max_rows` rows OR `max_age`
/// since the oldest buffered row, whichever comes first. Pure bookkeeping —
/// the injected `now` makes the time bound unit-testable.
struct Chunker {
    max_rows: usize,
    max_age: Duration,
    buf: Vec<WorktreeCensus>,
    oldest_buffered_at: Option<Instant>,
}

impl Chunker {
    fn new(max_rows: usize, max_age: Duration) -> Self {
        Self {
            max_rows: max_rows.max(1),
            max_age,
            buf: Vec::new(),
            oldest_buffered_at: None,
        }
    }

    /// Push one row; returns a full chunk when a bound is hit.
    fn push_at(&mut self, row: WorktreeCensus, now: Instant) -> Option<Vec<WorktreeCensus>> {
        if self.buf.is_empty() {
            self.oldest_buffered_at = Some(now);
        }
        self.buf.push(row);
        let age_hit = self
            .oldest_buffered_at
            .is_some_and(|t| now.duration_since(t) >= self.max_age);
        if self.buf.len() >= self.max_rows || age_hit {
            self.oldest_buffered_at = None;
            Some(std::mem::take(&mut self.buf))
        } else {
            None
        }
    }

    fn push(&mut self, row: WorktreeCensus) -> Option<Vec<WorktreeCensus>> {
        self.push_at(row, Instant::now())
    }

    /// Drain whatever is buffered (the final, possibly-empty partial chunk).
    fn take_remainder(&mut self) -> Vec<WorktreeCensus> {
        self.oldest_buffered_at = None;
        std::mem::take(&mut self.buf)
    }
}

/// Sync-side emitter the walk drives: rows in, [`CensusChunk`]s out on the
/// channel. Send failures (receiver dropped) are ignored — the walk finishes
/// and its complete result is still returned to the caller.
struct ChunkEmitter {
    chunker: Chunker,
    tx: tokio::sync::mpsc::UnboundedSender<CensusChunk>,
}

impl ChunkEmitter {
    fn new(chunker: Chunker, tx: tokio::sync::mpsc::UnboundedSender<CensusChunk>) -> Self {
        Self { chunker, tx }
    }

    fn on_row(&mut self, row: WorktreeCensus) {
        if let Some(rows) = self.chunker.push(row) {
            let _ = self.tx.send(CensusChunk {
                rows,
                volumes: None,
                wholeness: mutant("every_chunk_declares").then(WalkWholeness::default),
            });
        }
    }

    /// Emit the final chunk: the buffered remainder plus the walk's volume
    /// reports and wholeness (the ONLY chunk that carries either).
    fn finish(mut self, volumes: Vec<VolumeReport>, wholeness: WalkWholeness) {
        let rows = self.chunker.take_remainder();
        let _ = self.tx.send(CensusChunk {
            rows,
            volumes: Some(volumes),
            wholeness: Some(wholeness),
        });
    }
}

/// Async-side chunk POSTer. Built once per walk; `dest` is `None` when no
/// coord base is configured (chunks then only feed the local snapshot).
struct ChunkPoster {
    dest: Option<(reqwest::Client, String)>,
    device_id: Uuid,
    /// `machine.json`'s default as read at walk start. NOT a scope: whether
    /// this device can present it is re-decided on every send
    /// ([`census_tenant_scope`]), because a walk runs for hours and the cached
    /// volumes poster for the process's life — a scope frozen at construction
    /// would keep declaring a tenant after its slot died, or keep declaring
    /// nothing after the refresher minted one.
    tenant_id: Option<Uuid>,
    posted: u32,
    failed: u32,
    /// What this walk can prove to coord. Its clock starts when the poster is
    /// built, so a walk's poster is built BEFORE the walk ([`stream_walk`]).
    /// The cached volumes poster never consults it.
    proof: WalkProof,
}

/// The scope a census walk declares: the device default (`machine.json`'s
/// `active_tenant_id`), `Owned` only when this device can present that
/// tenant's credential.
///
/// Ungated, a default naming a tenant with no usable slot was declared in the
/// body while the bearer lookup found nothing, so the POST went out
/// unauthenticated under that tenant's id (`/coord/worktree-census/:device_id`
/// is on coord's anonymous-mutating census). The same rule `fleet.rs`'s
/// pull-decision and `repo_tenant` already apply, through the same gated
/// constructor (plan
/// `2026-09-10-session-and-device-default-body-tenants-bypass-the-usable-binding-gate`).
fn census_tenant_scope(
    tenant_id: Option<Uuid>,
    device_is_bound_to: &dyn Fn(&Uuid) -> bool,
) -> crate::auth::TenantScope {
    crate::auth::TenantScope::for_bound_device_default(tenant_id, device_is_bound_to)
}

/// Decide a census body's scope at send time and make the body agree with it:
/// the declared `tenant_id` is exactly what the returned scope presents.
fn scope_census_body(
    mut body: WorktreeCensusReq,
    device_is_bound_to: &dyn Fn(&Uuid) -> bool,
) -> (WorktreeCensusReq, crate::auth::TenantScope) {
    let scope = census_tenant_scope(body.tenant_id, device_is_bound_to);
    body.tenant_id = scope.declared_tenant();
    (body, scope)
}

impl ChunkPoster {
    fn new(device_id: Uuid, tenant_id: Option<Uuid>) -> Self {
        Self {
            dest: Self::resolve_dest(device_id),
            device_id,
            tenant_id,
            posted: 0,
            failed: 0,
            proof: WalkProof::begin(),
        }
    }

    /// Where this walk's chunks go, or `None` when they only feed the local
    /// snapshot.
    ///
    /// ## The instance guard lives HERE, not only on the periodic spawn
    ///
    /// [`spawn_census`] refuses to start the periodic walk on a secondary,
    /// but that is a COST decision (don't burn a multi-hour machine-wide walk
    /// you cannot contribute), and it does not cover every walk trigger:
    /// [`spawn_census_rebuild`] — the survey endpoint's `?refresh=1` — reaches
    /// [`build_and_publish`] directly, so a secondary asked to refresh would
    /// still POST the machine's whole worktree inventory under the shared
    /// `device_id`. That is the same last-writer-wins clobber the periodic
    /// guard was added to prevent, by another route.
    ///
    /// So the IDENTITY rule is pinned at the single place a census leaves this
    /// process. Every present and future walk trigger routes through here, and
    /// a secondary still gets a local snapshot to serve its own survey from —
    /// it just never speaks for the machine. This is `fleet.rs`'s own stated
    /// lesson applied to the walk: a rule keyed in one place gets missed by the
    /// next mechanism that needs it.
    fn resolve_dest(device_id: Uuid) -> Option<(reqwest::Client, String)> {
        if !runs_machine_census() {
            debug!(
                "worktree_census: SECONDARY instance — walking for the local snapshot only, \
                 not POSTing the machine's inventory (see `fleet::machine_state_publish_allowed`)"
            );
            return None;
        }
        match connected_coord_base() {
            None => {
                debug!(
                    "worktree_census: runner is ISOLATED (no coord configured, not a \
                     hosted tier) — census chunks will not be POSTed"
                );
                None
            }
            Some(base) => {
                let url = format!(
                    "{}/coord/worktree-census/{}",
                    base.trim_end_matches('/'),
                    device_id
                );
                match reqwest::Client::builder()
                    .timeout(Duration::from_secs(census_post_timeout_secs()))
                    .build()
                {
                    Ok(client) => Some((client, url)),
                    Err(e) => {
                        warn!(
                            "worktree_census: build census http client: {e} — chunk POSTs disabled for this walk"
                        );
                        None
                    }
                }
            }
        }
    }

    /// POST one chunk to coord. Best-effort: failures are counted, warned,
    /// and DROPPED (never retried, never buffered) — the walk continues and
    /// the next walk re-observes the slice.
    async fn post(&mut self, chunk: CensusChunk) {
        // An intermediate chunk is only ever emitted full, but guard anyway.
        // The FINAL chunk (volumes: Some) is always POSTed even when empty —
        // an empty walk still tells coord "this device censused" and releases
        // the R3 boot gate, matching the pre-chunking behavior.
        if chunk.volumes.is_none() && chunk.rows.is_empty() {
            return;
        }
        let volumes = chunk.volumes.unwrap_or_default();
        let walk_complete = chunk
            .wholeness
            .and_then(|w| self.proof.declare(&w, census_post_timeout_secs()));
        let body = WorktreeCensusReq {
            walk_complete,
            ..self.body(volumes, chunk.rows, None)
        };
        let outcome = self.send(body, true).await;
        self.proof.record(outcome);
    }

    /// The raw census body this poster sends: it carries `machine.json`'s
    /// default as `tenant_id`, which [`ChunkPoster::send`] then gates through
    /// [`scope_census_body`] (rewritten to the presentable value, or dropped).
    /// Leaving it `None` here would make every send `TenantScope::Device` and
    /// present the DEFAULT binding for this machine's tenant.
    fn body(
        &self,
        volumes: Vec<VolumeReport>,
        worktrees: Vec<WorktreeCensus>,
        cargo_locks: Option<Vec<super::cargo_locks::CargoLockItem>>,
    ) -> WorktreeCensusReq {
        WorktreeCensusReq {
            device_id: self.device_id,
            tenant_id: self.tenant_id,
            volumes,
            worktrees,
            cargo_locks,
            temp_volumes: None,
            walk_complete: None,
        }
    }

    /// The volumes-only body: [`ChunkPoster::body`] plus the temp mounts, which
    /// only this body carries.
    fn volumes_body(
        &self,
        volumes: Vec<VolumeReport>,
        temp_volumes: Option<Vec<TempVolumeReport>>,
        cargo_locks: Option<Vec<super::cargo_locks::CargoLockItem>>,
    ) -> WorktreeCensusReq {
        WorktreeCensusReq {
            temp_volumes,
            walk_complete: mutant("volumes_declare").then_some(WalkComplete { elapsed_secs: 1 }),
            ..self.body(volumes, Vec::new(), cargo_locks)
        }
    }

    /// POST a **volumes-only** body (`worktrees: []`) — the decoupled
    /// free-space sample, on its own 60 s tick rather than once per
    /// multi-hour walk. Same endpoint, same auth, same drop-on-failure
    /// posture as a census chunk.
    ///
    /// It deliberately does **not** release the R3 census-before-reclaim boot
    /// gate: this body carries no worktree rows, so coord's worktree view is
    /// exactly as stale after it as before, and letting a 60 s volume POST
    /// open the gate would hand the reclaim poller the previous boot's stale
    /// census — precisely the husk-creating race the gate exists to prevent.
    async fn post_volumes(
        &mut self,
        volumes: Vec<VolumeReport>,
        temp_volumes: Option<Vec<TempVolumeReport>>,
        cargo_locks: Option<Vec<super::cargo_locks::CargoLockItem>>,
    ) {
        // DEFENSIVE, not a live path: the only caller
        // ([`sample_and_publish_volumes`]) already returns on an empty probe,
        // so this branch is currently unreachable. It is kept because the
        // property it enforces is a wire invariant, not a caller detail —
        // nothing measured ⇒ nothing to say, since an empty `volumes` array is
        // indistinguishable on the wire from "this machine has 0 volumes",
        // which is the fabricated absence invariant 2 forbids. A future second
        // caller inherits the rule instead of re-deriving it.
        if volumes.is_empty() {
            return;
        }
        let body = self.volumes_body(volumes, temp_volumes, cargo_locks);
        self.send(body, false).await;
    }

    /// The single wire send. `release_boot_gate` is `true` only for bodies
    /// that actually refresh coord's WORKTREE view (census chunks) — see
    /// [`ChunkPoster::post_volumes`]. Returns what is known about the body's
    /// fate at coord: a 2xx alone does not say it was stored.
    async fn send(&mut self, body: WorktreeCensusReq, release_boot_gate: bool) -> ChunkOutcome {
        let Some((client, url)) = &self.dest else {
            return ChunkOutcome::NotSent;
        };
        let (body, scope) = scope_census_body(body, &crate::auth::device_holds_usable_binding);
        // Tenant-scoped: when the body declares `tenant_id` the scope is
        // `Owned` and the bearer comes from THAT binding's slot. An unbacked
        // default declares nothing and is `Unbacked`: it presents no
        // credential at all, never the default binding's.
        //
        // `scope` is [`census_tenant_scope`], decided for THIS send:
        // `machine.json`'s default, `Owned` only when this device can present
        // it, and the body's `tenant_id` rewritten from the same value. A
        // machine that names no default is `Device`, not `Unresolved` (the
        // same split `session::tenant_pin::TenantPin` draws), so its absence
        // must NOT arm the D2 degrade — the census is this device's own view
        // of itself.
        match crate::auth::attach_device_auth_for(client.post(url).json(&body), scope)
            .send()
            .await
        {
            Ok(resp) if resp.status().is_success() => {
                self.posted += 1;
                // R3 boot ordering: the first successful chunk POST of this
                // boot releases the reclaim poller's census-before-reclaim
                // gate — coord holds rows from that moment on. A volumes-only
                // POST refreshes no worktree row and therefore never opens it.
                if release_boot_gate {
                    mark_first_census_posted();
                }
                debug!(
                    "worktree_census: chunk posted ({} rows, {} volumes)",
                    body.worktrees.len(),
                    body.volumes.len()
                );
                let outcome = match resp.bytes().await {
                    Ok(ack) => read_store_ack(&ack),
                    Err(_) => ChunkOutcome::Unconfirmed,
                };
                if outcome == ChunkOutcome::NotStored {
                    warn!(
                        "worktree_census: coord accepted a chunk POST {url} but did not store it"
                    );
                }
                outcome
            }
            Ok(resp) => {
                self.failed += 1;
                let status = resp.status();
                let text = resp.text().await.unwrap_or_default();
                let excerpt: String = text.chars().take(200).collect();
                warn!(
                    "worktree_census: coord returned {status} for chunk POST {url}: {excerpt} — dropping chunk, walk continues"
                );
                ChunkOutcome::SendFailed
            }
            Err(e) => {
                self.failed += 1;
                warn!("worktree_census: chunk POST {url}: {e} — dropping chunk, walk continues");
                ChunkOutcome::SendFailed
            }
        }
    }
}

/// What one call to [`build_and_publish`] did.
pub(super) enum BuildOutcome {
    /// A walk ran and its result is now the published snapshot.
    Built(Arc<WorktreeCensusReq>),
    /// Another walk was already in flight — deliberately did NOT start a
    /// second one.
    AlreadyRunning,
    /// Identity / workspace root unresolvable; nothing to census.
    Skipped,
}

/// Run the census walk once (on the blocking pool), stream its chunks to
/// `LATEST_CENSUS` + coord as they are produced, and publish the complete
/// snapshot at the end.
///
/// This is the ONLY place a walk is started, so the "at most one walk at a
/// time" invariant holds for the periodic tick and the explicit refresh
/// alike. Both walk triggers therefore POST chunks: a refresh-triggered walk
/// feeding coord matters on huge populations, where a walk can outlast many
/// periodic intervals (the periodic tick just sees `AlreadyRunning`).
pub(super) async fn build_and_publish() -> Result<BuildOutcome, String> {
    if CENSUS_BUILD_ACTIVE
        .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
        .is_err()
    {
        debug!("worktree_census: a census walk is already in flight — not starting a second");
        return Ok(BuildOutcome::AlreadyRunning);
    }
    // Resolve identity + root up front (cheap file reads) so a skip releases
    // the guard immediately and never spawns a walk.
    let Some(device_id) = load_device_id() else {
        CENSUS_BUILD_ACTIVE.store(false, Ordering::Release);
        debug!(
            "worktree_census: ~/.qontinui/machine.json missing or device_id unparseable — skipping"
        );
        return Ok(BuildOutcome::Skipped);
    };
    let Some(root) = qontinui_root() else {
        CENSUS_BUILD_ACTIVE.store(false, Ordering::Release);
        debug!("worktree_census: no qontinui-root dir resolved — skipping");
        return Ok(BuildOutcome::Skipped);
    };
    let tenant_id = resolve_tenant_id();

    CENSUS_BUILDS_STARTED.fetch_add(1, Ordering::AcqRel);
    let started = Instant::now();
    let mut poster = ChunkPoster::new(device_id, tenant_id);
    let built = stream_walk(&mut poster, root, |rows| {
        merge_chunk_into_latest(rows, device_id, tenant_id)
    })
    .await;
    CENSUS_BUILD_ACTIVE.store(false, Ordering::Release);
    let build_ms = started.elapsed().as_millis() as u64;
    let req = built?;
    info!(
        "worktree_census: census walk completed in {}ms ({} worktrees, {} volumes; {} chunk POSTs ok, {} failed; {})",
        build_ms,
        req.worktrees.len(),
        req.volumes.len(),
        poster.posted,
        poster.failed,
        poster.proof.summary()
    );
    Ok(BuildOutcome::Built(publish_census(req, build_ms)))
}

/// Run one walk of `root` and POST its chunks as they are produced, handing
/// each chunk's rows to `on_rows` first.
///
/// Takes a poster that is already built: building it starts the walk proof's
/// clock, and a clock started after the walk would understate its age.
///
/// The walk stats real files under every worktree's node_modules/target and
/// shells out to git — a synchronous multi-HOUR disk walk on large
/// populations. It runs on the blocking pool so the shared fleet-publishers
/// runtime's async worker isn't pinned for the duration (the starvation class
/// PR #391 isolated the heartbeat from), and its chunks drain here
/// concurrently.
async fn stream_walk(
    poster: &mut ChunkPoster,
    root: PathBuf,
    on_rows: impl Fn(&[WorktreeCensus]),
) -> Result<WorktreeCensusReq, String> {
    let (device_id, tenant_id) = (poster.device_id, poster.tenant_id);
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<CensusChunk>();
    let walker =
        spawn_blocking_tracked(move || build_census_chunked(&root, device_id, tenant_id, tx));
    // Ends when the walker drops `tx` (completion or panic).
    while let Some(chunk) = rx.recv().await {
        on_rows(&chunk.rows);
        poster.post(chunk).await;
    }
    walker
        .await
        .map_err(|e| format!("census walk panicked: {e}"))
}

/// Kick a census walk in the BACKGROUND (the `?refresh=1` path). Returns
/// `true` when a new walk was started, `false` when one was already running.
/// Never awaits the walk — the caller must stay bounded.
pub(super) fn spawn_census_rebuild() -> bool {
    // An explicit refresh asks for fresh numbers, so no memoised size may
    // answer it — cleared BEFORE the active-walk check, because a refresh that
    // joins a walk already running is answered by that walk's snapshot. Rows
    // that walk had already sized keep the sizes it gave them.
    super::census_size_memo::clear();
    if census_build_active() {
        return false;
    }
    tokio::spawn(async {
        if let Err(e) = build_and_publish().await {
            warn!("worktree_census: on-demand refresh failed: {e}");
        }
    });
    true
}

/// Wait up to `timeout` for a snapshot strictly newer than `after`
/// (`after: None` ⇒ any snapshot at all). Returns `None` on timeout — the
/// caller then degrades to whatever [`latest_census`] holds, or to an honest
/// "census not ready yet" state. NEVER starts a walk.
pub(super) async fn wait_for_census_after(
    after: Option<chrono::DateTime<chrono::Utc>>,
    timeout: Duration,
) -> Option<CensusSnapshot> {
    let fresh_enough = |s: &CensusSnapshot| after.is_none_or(|prev| s.taken_at > prev);
    let deadline = Instant::now() + timeout;
    loop {
        // Register the waiter BEFORE reading, so a publish between the read
        // and the await cannot be missed.
        let notified = snapshot_notify().notified();
        if let Some(s) = latest_census() {
            if fresh_enough(&s) {
                return Some(s);
            }
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return latest_census().filter(fresh_enough);
        }
        tokio::select! {
            _ = notified => {}
            _ = tokio::time::sleep(remaining) => {
                return latest_census().filter(fresh_enough);
            }
        }
    }
}

/// Windows reparse-point attribute bit (`FILE_ATTRIBUTE_REPARSE_POINT`).
/// A junction (and a symlink) sets this in the file attributes returned
/// by `symlink_metadata`. Defined locally so the check needs no winapi
/// binding — `std::os::windows::fs::MetadataExt::file_attributes`
/// surfaces the raw DWORD.
#[cfg(windows)]
const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;

/// Windows directory attribute bit (`FILE_ATTRIBUTE_DIRECTORY`). Set on a
/// DIRECTORY reparse point (a junction, a `mklink /D` symlink) and clear on
/// a FILE symlink — the one bit that tells those apart, since
/// `FileType::is_dir` reports `false` for every reparse point and
/// `FileType::is_symlink` reports `true` for all three. [`remove_link`]
/// dispatches on it because the two removal calls each refuse the other's
/// shape.
#[cfg(windows)]
const FILE_ATTRIBUTE_DIRECTORY: u32 = 0x10;

// ---------------------------------------------------------------------------
// Wire types — coord deserializes these. Field names/shape are the
// contract documented in the Phase 1 plan.
// ---------------------------------------------------------------------------

/// Free-space report for one volume.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct VolumeReport {
    /// The volume's identity: the drive letter with a trailing colon (`"D:"`)
    /// when the mount IS a drive root, else the MOUNT POINT itself
    /// (`"D:/data"` for a volume mounted into a folder, `"/mnt/data"` on
    /// POSIX). See [`volume_key`] for why the drive letter alone is not a
    /// usable key.
    pub volume: String,
    /// The drive letter the volume is reachable under, when it has one. A
    /// LABEL, not the key: a folder-mounted volume shares its parent's letter,
    /// so keying on this collapses distinct volumes into one.
    ///
    /// Skipped on the wire when absent so POSIX bodies are byte-identical to
    /// the pre-existing contract; coord's `VolumeItem` ignores unknown fields.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub drive_letter: Option<String>,
    pub total_bytes: u64,
    pub free_bytes: u64,
    /// `sysinfo::Disk::is_removable()` for the volume — per-OS, see
    /// [`MountReading::removable`] (on Linux a USB SSD counts). The low-disk
    /// alarm skips a removable volume the runner does not use; see
    /// [`low_disk_alarms`].
    ///
    /// Skipped on the wire when `false`, so a body with no removable volume is
    /// byte-identical to the pre-existing contract; coord's `VolumeItem`
    /// ignores unknown fields until it learns to read this one.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub removable: bool,
    /// `sysinfo::Disk::is_read_only()` for the volume — see
    /// [`MountReading::read_only`]. The low-disk alarm never speaks for a
    /// read-only volume; see [`low_disk_alarms`].
    ///
    /// ALWAYS serialized, `false` included — unlike `removable`. Coord reads
    /// this as three-valued: an ABSENT key means a runner build that does not
    /// publish it, so "unknown", never "writable" (plan
    /// `2026-11-03-devops-headroom-grades-read-only-and-esp-volumes-against-the-disk-floor`
    /// D3). Skipping `false` would make every writable volume read unknown.
    pub read_only: bool,
    /// The inode pair, or `null`s with the reason it is unknown. The wire
    /// contract is on [`InodeReading`]; coord ignores the keys until it learns
    /// to read them.
    #[serde(flatten)]
    pub inodes: InodeReading,
}

/// Census row for one worktree.
#[derive(Debug, Clone, Serialize)]
pub struct WorktreeCensus {
    /// Basename of the main repo (e.g. `qontinui-runner`).
    pub repo: String,
    /// Absolute path to the worktree dir.
    pub path: String,
    pub branch: Option<String>,
    pub head_sha: Option<String>,
    /// `now - committer-time-of-HEAD`, in seconds. `None` on an unborn
    /// HEAD or when `git log` fails.
    pub head_age_secs: Option<i64>,
    pub is_dirty: bool,

    /// Whether [`Self::is_dirty`] is a MEASUREMENT or a fail-closed default.
    ///
    /// `is_dirty` is a `bool` on a wire that cannot carry `null` (see its
    /// probe below), so an unreadable tree publishes `true` — the same value
    /// a tree full of real WIP publishes. That is the right call for the
    /// gate, and the wrong one for every consumer that has to *describe* the
    /// row: coord's G1 defers on either, but the runner's own orphan report
    /// renders `--resume` and `git stash apply` lines beside a "this tree
    /// holds uncommitted work" sentence, and for an unreadable tree that
    /// sentence is a fabrication.
    ///
    /// * `true`  — the verdict is FOUNDED, and `is_dirty` means what it says.
    ///   Two paths reach it: `git status --porcelain` answered
    ///   ([`super::dirty::DirtyVerdict::Clean`] or `Dirty`), **or** the probe
    ///   degraded on a directory measured to have no `.git` at all
    ///   (`GitPresence::Absent`), where `is_dirty = false` is precisely what
    ///   that absence establishes — there is no repository here to hold work.
    ///   The field is founded on the VERDICT's footing, not on which child
    ///   process ran: founding it on the subprocess would sort every
    ///   `.git`-less directory into the unreadable population and make the
    ///   reclaimable backlog unreclaimable, on the strength of a signal
    ///   saying "unreadable" about a directory we read fine.
    /// * `false` — the probe DEGRADED on a tree whose `.git` is present or
    ///   undeterminable ([`super::dirty::DirtyVerdict::Unknown`]); `is_dirty`
    ///   is `true` only because "not provably clean" fails closed.
    ///
    /// **Additive on the wire, and verified so.** coord's ingest DTO
    /// (`qontinui-coord/crates/coord/src/worktree_census.rs`,
    /// `struct WorktreeItem`) has no field by this name and — unlike
    /// `fleet_policy`, `diagnose`, `agent_registry` and the other coord DTOs
    /// that opt in — carries NO `#[serde(deny_unknown_fields)]`. serde's
    /// default is to ignore keys it does not know, so today's coord accepts a
    /// runner that sends this and persists exactly what it always did. Nothing
    /// on the coord side has to ship first; the consumer that actually needs
    /// the distinction is runner-local (the WIP orphan report in
    /// [`super::on_demand`]). Should coord ever adopt the field, it must be
    /// `#[serde(default)]` with a MISSING value read as UNKNOWN — an old
    /// runner omits it, and `false`-by-default would be the honest reading of
    /// that silence.
    pub is_dirty_known: bool,

    pub nm_present: bool,
    pub nm_is_junction: bool,
    /// Real (non-junction) bytes of `node_modules`. 0 when junctioned or
    /// absent. APPARENT size: a file hardlinked from the pnpm store counts in
    /// full here though removing the tree frees none of it.
    pub nm_bytes: u64,
    /// The bytes removing `node_modules` frees: each inode once, and an inode
    /// still linked from outside the tree (the pnpm content-addressed store)
    /// not at all. `Some(0)` when junctioned or absent. `None` = UNKNOWN —
    /// off unix (no link count in the directory record), or the tree could
    /// not be read in full.
    /// Additive on the wire: coord's `WorktreeItem` ignores unknown keys, and
    /// any coord adoption must be `#[serde(default)]` reading a missing value
    /// as UNKNOWN. Plan
    /// `2026-11-22-worktree-census-counts-hardlinked-pnpm-store-bytes-as-reclaimable`.
    pub nm_exclusive_bytes: Option<u64>,

    pub target_present: bool,
    pub target_is_junction: bool,
    /// Real (non-junction) bytes of the build `target` dir. 0 when
    /// junctioned or absent. APPARENT size: an in-tree hardlink pair (a cargo
    /// uplift) counts twice.
    pub target_bytes: u64,
    /// The bytes removing the build `target` dir frees, measured as
    /// [`nm_exclusive_bytes`](Self::nm_exclusive_bytes) is: an in-tree
    /// hardlink pair counts once. Same `Some(0)` / `None` reading.
    pub target_exclusive_bytes: Option<u64>,

    /// Run-provenance (plan `2026-08-16-plan-corpus-authority-and-run-
    /// provenance`, Phase 1): the **effective** cargo target directory this
    /// worktree's builds resolve to, as an absolute forward-slashed path.
    /// See [`resolve_build_target`] for the exact precedence and for the
    /// cases that deliberately emit `None`.
    ///
    /// `None` = NOT OBSERVED, never "no build target". The consumer is a
    /// deletion engine, so a wrong attribution is strictly worse than a
    /// null and every unresolvable input takes the `None` arm.
    ///
    /// Persisted as `coord.worktree_census.build_target_dir TEXT NULL` (web
    /// migration `runprov_01_worktree_census_build_target`). Optional on the
    /// wire — an old runner omits it and coord reads NULL.
    pub build_target_dir: Option<String>,

    /// Run-provenance: the shared build-pool slot identifier
    /// [`build_target_dir`](Self::build_target_dir) belongs to — the bare slot
    /// name (`"slot-2"`, `"lkg"`), NOT the whole `target-pool/slot-2` path.
    /// `None` whenever the target dir is not inside a `target-pool/` (an
    /// in-tree `target/`, a `target-agent/`, an ad-hoc out-of-tree cache) —
    /// a slot is NEVER synthesised for a non-pool directory.
    ///
    /// Persisted as `coord.worktree_census.build_slot TEXT NULL`. Optional on
    /// the wire.
    pub build_slot: Option<String>,

    /// [`build_target_dir`](Self::build_target_dir) with every symlink and
    /// junction in its existing prefix resolved ([`resolved_volume_path`]):
    /// the path the build's bytes actually land under, from which coord
    /// derives the volume to CHARGE a build to. `build_target_dir` itself
    /// stays unresolved — it is the identity other consumers compare against.
    ///
    /// `None` when `build_target_dir` is `None`, or when no ancestor of it
    /// could be canonicalised — NOT OBSERVED, never "on the root volume".
    /// Persisted as `build_target_volume_path TEXT NULL` on the three coord
    /// census tables (web migration `wtcensus_volpath_01_resolved_volume_paths`).
    /// Always serialized, like `build_target_dir`; an old coord ignores it.
    pub build_target_volume_path: Option<String>,

    /// [`path`](Self::path) resolved the same way: the path this checkout's
    /// bytes actually live under (a symlinked `agent-worktrees/<id>` resolves
    /// to its target, e.g. under `/data`). `path` itself stays unresolved.
    /// `None` = NOT OBSERVED. Persisted as `worktree_volume_path TEXT NULL`.
    pub worktree_volume_path: Option<String>,

    /// RFC3339 mtime of the worktree dir itself, `None` if unreadable.
    pub last_access_mtime: Option<String>,
    /// RFC3339 birth time of the worktree dir ([`super::reclaim::dir_birth_time`]:
    /// mtime of the `.git` gitlink file, falling back to `created()`); `None`
    /// if unreadable. Coord echoes it on a remove so the runner can refuse a
    /// directory re-created at the same path.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub dir_created_at: Option<String>,
    /// The bytes the operator gets back by removing this worktree's
    /// `node_modules` and `target`: per dir, its EXCLUSIVE bytes where
    /// measured ([`nm_exclusive_bytes`](Self::nm_exclusive_bytes),
    /// [`target_exclusive_bytes`](Self::target_exclusive_bytes)), else its
    /// apparent bytes (`nm_bytes` / `target_bytes`) where exclusivity is
    /// `None` (off unix, or a walk that could not read every sub-directory).
    /// An apparent fallback still counts store-hardlinked bytes in full, so it
    /// can OVERSTATE what removal frees. A junctioned dir contributes 0. A pnpm tree
    /// hardlinked from the store therefore contributes only its unshared
    /// bytes, not its apparent size. Each dir is measured on its own, so an
    /// inode linked from BOTH `node_modules` and `target`, or from several
    /// worktrees once the store copy is pruned, counts 0 in each: summed
    /// across rows whose exclusivity was measured, this is a lower bound on
    /// what removing them all frees. A runner predating the exclusive fields
    /// sent the apparent figure here; a row carrying `nm_exclusive_bytes` (even
    /// as `null`) is from a runner that computes it this way.
    pub attributable_bytes: u64,

    /// G2 "work landed" — whether this worktree's HEAD is already
    /// represented on `origin/main`, computed cheaply from local git only:
    ///
    /// * `Some(true)`  — HEAD is an ancestor of `origin/main` (true merge /
    ///   fast-forward), OR every commit unique to HEAD has a patch-id
    ///   equivalent already on `origin/main` (rebase / cherry-pick).
    /// * `Some(false)` — HEAD has commits not represented on `origin/main`.
    /// * `None`        — couldn't determine (no `origin/main` ref, detached
    ///   oddity, git failure). Coord's gate treats `None` as NOT landed.
    ///
    /// **Squash merges are NOT detectable here** — a squash rewrites the
    /// commits into a single new commit with a fresh patch-id, so neither
    /// the ancestry nor the `git cherry` patch-id test sees it. Coord
    /// covers squashes independently via the PR `close_cause='merged'`
    /// signal; this field is only the ancestry/patch-id half of G2.
    pub landed_in_main: Option<bool>,

    /// G6 shadow-mode probe — whether this worktree is currently building
    /// per [`super::reclaim::worktree_is_building`] (cargo `.cargo-lock`
    /// exclusive-open probe + recent-activity mtime window). Reported every
    /// census tick regardless of reclaim arming, so coord can gauge
    /// "instructions that WOULD have been G6-skipped" while arming is still
    /// OFF — the passive prove-out feed for arming reclaim.
    /// `Some(_)` is the live probe result; old runners omit the field and
    /// coord reads NULL (honest unknown).
    ///
    /// The census reports [`super::reclaim::probe_building_for_census`], the
    /// lock-only half. On Linux that is a confirmed `.cargo-lock` flock holder
    /// building this worktree (its cwd, moved by `-C` / `--manifest-path`);
    /// `None` when `/proc/locks` could not be read or a build process could not
    /// be attributed. When it is `Some(true)`, `build_target_dir` names the
    /// target root that build locks.
    pub building: Option<bool>,

    /// Ξ_Worktree Phase 7.3 — canonical-checkout state, the input coord
    /// needs to prove SharedBranch's P1/P2 preconditions safe (§3.2/§3.3).
    ///
    /// These describe the **canonical repo checkout** (`<root>/<repo>/`),
    /// not this worktree row's path — canonical state is per-repo, so every
    /// worktree row of a repo carries the same values (coord reads one row
    /// per repo). All three are `None` when the canonical path can't be
    /// resolved or git fails; coord treats `None` as unsafe → falls through
    /// to an isolated Worktree (the fail-safe staging idiom). Inert until
    /// coord ingests them (7.3 consumer) and Rule 2 reads them (7.2).
    ///
    /// Current branch of the canonical checkout
    /// (`git symbolic-ref --short HEAD`). `None` on detached HEAD or git
    /// failure.
    pub canonical_current_branch: Option<String>,

    /// Whether the canonical checkout has uncommitted changes
    /// (`git status --porcelain` non-empty). `Some(true)` dirty,
    /// `Some(false)` clean, `None` on git failure (coord treats as unsafe).
    /// This is the P1-clean precondition input for SharedBranch.
    pub canonical_is_dirty: Option<bool>,

    /// Advisory base-divergence summary for the canonical checkout, e.g.
    /// `"on:main"` when parked on main, else
    /// `"on:<branch>;<behind>\t<ahead>"` from
    /// `git rev-list --count --left-right origin/main...HEAD`. Best-effort:
    /// tolerates a missing `origin/main` (just the branch name) and never
    /// errors the census. Human-readable context for the P2 base check.
    pub canonical_base_divergence: Option<String>,

    // --- WIP custody (plan `2026-08-22-wip-custody-rebuild-survivable-
    // attribution`, Phase 3) — WHO owns the uncommitted work in this tree.
    //
    // Until this landed, `capture_worktree` derived every field above from git
    // and filesystem metadata and read NO ownership file, so a dirty worktree
    // was permanently anonymous: the operator saw "Uncommitted work in this
    // tree (G1)" and 31.3 GB with no way to learn whose it was.
    //
    // All optional and `skip_serializing_if` — coord's `WorktreeItem` has no
    // `deny_unknown_fields`, so these ride along harmlessly on today's coord
    // and no `coord.*` migration is required (plan: "No qontinui-web migration
    // is required: nothing here adds a coord.* column").
    /// `session_id` from `$GIT_DIR/qontinui-custody.json` — the per-turn
    /// record the Phase-1 `Stop` hook writes. Worktree-path-keyed, so it
    /// covers every creation path, including the 168 dirty worktrees that
    /// were never allocated through coord.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub custody_session_id: Option<String>,
    /// `session_name` as the record itself carried it. The survey prefers the
    /// live `~/.qontinui/session-names/` lookup over this copy.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub custody_session_name: Option<String>,
    /// `last_seen` — **the liveness signal**. NEVER `pid`: the record's `pid`
    /// is `$PPID` in bash's namespace, which on Windows is not a Win32 pid, so
    /// no Rust consumer can probe it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub custody_last_seen: Option<String>,
    /// Unix seconds of `custody_last_seen`, for staleness arithmetic that
    /// does not depend on parsing a foreign timestamp format.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub custody_last_seen_epoch: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub custody_work_unit_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub custody_plan_slug: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub custody_intent: Option<String>,
    /// `refs/wip/<session-id>` — where the Phase-2 snapshot of this tree's
    /// dirty tracked content lives.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub custody_wip_ref: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub custody_wip_commit: Option<String>,
    /// Verbatim hook state. `captured` is the ONLY value meaning the work is
    /// snapshotted; `probe_failed` is deliberately NOT `clean`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub custody_wip_state: Option<String>,
    /// EVERY per-session custody slot in `$GIT_DIR/qontinui-custody.d/`,
    /// newest first — one entry per session that has taken a turn here.
    ///
    /// The ten scalar `custody_*` fields above come from the MIRROR
    /// (`qontinui-custody.json`), which is a copy of whichever slot was
    /// written last, so sessions cohabiting a shared checkout collapse to one
    /// there. This list is the "who ELSE is here?" answer (plan
    /// `2026-09-07-shared-checkout-occupancy-is-invisible-to-coord`,
    /// Phase 1c). Slots are never pruned by the hook and the runner does NO
    /// liveness filtering: the consumer ages each entry by its own
    /// `last_seen`. `None` when the tree has no slot at all.
    ///
    /// A session whose only record is a pre-`custody.d` mirror (the upgrade
    /// case) appears in the scalar `custody_session_id` but NOT here, so a
    /// consumer must not assume the scalar session is in this list.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub custody_occupants: Option<Vec<CustodyOccupant>>,

    /// `Session-Id:` trailer on HEAD's commit message. The WEAK attribution
    /// source: it names whoever last COMMITTED, and 35 of 37 uncommitted-only
    /// worktrees have edits newer than that commit (median +23.3 h). Carried
    /// because it is free — the same `git log -1` spawn that already computed
    /// `head_age_secs` now also returns the body — and because without it the
    /// surface would report ~0% attribution until the Phase-1 hook has been
    /// installed fleet-wide.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub head_session_id: Option<String>,
    /// `Session-Name:` trailer on HEAD, same provenance and same weakness.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub head_session_name: Option<String>,
}

/// One session's custody slot, as carried in
/// [`WorktreeCensus::custody_occupants`]. Every field is verbatim from the
/// slot and optional: the slot is written by a shell script in another repo.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct CustodyOccupant {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub session_name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_seen: Option<String>,
    /// Unix seconds of `last_seen` — the liveness signal the consumer ages.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_seen_epoch: Option<i64>,
    /// Verbatim hook state; `captured` is the only value meaning snapshotted.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub wip_state: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub wip_ref: Option<String>,
}

impl From<&super::custody::CustodyRecord> for CustodyOccupant {
    fn from(r: &super::custody::CustodyRecord) -> Self {
        Self {
            session_id: r.session_id.clone(),
            session_name: r.session_name.clone(),
            last_seen: r.last_seen.clone(),
            last_seen_epoch: r.last_seen_epoch,
            wip_state: r.wip_state.clone(),
            wip_ref: r.wip_ref.clone(),
        }
    }
}

/// Map the slot records to occupants; `None` when there are none, so the
/// field is omitted from the POST body rather than sent as `[]`.
fn occupants_from_slots(slots: &[super::custody::CustodyRecord]) -> Option<Vec<CustodyOccupant>> {
    (!slots.is_empty()).then(|| slots.iter().map(CustodyOccupant::from).collect())
}

/// Full census body POSTed to coord.
#[derive(Debug, Clone, Serialize)]
pub struct WorktreeCensusReq {
    pub device_id: Uuid,
    pub tenant_id: Option<Uuid>,
    pub volumes: Vec<VolumeReport>,
    pub worktrees: Vec<WorktreeCensus>,
    /// Shared cargo target-dir lock state (plan
    /// `2026-09-19-build-slots-are-not-build-parallelism-cargo-target-lock-and-devops-allocation-stats`
    /// Phase 2). Carried ONLY on the 60 s volumes-only POST — it is device-level
    /// and minute-fresh, like `volumes`; a census chunk leaves it `None`.
    /// OMITTED when `None` = UNKNOWN (non-Linux, or the probe failed), so an
    /// older coord is unaffected; `Some(vec![])` = measured, no shared targets.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cargo_locks: Option<Vec<super::cargo_locks::CargoLockItem>>,
    /// The temp mounts that are not already in `volumes`. Carried ONLY on the
    /// 60 s volumes-only POST, and deliberately not as `volumes` rows; the
    /// contract is in [`super::temp_volumes`]. OMITTED when `None` (not probed,
    /// or the probe did not finish in time);
    /// `Some(vec![])` = probed, nothing to add.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub temp_volumes: Option<Vec<TempVolumeReport>>,
    /// Carried ONLY on the final chunk of a whole, fully stored walk; the
    /// contract is in [`super::walk_proof`]. OMITTED = nothing is claimed.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub walk_complete: Option<WalkComplete>,
}

// ---------------------------------------------------------------------------
// Identity + coord-base resolution (mirrors fleet.rs).
// ---------------------------------------------------------------------------

/// `~/.qontinui/machine.json` device identity, through the ambient seam
/// (`device_id`, or the legacy `machine_id`).
fn load_device_id() -> Option<Uuid> {
    qontinui_runner_lib::ambient::read_machine_json().device_uuid()
}

/// Crate-visible alias of [`load_device_id`] so sibling modules (the
/// Phase 4 reclaim poller) reuse the SAME identity resolution rather than
/// duplicating the machine.json parse.
pub(crate) fn load_device_id_pub() -> Option<Uuid> {
    load_device_id()
}

/// Read `active_tenant_id` from `~/.qontinui/machine.json` — Phase 8b
/// semantics (plan 2026-07-02-session-scoped-multi-tenant-device-binding
/// §D4): the DEVICE-LEVEL DEFAULT binding, not the-only-tenant. The census
/// is a device-scoped surface (it walks the whole machine), so the default
/// is the correct request-level attribution. Note the census deliberately
/// stamps NO per-worktree tenant: a worktree's tenant is its allocate-time
/// coord stamp (`coord.agent_worktrees.tenant_id`), which coord already
/// holds — stamping the machine default per row here would misattribute
/// another tenant's worktrees (plan Phase 8 item 6). `None` for
/// single-tenant operators, which is fine: coord attributes the census to
/// the device's resolved tenant regardless.
fn resolve_tenant_id() -> Option<Uuid> {
    qontinui_runner_lib::ambient::read_machine_json().active_tenant_uuid()
}

/// The parent dir under which the runner's canonical checkouts +
/// sibling worktrees live.
///
/// One of four byte-similar copies of this resolution until Phase 2 of
/// `2026-08-04-remove-hardcoded-machine-paths-from-product-code`; each carried a
/// hardcoded `D:/qontinui-root` Windows arm, which shipped the author's machine
/// layout inside an open-source binary. The resolution now lives once in
/// [`crate::workspace_paths`], over the shared `qontinui_types::paths`.
///
/// Discovery disposition: a miss degrades this sweep (no census rows) and
/// self-corrects the moment the root appears, so it stays `Option`.
///
/// `pub(crate)` so the Phase 5 fs_backstop poller enumerates governed canonical
/// checkouts under the SAME workspace root the census walks — no second
/// root-resolution to drift from.
pub(crate) fn qontinui_root() -> Option<PathBuf> {
    crate::workspace_paths::workspace_root()
}

// ---------------------------------------------------------------------------
// Junction detection + sizing (the cross-platform-safe core).
// ---------------------------------------------------------------------------

/// True iff `path` is a link: a reparse point (junction / symlink) on
/// Windows, a symlink everywhere else. The non-Windows arm is a real,
/// shipped code path — the runner runs on Linux too, where an agent
/// worktree's `node_modules` is a symlink into the canonical checkout —
/// not a stub that only exists so CI type-checks. Uses `symlink_metadata`
/// so it inspects the link itself, never its target.
///
/// To remove a path this returns `true` for, use [`remove_link`]: the
/// removal call differs per platform, and the wrong one either fails or
/// follows the link.
pub fn is_junction(path: &Path) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        match std::fs::symlink_metadata(path) {
            Ok(meta) => meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0,
            Err(_) => false,
        }
    }
    #[cfg(not(windows))]
    {
        // Treat a symlink as the closest analog to a junction so the
        // sizing walk still refuses to traverse it.
        std::fs::symlink_metadata(path)
            .map(|m| m.file_type().is_symlink())
            .unwrap_or(false)
    }
}

/// Remove the link at `path` — ONLY the link, never its target, and never
/// recursively. The caller must already have confirmed the path is a link
/// with [`is_junction`]; this does not re-check.
///
/// - Windows: neither removal call handles every link shape, so dispatch on
///   [`FILE_ATTRIBUTE_DIRECTORY`]. A DIRECTORY link (a junction, or a
///   `mklink /D` symlink) takes `remove_dir`; a FILE symlink takes
///   `remove_file`. Both remove the reparse point alone and never follow it.
///   Measured on `x86_64-pc-windows-msvc`, rustc 1.95.0 (the pinned
///   toolchain), each call REFUSES the other's shape: `remove_file` on a
///   junction or a directory symlink is `PermissionDenied` (os error 5), and
///   `remove_dir` on a file symlink is `NotADirectory` (os error 267). In
///   every one of those cases the link survived and its target was
///   untouched, so guessing is a silent no-removal, not a data loss.
/// - Everywhere else: `remove_file`, i.e. `unlink(2)`, which removes a
///   symlink itself whether its target is a directory, a file, or missing.
///   `remove_dir` here would be `rmdir(2)`, which refuses a symlink with
///   `ENOTDIR` ("Not a directory (os error 20)") — the defect that made
///   every Linux reclaim of a worktree with a symlinked `node_modules`
///   abort under INV-W4.
pub(crate) fn remove_link(path: &Path) -> std::io::Result<()> {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        // `symlink_metadata` inspects the link itself, never its target, so
        // the attribute read cannot be answered by what the link points at.
        let meta = std::fs::symlink_metadata(path)?;
        if meta.file_attributes() & FILE_ATTRIBUTE_DIRECTORY != 0 {
            std::fs::remove_dir(path)
        } else {
            std::fs::remove_file(path)
        }
    }
    #[cfg(not(windows))]
    {
        std::fs::remove_file(path)
    }
}

/// Measure one candidate dir (`node_modules` / `target`):
/// `(present, is_junction, bytes, exclusive_bytes)`. `bytes` is the apparent
/// size; `exclusive_bytes` is what removing the dir frees, `None` when
/// UNKNOWN (off unix, or the tree could not be read). A junction reports
/// `(true, true, 0, Some(0))` and is never walked.
fn measure_dir(dir: &Path) -> (bool, bool, u64, Option<u64>) {
    if !dir.exists() {
        return (false, false, 0, Some(0));
    }
    if is_junction(dir) {
        return (true, true, 0, Some(0));
    }
    // `present` and `is_junction` above are read live every time (one stat
    // each), so a removal or a junction swap shows at once; only the byte total
    // — a full walk of a `node_modules` or `target` — is memoised, because the
    // census walk is now paced from its end and would otherwise size the same
    // trees several times as often as before (plan
    // `2026-10-24-runner-git-probes-spawn-40-processes-per-second-and-fetch-into-empty-dirs` Phase 3).
    // An unreadable tree reads 0 apparent bytes, as before, and UNKNOWN
    // exclusivity — never a fabricated `Some(0)`.
    let (bytes, exclusive) = super::census_size_memo::size_or_measure(dir, || {
        super::orphan_target_reaper::measure_dir_size(dir).map(|m| (m.bytes, m.exclusive_bytes))
    })
    .unwrap_or((0, None));
    (true, false, bytes, exclusive)
}

/// [`WorktreeCensus::attributable_bytes`]: per dir, the exclusive bytes where
/// measured, else the apparent bytes.
fn reclaimable_footprint(
    nm_bytes: u64,
    nm_exclusive_bytes: Option<u64>,
    target_bytes: u64,
    target_exclusive_bytes: Option<u64>,
) -> u64 {
    nm_exclusive_bytes
        .unwrap_or(nm_bytes)
        .saturating_add(target_exclusive_bytes.unwrap_or(target_bytes))
}

/// [`is_junction`]'s test applied to metadata already in hand — a directory
/// RECORD (`DirEntry::metadata`), which on Windows carries the attributes
/// without opening the entry: `FILE_ATTRIBUTE_REPARSE_POINT` there, a symlink
/// elsewhere.
pub(crate) fn metadata_is_reparse_point(meta: &std::fs::Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0
    }
    #[cfg(not(windows))]
    {
        meta.file_type().is_symlink()
    }
}

/// Pick the build `target` dir to MEASURE for a worktree, keyed on the
/// checked-in cargo manifests — cargo's own layout rule, not on which
/// `target` dirs happen to exist:
///
/// 1. `<root>/Cargo.toml` is a file → `<root>/target`. It is either a
///    workspace root (qontinui-runner: `[workspace] members = ["src-tauri",
///    …]`) or a root package; cargo writes the build output there either way.
/// 2. Otherwise `<root>/src-tauri/Cargo.toml` is a file → `<root>/src-tauri/target`
///    (a Tauri-only layout with no root manifest).
/// 3. Otherwise → `<root>/target`: not a cargo project, and the value is only
///    a measurement path.
///
/// No `exists()` check on any `target` dir: the answer depends only on
/// manifests, so it is the same at census time and at execution time. The old
/// "prefer `src-tauri/target` when `src-tauri/` exists" fallback pointed the
/// census at a ~2 MB `schemas.json` stub while the real workspace output sat in
/// `<root>/target` (plan
/// `2026-09-30-rejunction-sinks-follow-the-cargo-workspace-and-coord-stops-emitting-refused-rejunctions`,
/// D1). A nested `[workspace]` under `src-tauri/` beside a root manifest is out
/// of scope — no fleet repo has one.
pub(super) fn target_dir_for(worktree: &Path) -> PathBuf {
    if worktree.join("Cargo.toml").is_file() {
        return worktree.join("target");
    }
    let src_tauri = worktree.join("src-tauri");
    if src_tauri.join("Cargo.toml").is_file() {
        return src_tauri.join("target");
    }
    worktree.join("target")
}

// ---------------------------------------------------------------------------
// Run provenance — build_target_dir / build_slot (plan
// `2026-08-16-plan-corpus-authority-and-run-provenance`, Phase 1).
//
// `target_dir_for` above answers "which dir do I MEASURE for target_bytes".
// This section answers the different question "which dir do this worktree's
// builds actually WRITE TO, and is that dir a shared pool slot" — the pair
// that lets a cleanup agent attribute build-target bytes to a worktree.
// ---------------------------------------------------------------------------

/// The effective build target dir + its pool slot for one worktree. Both
/// halves are independently `Option` because the dir can be known while the
/// slot is genuinely inapplicable (an in-tree `target/` belongs to no pool).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct BuildTarget {
    pub dir: Option<String>,
    pub slot: Option<String>,
    /// [`dir`](Self::dir) with every symlink and junction in its existing
    /// prefix resolved ([`resolved_volume_path`]) — the path the build's bytes
    /// actually land under. `None` whenever `dir` is, or when no ancestor of
    /// it could be canonicalised.
    pub volume_path: Option<String>,
}

/// The directory a `cargo` invocation for this worktree runs FROM, which is
/// the base a **relative** `CARGO_TARGET_DIR` resolves against.
///
/// This fleet's builds go through `cargo-guard.sh`, which `cd`s to
/// `<repo>/src-tauri` before exec'ing cargo and passes slot dirs as
/// `CARGO_TARGET_DIR=../target-pool/slot-N` — so `src-tauri` is the correct
/// base here, not the workspace root. `None` when the worktree is not a cargo
/// project at all (no `Cargo.toml` at either candidate root); that `None` is
/// what makes a Python/TS repo like `qontinui-web` report no build target
/// rather than a fabricated `<worktree>/target`.
fn cargo_invocation_dir_for(worktree: &Path) -> Option<PathBuf> {
    let src_tauri = worktree.join("src-tauri");
    if src_tauri.join("Cargo.toml").is_file() {
        return Some(src_tauri);
    }
    if worktree.join("Cargo.toml").is_file() {
        return Some(worktree.to_path_buf());
    }
    None
}

/// Lexically normalize `.` / `..` components WITHOUT touching the filesystem.
///
/// Deliberately not `Path::canonicalize`: the target dir routinely does not
/// exist yet (a slot that has never been built into), and on Windows
/// `canonicalize` returns a `\\?\` verbatim prefix that would not match the
/// path shape every other census field uses. A `..` that would escape the
/// root is dropped, matching cargo's own path joining.
fn lexical_normalize(path: &Path) -> PathBuf {
    use std::path::Component;
    let mut out = PathBuf::new();
    for comp in path.components() {
        match comp {
            Component::CurDir => {}
            Component::ParentDir => {
                // Only pop a real directory name; never pop the prefix/root.
                if matches!(out.components().next_back(), Some(Component::Normal(_))) {
                    out.pop();
                } else {
                    // Nothing sensible to pop (already at root, or the path
                    // is relative and starts with `..`) — keep it verbatim
                    // so the caller's `is_absolute` check can still reject.
                    out.push("..");
                }
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

/// Resolve `raw` against `base` when relative, then lexically normalize.
fn absolutize(raw: &str, base: &Path) -> PathBuf {
    let p = Path::new(raw);
    if p.is_absolute() {
        lexical_normalize(p)
    } else {
        lexical_normalize(&base.join(p))
    }
}

/// The target-dir override configured by a `.cargo/config.toml` inside this
/// worktree — the "repo's configured pool slot" tier.
///
/// Walks from `from` (the cargo invocation dir) up to and INCLUDING
/// `worktree_root`, nearest-first, and takes the first config file that names
/// a target dir. Within one file, `[env] CARGO_TARGET_DIR` outranks
/// `[build] target-dir`, matching cargo's own precedence (the env table feeds
/// the process environment, which beats the build table).
///
/// Path resolution follows cargo: `build.target-dir` is relative to the
/// directory CONTAINING the `.cargo` dir, while an `[env]` value is relative
/// to that same directory only when the entry sets `relative = true` —
/// otherwise it behaves like a shell-set variable and resolves against the
/// invocation dir (`env_base`).
///
/// **The walk STOPS at the worktree root**, so neither `$CARGO_HOME`
/// (`~/.cargo/config.toml`) nor any config above the repo is consulted, even
/// though cargo itself would merge them. That is deliberate on both counts:
///
/// * those files are machine-global, so honouring one would stamp a single
///   directory onto every worktree on the box — the wrong-attribution failure
///   mode this whole field exists to avoid; and
/// * an unbounded walk makes the resolution depend on where the checkout
///   happens to sit. A worktree under the user profile would silently pick up
///   `~/.cargo/config.toml` while one on another volume would not, which is a
///   difference in LOCATION masquerading as a difference in configuration.
///
/// The cost of the bound is that a genuinely machine-global `target-dir`
/// override reports the in-tree fallback instead. Nothing in this fleet sets
/// one (the checked-in `src-tauri/.cargo/config.toml` configures sccache and
/// rustflags only), and the fleet's actual slot routing arrives as an
/// environment variable from `cargo-guard.sh`, which is tier 1 and unaffected.
fn cargo_config_target_dir(from: &Path, worktree_root: &Path, env_base: &Path) -> Option<PathBuf> {
    for dir in from.ancestors() {
        let at_root = dir == worktree_root;
        let cargo_dir = dir.join(".cargo");
        for name in ["config.toml", "config"] {
            let file = cargo_dir.join(name);
            let Ok(text) = std::fs::read_to_string(&file) else {
                continue;
            };
            // `toml::from_str`, NOT `text.parse::<toml::Value>()`. In toml
            // 1.x `FromStr for Value` deserializes a TOML *value expression*
            // (`42`, `{a = 1}`) via `ValueDeserializer`, while `from_str`
            // goes through `Deserializer::parse` and reads a *document*. The
            // `parse` form compiles and type-checks identically, then fails
            // at runtime on the very first `[table]` header — which is every
            // real `.cargo/config.toml`. It silently degraded this whole tier
            // to "no override"; the two `cargo_config_*` tests below are what
            // caught it.
            let Ok(value) = toml::from_str::<toml::Value>(&text) else {
                // A malformed config is UNKNOWN, not "no override" — but the
                // honest degrade here is to keep walking rather than to
                // invent a value; the caller's final fallback stays the
                // in-tree target, which is what cargo would also use if it
                // could not read this file.
                continue;
            };

            // Tier A — `[env] CARGO_TARGET_DIR`, string or table form.
            if let Some(entry) = value.get("env").and_then(|e| e.get("CARGO_TARGET_DIR")) {
                let (raw, relative) = match entry {
                    toml::Value::String(s) => (Some(s.as_str()), false),
                    toml::Value::Table(t) => (
                        t.get("value").and_then(|v| v.as_str()),
                        t.get("relative").and_then(|v| v.as_bool()).unwrap_or(false),
                    ),
                    _ => (None, false),
                };
                if let Some(raw) = raw.map(str::trim).filter(|s| !s.is_empty()) {
                    let base = if relative { dir } else { env_base };
                    return Some(absolutize(raw, base));
                }
            }

            // Tier B — `[build] target-dir`, always relative to `dir`.
            if let Some(raw) = value
                .get("build")
                .and_then(|b| b.get("target-dir"))
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                return Some(absolutize(raw, dir));
            }

            // This config file exists but names no target dir — cargo would
            // keep merging upward, so we do too (within the bound).
        }
        if at_root {
            break;
        }
    }
    None
}

/// Extract the build-pool slot id from an already-resolved target dir.
///
/// Recognises this fleet's pool layout — `<repo>/target-pool/<slot>` where
/// `<slot>` is `slot-<N>` or the `lkg` (last-known-good) slot. Returns the
/// bare slot name, lowercased (Windows paths are case-insensitive, so the
/// same slot must not key two ways in coord).
///
/// Anything else is `None`, including a `target-pool` child that is not a
/// recognised slot name. A slot is NEVER synthesised from a non-pool path:
/// the consumer is a deletion engine and a fabricated slot id would let it
/// charge one worktree's bytes to another.
fn build_slot_for(target_dir: &Path) -> Option<String> {
    use std::path::Component;
    let mut comps = target_dir.components();
    while let Some(c) = comps.next() {
        let Component::Normal(name) = c else { continue };
        if !name.to_string_lossy().eq_ignore_ascii_case("target-pool") {
            continue;
        }
        let Some(Component::Normal(slot)) = comps.next() else {
            return None;
        };
        let slot = slot.to_string_lossy().to_ascii_lowercase();
        let is_numbered = slot
            .strip_prefix("slot-")
            .is_some_and(|n| !n.is_empty() && n.chars().all(|c| c.is_ascii_digit()));
        if is_numbered || slot == "lkg" {
            return Some(slot);
        }
        return None;
    }
    None
}

/// Resolve `(build_target_dir, build_slot)` for one worktree.
///
/// Precedence for the DIR, highest first:
///
/// 1. `env_target_dir` — the `CARGO_TARGET_DIR` the census process sees.
/// 2. The repo's configured target dir from a `.cargo/config.toml` between
///    the cargo invocation dir and the worktree root inclusive
///    ([`cargo_config_target_dir`], which explains why the walk stops there)
///    — the channel through which a repo is pinned to a pool slot.
/// 3. The in-tree dir [`target_dir_for`] already measures for `target_bytes`,
///    so the two fields describe the SAME directory in the common case. A
///    row whose build is OBSERVED in a shared target ([`observed_build_target`])
///    is the exception: `build_target_dir` names that target while
///    `target_bytes` still measures `<wt>/target`, deliberately — coord prices
///    a dedicated target from `target_bytes` and decides shared vs dedicated
///    from `build_target_dir`.
///
/// Both halves are `None` when the worktree is not a cargo project, and the
/// dir is `None` when resolution somehow yields a non-absolute path — a
/// relative path cannot be attributed to disk, and a guess is worse than a
/// null here.
///
/// **Scope caveat, deliberately disclosed:** tier 1 reads the CENSUS
/// PROCESS's environment, not the environment of the shell that actually ran
/// the build in that worktree — no per-worktree record of the env var exists
/// on disk (`cargo-guard.sh` sets `CARGO_TARGET_DIR` per invocation). It does
/// leave a RUN record, `<git-dir>/cargo-verify-last.json` (`finished_at: null`
/// while a run is in flight), which the reclaim executor reads as its
/// shared-target G6 signal (`reclaim::shared_build_active_for`); that records
/// that a run is live, not which target dir it used, so it does not feed this
/// resolution. Tiers 2 and 3 are genuinely per-worktree. In the normal fleet
/// configuration the runner is not launched with `CARGO_TARGET_DIR` set, so
/// tier 1 is absent and the value is per-worktree throughout; if an operator
/// DOES export it before launching the runner, every row on that device will
/// report that one dir, which is honest about what the process can observe
/// but is machine-scoped rather than worktree-scoped.
///
/// This is the PREDICTED dir. On Linux, a row whose build is observed in
/// flight reports the target root that build locks instead
/// ([`observed_build_target`]), because a wrapper build in a linked worktree
/// (cargo-guard, cargo-verify) sets its own `CARGO_TARGET_DIR` to the
/// primary's shared target and leaves no trace this prediction can read.
pub(crate) fn resolve_build_target(worktree: &Path, env_target_dir: Option<&str>) -> BuildTarget {
    let Some(invocation_dir) = cargo_invocation_dir_for(worktree) else {
        // Not a cargo project — there is no build target to attribute.
        return BuildTarget::default();
    };

    let dir = env_target_dir
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|raw| absolutize(raw, &invocation_dir))
        .or_else(|| cargo_config_target_dir(&invocation_dir, worktree, &invocation_dir))
        .unwrap_or_else(|| lexical_normalize(&target_dir_for(worktree)));

    if !dir.is_absolute() {
        return BuildTarget::default();
    }

    BuildTarget {
        dir: Some(normalize_path_str(&dir)),
        slot: build_slot_for(&dir),
        volume_path: resolved_volume_path(&dir),
    }
}

/// `path` resolved through its nearest EXISTING ancestor
/// ([`crate::util::existing_ancestor::resolve_through_existing_ancestor`]),
/// in the census's forward-slashed form with a Windows verbatim prefix
/// stripped ([`comparable_path`]) — the path coord derives a VOLUME from.
///
/// This is the deliberate counterpart of [`lexical_normalize`]: the IDENTITY
/// fields (`path`, `build_target_dir`) stay unresolved because other consumers
/// compare against them, while this one answers "which disk do the bytes land
/// on". On a box where `agent-worktrees/<id>` is a symlink into
/// `/data/qontinui/agent-worktrees/<id>`, the unresolved path prefix-matches
/// `/` while the bytes are on `/data` (plan
/// `2026-11-22-coord-charges-a-build-in-a-symlinked-agent-worktree-to-root`).
/// The target dir may not exist yet, hence the nearest-existing-ancestor walk
/// rather than `canonicalize`. `None` = NOT OBSERVED (no ancestor exists, it
/// could not be canonicalised, or a component is a symlink that cannot be
/// followed, e.g. a dangling one); coord then falls back to the unresolved path.
pub(crate) fn resolved_volume_path(path: &Path) -> Option<String> {
    crate::util::existing_ancestor::resolve_through_existing_ancestor(path)
        .ok()
        .map(|resolved| comparable_path(&resolved))
}

/// The `(build_target_dir, build_slot, volume_path)` of a target root an in-flight build
/// was OBSERVED to lock (Linux, [`super::reclaim::probe_building_for_census`]).
/// It overrides [`resolve_build_target`]'s prediction for that row.
fn observed_build_target(target_root: &Path) -> BuildTarget {
    BuildTarget {
        dir: Some(normalize_path_str(target_root)),
        slot: build_slot_for(target_root),
        volume_path: resolved_volume_path(target_root),
    }
}

/// [`resolve_build_target`] against the live process environment.
fn resolve_build_target_live(worktree: &Path) -> BuildTarget {
    let env = std::env::var("CARGO_TARGET_DIR").ok();
    resolve_build_target(worktree, env.as_deref())
}

// ---------------------------------------------------------------------------
// Volume free space (sysinfo — already a dependency, has the `disk` feature).
// ---------------------------------------------------------------------------

/// Build {volume, total_bytes, free_bytes} for each distinct drive
/// letter among the worktree paths. Uses `sysinfo::Disks` (already a
/// runner dependency with the `disk` feature) rather than a raw
/// `GetDiskFreeSpaceExW` binding — it gives total + available per mount
/// portably. We map each worktree's drive letter to the sysinfo disk
/// whose mount point covers it.
///
/// This is the CENSUS-WALK collector and stays path-scoped on purpose: a
/// census row is attributed to the volume its worktree sits on, and the
/// low-disk alarm on that path should not fire for an unrelated mount the
/// runner never writes to. The product question — "how much disk is left,
/// anywhere?" — is [`collect_all_volumes`], sampled on its own tick.
///
/// PURE over `mounts` and `inodes_of`, so the walk enumerates `sysinfo::Disks`
/// ONCE and derives both its wire volumes and its alarm's volumes from that
/// reading.
fn collect_volumes(
    mounts: &[MountReading],
    worktree_paths: &[PathBuf],
    inodes_of: impl Fn(&Path) -> InodeReading,
) -> Vec<VolumeReport> {
    // Distinct drive letters (uppercased, with colon) among the paths.
    let mut wanted: HashSet<String> = HashSet::new();
    for p in worktree_paths {
        if let Some(vol) = drive_letter_of(p) {
            wanted.insert(vol);
        }
    }
    if wanted.is_empty() {
        return Vec::new();
    }
    volumes_from_mounts(mounts, Some(&wanted), inodes_of)
}

/// Build a [`VolumeReport`] for **every mounted volume**, whether or not a
/// worktree lives on it.
///
/// [`collect_volumes`] answers "how much room is left on the volumes these
/// worktrees sit on", which is the right question for attributing a census
/// row and the wrong one for the product requirement — "see available disk
/// space" is not "…on the volumes we happen to use". A volume with no
/// worktree on it (a second data drive, a mounted NAS share) was invisible.
///
/// Cross-platform: keyed on the drive letter where the mount has one and on
/// the mount point itself otherwise, so POSIX mounts (`/`, `/home`) are
/// reported rather than silently dropped.
///
/// An EMPTY return is a blind probe, not an empty machine — see the module
/// doc's invariant 2.
pub(crate) fn collect_all_volumes() -> Vec<VolumeReport> {
    volumes_from_mounts(&mounts(), None, inodes_at)
}

/// The live inode reading of the filesystem mounted at `mount`.
fn inodes_at(mount: &Path) -> InodeReading {
    InodeReading::from(&fs_capacity(mount))
}

/// Every mounted volume as a [`MountReading`].
///
/// Delegates to [`crate::ci_node::admission::enumerate_mounts`] — the runner's
/// single `sysinfo::Disks` enumeration site — so the free-space number this
/// module publishes and the one the CI-node admission floor trips on are
/// literally the same reading.
fn mounts() -> Vec<MountReading> {
    crate::ci_node::admission::enumerate_mounts()
}

/// PURE mapping of [`MountReading`]s into [`VolumeReport`]s, optionally
/// filtered to a set of volume keys, with `inodes_of` reading the inode pair of
/// each one kept. Split out so both collectors are unit-testable without
/// touching a real disk.
///
/// Two entries mapping to the same key keep the FIRST (deterministic via the
/// `BTreeMap`), and a mount reporting `total_bytes == 0` is DROPPED: an empty
/// optical drive or an unmounted card reader is an unreadable volume, and
/// rendering it as "0 of 0 bytes free" would be a fabricated zero.
///
/// "Same key" means the same VOLUME, not the same drive letter — see
/// [`volume_key`]. Windows reports one physical volume twice with differing
/// case (`D:\` and `d:\`), which is a genuine duplicate and still collapses;
/// a volume mounted into a folder (`D:\data`) is a DIFFERENT volume that
/// merely borrows `D:`'s letter, and must survive.
///
/// `wanted` (the census walk's path-scoped filter) matches a mount by its key
/// OR by its drive-letter label, because the filter set is built from
/// worktree paths via [`drive_letter_of`] and a worktree under `D:\data\...`
/// resolves to the letter `D:`. Matching the label keeps the folder-mounted
/// volume that actually holds those worktrees in the census's attribution set
/// instead of silently reporting only the letter's root volume.
fn volumes_from_mounts(
    mounts: &[MountReading],
    wanted: Option<&HashSet<String>>,
    inodes_of: impl Fn(&Path) -> InodeReading,
) -> Vec<VolumeReport> {
    let mut out: BTreeMap<String, VolumeReport> = BTreeMap::new();
    for MountReading {
        mount,
        total,
        available: free,
        removable,
        read_only,
    } in mounts
    {
        if *total == 0 {
            continue;
        }
        let drive_letter = drive_letter_of(mount);
        let key = volume_key(mount);
        if let Some(w) = wanted {
            let matched = w.contains(&key)
                || drive_letter
                    .as_ref()
                    .is_some_and(|letter| w.contains(letter));
            if !matched {
                continue;
            }
        }
        out.entry(volume_dedup_key(&key, drive_letter.is_some()))
            .or_insert_with(|| VolumeReport {
                volume: key,
                drive_letter,
                total_bytes: *total,
                free_bytes: *free,
                removable: *removable,
                read_only: *read_only,
                inodes: inodes_of(mount),
            });
    }
    out.into_values().collect()
}

/// The stable key a mount is reported under: its Windows drive letter
/// (`"D:"`) when the mount IS that drive's ROOT, else the mount point itself,
/// separator-normalized (`"D:/data"`, `"/"`, `"/mnt/x"`).
///
/// ## Why not the drive letter alone
///
/// It used to be, and that DROPPED real volumes. Mounting a volume into an
/// empty NTFS folder is a normal Windows way to attach a large data disk
/// (`D:\data`), and `sysinfo` enumerates it as its own mount with its own
/// capacity. Collapsing it to `"D:"` collided it with `D:\`, and
/// [`volumes_from_mounts`]'s keep-the-first rule then discarded it — no log,
/// no marker, a whole disk simply absent from a disk-monitoring feature.
/// That is exactly the fabricated absence this module's invariant 2 forbids,
/// so the mount point is the key and the letter rides along as a label.
pub(super) fn volume_key(mount: &Path) -> String {
    match drive_letter_of(mount) {
        Some(letter) if is_drive_root(mount) => letter,
        _ => normalize_path_str(mount),
    }
}

/// Is the volume mounted at `mount` already in `volumes`?
pub(super) fn is_reported_volume(volumes: &[VolumeReport], mount: &Path) -> bool {
    let wanted = volume_dedup_key(&volume_key(mount), drive_letter_of(mount).is_some());
    volumes
        .iter()
        .any(|v| volume_dedup_key(&v.volume, v.drive_letter.is_some()) == wanted)
}

/// The map key used to collapse genuine duplicates. Windows paths are
/// case-insensitive, so `d:\` and `D:\` are one volume; POSIX mount points are
/// NOT, so `/mnt/Data` and `/mnt/data` stay distinct.
fn volume_dedup_key(key: &str, windows_path: bool) -> String {
    if windows_path {
        key.to_lowercase()
    } else {
        key.to_string()
    }
}

/// True when a drive-lettered path is the drive's ROOT (`D:\`, `D:/`, `D:`)
/// rather than a folder on it (`D:\data`).
fn is_drive_root(path: &Path) -> bool {
    let s = path.to_string_lossy();
    let Some(rest) = s.get(2..) else {
        return false;
    };
    rest.chars().all(|c| c == '\\' || c == '/')
}

/// Extract the `"D:"`-style drive letter from a path. `None` for paths
/// without a Windows drive prefix (e.g. POSIX paths in CI tests).
fn drive_letter_of(path: &Path) -> Option<String> {
    let s = path.to_string_lossy();
    let bytes = s.as_bytes();
    // Windows: `D:\...` / `D:/...` / `D:`.
    if bytes.len() >= 2 && bytes[1] == b':' && bytes[0].is_ascii_alphabetic() {
        return Some(format!("{}:", (bytes[0] as char).to_ascii_uppercase()));
    }
    None
}

// ---------------------------------------------------------------------------
// Worktree enumeration.
// ---------------------------------------------------------------------------

/// Canonicalize for dedup; fall back to the raw path when canonicalize
/// fails (e.g. the dir was just removed). Lower-cases on Windows so
/// `D:\x` and `d:\x` dedup.
fn dedup_key(path: &Path) -> String {
    let canonical = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    let s = canonical.to_string_lossy().to_string();
    if cfg!(windows) {
        s.to_lowercase()
    } else {
        s
    }
}

/// The emitted `path` field, separator-normalized to forward slashes. Worktrees
/// found via the sibling-dir scan come back as `PathBuf::join` results (Windows
/// `\`), while git-listed ones use `/`; without this a single worktree could be
/// reported with mixed separators (`D:/qontinui-root\qontinui-runner-wt-x`),
/// inflating the coord-side `DISTINCT ON (device, repo, path)` set and confusing
/// path-string matching. Cosmetic on Windows (the APIs accept both) but keeps
/// the twin's data clean + stable.
fn normalize_path_str(path: &Path) -> String {
    path.to_string_lossy().replace('\\', "/")
}

/// Can `path`'s clone-ness be MEASURED, and if so, what is it?
///
/// Three states, because the world has three. `path.join(".git").is_dir()` has
/// two: it traverses symlinks and folds `EACCES` / `ENOTDIR` / `EIO` / `ELOOP`
/// / a dead mount into `false` — the same two-state conflation
/// [`super::dirty::GitPresence`] exists to remove one level up, and the same
/// one that let a 26.5 GB clone into a cleared reclaim cohort on 2026-07-31.
///
/// This is a SEPARATE type from [`super::dirty::GitPresence`] on purpose, and
/// not a second spelling of it. They answer different questions over the same
/// `.git` lookup:
///
/// * `GitPresence` asks "could this tree hold uncommitted work?", so it
///   deliberately **never inspects the entry's shape** — a `.git` dir, a `.git`
///   gitfile and a dangling `.git` symlink are all `Present`.
/// * `CloneRootness` asks "is this a repository root?", which is EXACTLY the
///   dir-vs-file distinction `GitPresence` erases.
///
/// A single type cannot carry both without one caller reading the other's
/// meaning, so the shared thing is the DISCIPLINE — `symlink_metadata`, and
/// `NotFound` as the only measurement of absence — not the enum.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum CloneRootness {
    /// `.git` is a DIRECTORY: a real clone, object store and all.
    CloneRoot,
    /// MEASURED not-a-clone. Either the lookup answered `NotFound` (no `.git`
    /// at all — a plain directory), or `.git` is a regular FILE, which is the
    /// `gitdir:` pointer `git worktree add` writes and therefore a linked
    /// worktree. Both are safe to remove recursively.
    NotCloneRoot,
    /// The lookup did not answer the question: `EACCES` on the parent,
    /// `ENOTDIR`, `EIO`, `ELOOP`, a dead network mount — or a `.git` SYMLINK,
    /// whose target is not inspected (`symlink_metadata` does not traverse,
    /// and a traversing stat folds an unmounted target back into "not a dir",
    /// which is the bug). Not evidence of anything, and therefore never a
    /// licence to delete.
    Undetermined,
}

impl CloneRootness {
    /// May a recursive delete rest on this reading? [`CloneRootness::NotCloneRoot`]
    /// only — spelled as one predicate so a future call site cannot re-invent
    /// `!is_clone_root` and silently re-fold the third state into the second.
    pub(crate) fn permits_destructive_removal(self) -> bool {
        matches!(self, CloneRootness::NotCloneRoot)
    }
}

/// Probe `path`'s clone-ness without ever answering [`CloneRootness::NotCloneRoot`]
/// on an error we did not understand.
///
/// `symlink_metadata` rather than `is_dir()` / `metadata`, for two reasons —
/// the same two [`super::dirty::probe_git_presence`] gives:
///
/// * it does **not** traverse the final component, so a `.git` SYMLINK is
///   visible AS a symlink instead of being resolved. A real clone whose `.git`
///   is a symlink to a volume that is now unmounted reads `is_dir() == false`
///   — "not a clone" — and that is precisely the reading that hands a live
///   repository to `remove_dir_all`;
/// * it returns the `io::Error`, so `NotFound` (a real measurement of absence)
///   can be told apart from every other failure (an absence of measurement).
///
/// A `.git` FILE is [`CloneRootness::NotCloneRoot`]: that is the `gitdir:`
/// pointer of a linked worktree, which is the shape reclaim exists to remove,
/// so calling it undetermined would turn the last-mile guard into a blanket
/// refusal and disable reclaim entirely.
pub(crate) fn probe_clone_rootness(path: &Path) -> CloneRootness {
    // A `NotFound` on `<path>/.git` is a MEASUREMENT OF ABSENCE only if `path`
    // itself is a readable directory. Establish that first, because the two
    // platforms disagree about how they report "a component of the path is not
    // a directory": Unix returns `ENOTDIR` (which falls to the `Err(_)` arm
    // below and answers `Undetermined`), while Windows folds it into
    // `ERROR_PATH_NOT_FOUND`, which Rust maps to `ErrorKind::NotFound` — the
    // one arm that answers `NotCloneRoot` and PERMITS removal.
    //
    // Caught by CI on windows-latest, not by any Linux run: without this the
    // same candidate answers `Undetermined` on one platform and
    // `NotCloneRoot` on the other, and the permissive answer is the one that
    // reaches `remove_dir_all`. A guard whose verdict depends on the host OS
    // is not a guard.
    match std::fs::symlink_metadata(path) {
        Ok(md) if md.file_type().is_dir() => {}
        // Present, but NOT a directory (a file, a symlink, a fifo). `<path>/.git`
        // cannot be meaningfully interrogated, and this is exactly the case the
        // two platforms disagreed about.
        Ok(_) => return CloneRootness::Undetermined,
        // ABSENT is a measurement, and it measures "not a clone root" — there is
        // no repository here to protect, on either platform. Keeping this arm
        // distinct from the one above is load-bearing: folding absence into
        // `Undetermined` makes every synthetic/not-yet-created path read as a
        // canonical checkout and silently empties the reclaim survey.
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return CloneRootness::NotCloneRoot,
        // Unreadable for any other reason: we measured nothing.
        Err(_) => return CloneRootness::Undetermined,
    }
    match std::fs::symlink_metadata(path.join(".git")) {
        Ok(md) if md.file_type().is_dir() => CloneRootness::CloneRoot,
        Ok(md) if md.file_type().is_file() => CloneRootness::NotCloneRoot,
        // A symlink (dangling or not), a fifo, a socket, a device: we do not
        // know what is under it and we will not traverse to find out.
        Ok(_) => CloneRootness::Undetermined,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => CloneRootness::NotCloneRoot,
        // EACCES on the parent, ENOTDIR, EIO, ELOOP, a dead network mount.
        Err(_) => CloneRootness::Undetermined,
    }
}

/// True unless `path` is MEASURED not to be a git clone root — i.e.
/// `CloneRoot` **or** `Undetermined`.
///
/// This is the fail-closed bool for [`is_canonical_repo_root`], its only
/// production caller, where "true" means "treat it as a repo root" — the
/// protective answer. It is deliberately NOT named `is_git_clone_root`: it can
/// be true for a path whose clone-ness was never established, and a two-state
/// name over a three-state world is the exact defect this replaced.
///
/// The census's worktree scans read [`probe_clone_rootness`] directly, because
/// "unknowable" costs the walk its wholeness and "a clone" does not.
///
/// The DELETE gate does not use it either. [`super::reclaim::remove_worktree`]
/// reads [`probe_clone_rootness`] directly, because it must distinguish "a clone —
/// refuse loudly" from "unknowable — refuse loudly for a different reason",
/// and because a bool cannot be made to fail closed for a caller that needs
/// the opposite polarity.
///
/// This is the STRUCTURAL distinction between a repo root and a linked
/// worktree, and it holds whatever the dir is NAMED: `git worktree add` writes
/// `.git` as a FILE containing a `gitdir:` pointer, while a clone keeps it as a
/// directory holding the object store.
///
/// Naming is not a reliable proxy for it. On 2026-07-31 the census cleared
/// `qontinui-coord-wt-prcreate-fix` — a 26.5 GB real clone — for removal purely
/// because its name matched the worktree pattern. Every place that decides
/// "repo root or worktree?" keys on [`probe_clone_rootness`] instead.
pub(crate) fn may_be_git_clone_root(path: &Path) -> bool {
    !probe_clone_rootness(path).permits_destructive_removal()
}

/// True iff `path` is a CANONICAL repo checkout (a repo root) rather than a
/// worktree of one: a `qontinui-*` dir whose `.git` is a directory — or whose
/// clone-ness could not be measured at all, which is folded in with the repo
/// roots because "unknowable" must not read as "removable worktree".
///
/// The test is structural [`may_be_git_clone_root`], not name-based. It subsumes
/// the `-wt-` / `-wt` name exclusions this predicate used to carry: a genuine
/// linked worktree has `.git` as a FILE and is excluded on that basis, so a
/// stray worktree dir still cannot be mis-treated as a repo root (the phantom
/// duplicate row under coord's `DISTINCT ON (device, repo, path)` read). What
/// the name test got WRONG, and this one gets right, is the converse: a real
/// clone that merely *looks* like a worktree is a repo root and is reported as
/// one.
pub(crate) fn is_canonical_repo_root(path: &Path) -> bool {
    path.file_name()
        .and_then(|n| n.to_str())
        .is_some_and(|name| name.starts_with("qontinui-"))
        && may_be_git_clone_root(path)
}

/// Run `git -C <canonical> worktree list --porcelain` and return the
/// `worktree <path>` lines as absolute paths. Best-effort: a non-git
/// dir or git failure yields an empty list, and notes the gap.
fn git_registered_worktrees(canonical: &Path, wholeness: &mut WalkWholeness) -> Vec<PathBuf> {
    let Some(canonical_str) = canonical.to_str() else {
        wholeness.note(|| format!("repo path is not UTF-8: {}", canonical.display()));
        return Vec::new();
    };
    let mut cmd = crate::process_helpers::no_window("git");
    cmd.args(["-C", canonical_str, "worktree", "list", "--porcelain"]);
    let stdout = match run_probe(
        cmd,
        CENSUS_GIT_LOCAL_TIMEOUT,
        "worktree_census: git worktree list",
    ) {
        ProbeOutcome::Captured(stdout) => stdout,
        ProbeOutcome::Degraded(reason) => {
            if mutant("ignore_git_failure") {
                return Vec::new();
            }
            wholeness.note(|| format!("git worktree list failed in {canonical_str}: {reason:?}"));
            return Vec::new();
        }
    };
    parse_worktree_list(&stdout, canonical, wholeness)
}

/// The paths in `git worktree list --porcelain` output, verbatim: a path may
/// end in a space, and `lines()` already drops a CRLF. Output that is not UTF-8
/// names a path this walk then looks for under a wrong name, which is a gap.
fn parse_worktree_list(
    stdout: &[u8],
    canonical: &Path,
    wholeness: &mut WalkWholeness,
) -> Vec<PathBuf> {
    let text = String::from_utf8_lossy(stdout);
    if matches!(text, std::borrow::Cow::Owned(_)) && !mutant("ignore_bad_utf8") {
        wholeness.note(|| format!("git worktree list in {} is not UTF-8", canonical.display()));
    }
    text.lines()
        .filter_map(|line| line.strip_prefix("worktree "))
        .map(|p| if mutant("trim_paths") { p.trim() } else { p })
        .map(PathBuf::from)
        .collect()
}

/// Sibling `<repo>-wt-*` dirs in the parent dir, plus per-repo
/// `.claude/worktrees/*` dirs. These catch worktrees not registered with
/// the canonical repo's `git worktree list`.
///
/// Both scans are NAME- and LOCATION-based, so both must reject a real clone
/// structurally: a dir named `<repo>-wt-<slug>` that carries its own object
/// store is a separate repository, never a worktree of `repo`. Without that
/// check the name match alone was enough to enter the reclaim candidate set —
/// which is how `qontinui-coord-wt-prcreate-fix` (a 26.5 GB clone) came to be
/// cleared for removal on 2026-07-31.
fn sibling_and_claude_worktrees(
    root: &Path,
    canonical: &Path,
    repo: &str,
    wholeness: &mut WalkWholeness,
) -> Vec<PathBuf> {
    let mut out = Vec::new();

    // Sibling `<repo>-wt-*` in the qontinui-root parent dir.
    let prefix = format!("{repo}-wt-");
    for path in wholeness.list_dir(root) {
        let is_sibling = path
            .file_name()
            .and_then(|n| n.to_str())
            .is_some_and(|name| name.starts_with(&prefix));
        if is_sibling && is_linked_worktree_dir(&path, wholeness) {
            out.push(path);
        }
    }

    // Per-repo `.claude/worktrees/*`.
    let claude_wts = canonical.join(".claude").join("worktrees");
    for path in wholeness.list_dir_if_present(&claude_wts) {
        if is_linked_worktree_dir(&path, wholeness) {
            out.push(path);
        }
    }

    out
}

/// A directory MEASURED not to be a clone. A clone is left out for what it is;
/// one whose clone-ness could not be measured is left out too, but may be a
/// worktree, so it is noted as a gap.
fn is_linked_worktree_dir(path: &Path, wholeness: &mut WalkWholeness) -> bool {
    if !wholeness.is_listed_dir(path) {
        return false;
    }
    match probe_clone_rootness(path) {
        CloneRootness::NotCloneRoot => true,
        CloneRootness::CloneRoot => false,
        CloneRootness::Undetermined if mutant("undetermined_is_a_clone") => false,
        CloneRootness::Undetermined => {
            wholeness.note(|| {
                format!(
                    "cannot tell whether {} is a clone: it or its `.git` is a link, or cannot \
                     be read; remove the link to let walks count as whole",
                    path.display()
                )
            });
            false
        }
    }
}

/// `dir` may hold one link per allocation into a data volume. With the volume
/// unmounted all of them dangle, and the worktrees behind them read as removed.
///
/// A dangling link is an ordinary leftover while the directory its target was
/// in is still there, so only "links, and no sign of the volume behind any" is
/// a gap. Limit: a volume mounted directly at that directory leaves an empty
/// mount point, which still exists, so its absence goes unseen here.
fn note_unread_worktree_links(dir: &Path, wholeness: &mut WalkWholeness) {
    if !wholeness.is_listed_dir(dir) {
        return;
    }
    let entries = wholeness.list_dir(dir);
    let mut links = entries.iter().filter(|p| p.is_symlink()).peekable();
    let volume_is_there = |link: &PathBuf| {
        link.exists()
            || !mutant("only_live_links_count")
                && std::fs::read_link(link)
                    .is_ok_and(|to| dir.join(to).parent().is_some_and(Path::is_dir))
    };
    if !mutant("ignore_dead_links") && links.peek().is_some() && !links.any(volume_is_there) {
        wholeness.note(|| {
            format!(
                "every link in {} dangles, and no directory they point into exists",
                dir.display()
            )
        });
    }
}

/// A registered worktree that is not found reads as removed, but not when the
/// worktree root it belongs to holds no directory at all: that is also what the
/// mount point of an unmounted volume looks like.
///
/// Accepted cost: a device whose last worktree was deleted by hand waits for
/// `git worktree prune` before a walk counts as whole.
fn note_unread_worktree_root(
    root: &Path,
    canonical: &Path,
    worktree: &Path,
    wholeness: &mut WalkWholeness,
) {
    let not_found =
        std::fs::metadata(worktree).is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound);
    if !not_found || wholeness.gap().is_some() {
        return;
    }
    let known_roots = [
        agent_worktree_root(canonical),
        root.join(SCRIPT_WORKTREE_ROOT_DIRNAME),
    ];
    // Git registers the resolved path, so the root is also tried resolved.
    let belongs_to = |dir: &&PathBuf| {
        path_is_within(dir, worktree)
            || std::fs::canonicalize(dir)
                .map(|real| comparable_path(&real))
                .is_ok_and(|real| path_is_within(Path::new(&real), worktree))
    };
    let Some(dir) = known_roots.iter().find(belongs_to) else {
        return;
    };
    let holds_a_dir = std::fs::read_dir(dir)
        .is_ok_and(|entries| entries.flatten().any(|entry| entry.path().is_dir()));
    if !holds_a_dir && !mutant("ignore_empty_root") {
        wholeness.note(|| {
            format!(
                "{} is not found and {} holds no directory (unmounted?); if it was deleted, \
                 run `git worktree prune`",
                worktree.display(),
                dir.display()
            )
        });
    }
}

/// Run a git query against a worktree, returning trimmed stdout on
/// success.
fn git_capture(worktree: &Path, args: &[&str]) -> Option<String> {
    let wt = worktree.to_str()?;
    let mut full: Vec<&str> = vec!["-C", wt];
    full.extend_from_slice(args);
    let mut cmd = crate::process_helpers::no_window("git");
    cmd.args(&full);
    // Bounded: this runs inside the 300s census walk, once per worktree per
    // subcommand. An `index.lock` held by a concurrent git used to park the
    // blocking-pool thread the whole walk runs on, permanently.
    let ProbeOutcome::Captured(stdout) =
        run_probe(cmd, CENSUS_GIT_LOCAL_TIMEOUT, "worktree_census: git")
    else {
        return None;
    };
    Some(String::from_utf8_lossy(&stdout).trim().to_string())
}

/// Refresh a repo's trunk remote-tracking ref, once per census tick.
///
/// Every ancestry / patch-id test in [`compute_landed_in_main`] runs against
/// whatever the local `origin/<trunk>` last happened to be. Nothing in this
/// module ever fetched, so a worktree that had not fetched since its PR
/// landed reported `landed_in_main = false` — confidently and wrongly.
/// Measured 2026-08-19: five of eleven canonical checkouts on this machine
/// held a stale trunk ref, including one fetched forty minutes earlier.
///
/// **Per REPO, never per worktree.** `refs/remotes/origin/*` lives in the
/// `.git` common dir, so every linked worktree of a repo shares one trunk
/// ref: fetching once refreshes all of them, and fetching per worktree would
/// multiply network calls for no additional information.
///
/// Best-effort throughout — a failure leaves the previous ref in place and
/// [`compute_landed_in_main`] simply answers from a staler trunk, exactly as
/// it did before this existed. The census walk is measured in hours and the
/// tick is [`DEFAULT_CENSUS_INTERVAL_SECS`] (300s), so one fetch per repo is
/// noise against the walk it precedes.
fn fetch_trunk(canonical: &Path) {
    let Some(dir) = canonical.to_str() else {
        return;
    };
    let Some(trunk) = resolve_trunk_ref(canonical) else {
        // No resolvable trunk — nothing to refresh, and inventing a
        // refspec here would be the guess `resolve_trunk_ref` refuses.
        return;
    };
    let Some(branch) = trunk.strip_prefix("origin/") else {
        return;
    };

    // A hung fetch would stall the whole walk. TWO bounds, deliberately:
    //
    //  * Git's own low-speed abort (give up on a transfer moving under
    //    1 KiB/s for 20s) plus `GIT_TERMINAL_PROMPT=0`. These are cheap and
    //    precise, but they only cover the HTTP transfer and the credential
    //    prompt — they do nothing for a hung SSH handshake, a stalled DNS
    //    lookup, or a `git-upload-pack` that accepts the connection and then
    //    goes quiet.
    //  * A hard [`CENSUS_GIT_FETCH_TIMEOUT`] via `run_probe`, which kills and
    //    reaps. This is the bound that actually guarantees the census's
    //    blocking-pool thread comes back; the comment that used to sit here
    //    claimed `std::process::Command` had no timeout available, which
    //    stopped being true when `process_helpers::run_with_timeout` shipped.
    let refspec = format!("refs/heads/{branch}:refs/remotes/origin/{branch}");
    let mut cmd = crate::process_helpers::no_window("git");
    cmd.args([
        "-C",
        dir,
        "fetch",
        "--quiet",
        "--no-tags",
        "origin",
        &refspec,
    ])
    .env("GIT_HTTP_LOW_SPEED_LIMIT", "1024")
    .env("GIT_HTTP_LOW_SPEED_TIME", "20")
    .env("GIT_TERMINAL_PROMPT", "0");
    match run_probe(
        cmd,
        CENSUS_GIT_FETCH_TIMEOUT,
        "worktree_census: git fetch trunk",
    ) {
        ProbeOutcome::Captured(_) => {
            debug!("worktree_census: refreshed {trunk} for {dir}");
        }
        ProbeOutcome::Degraded(reason) => {
            debug!("worktree_census: fetch {trunk} for {dir} degraded ({reason:?}) — staleness retained");
        }
    }
}

/// Compute G2 `landed_in_main` for a worktree using local git only.
///
/// The trunk is resolved per repo ([`resolve_trunk_ref`]), NOT assumed to be
/// `origin/main`, and it is refreshed once per census tick per repo
/// ([`fetch_trunk`]).
///
/// 1. `git merge-base --is-ancestor HEAD <trunk>` exit 0 → `Some(true)`
///    (HEAD is on the trunk via a true merge / fast-forward).
/// 2. Else `git cherry <trunk> HEAD`: if it emits ≥1 line and EVERY
///    line starts with `-`, every HEAD-unique commit has a patch-id
///    equivalent already on the trunk (rebase / cherry-pick) → `Some(true)`.
/// 3. Else `Some(false)` — there is genuinely-unlanded work.
/// 4. Any git failure / unresolvable trunk / detached oddity → `None`
///    (honest unknown; coord's gate treats `None` as not-landed).
///
/// Squash merges are deliberately NOT covered (the patch-id changes) —
/// coord handles those via the PR `close_cause='merged'` signal.
fn compute_landed_in_main(worktree: &Path) -> Option<bool> {
    // Require a resolvable trunk; without it we can't answer.
    let trunk = resolve_trunk_ref(worktree)?;

    let wt = worktree.to_str()?;

    // (1) Ancestry test — exit 0 means HEAD is an ancestor of the trunk.
    // A spawn failure OR a timeout is an honest unknown: we must not report
    // "not landed" for a question we could not ask.
    let mut cmd = crate::process_helpers::no_window("git");
    cmd.args(["-C", wt, "merge-base", "--is-ancestor", "HEAD", &trunk]);
    // `run_probe_QUIET`: `--is-ancestor` answers with its EXIT CODE, so exit 1
    // ("not an ancestor") is this probe's ordinary negative answer and the
    // documented path into the patch-id test below — not a fault. The loud
    // variant logged it at WARN, which on a box with many worktrees is pure
    // noise that buries real ones: measured 1173 of 1306 runner warnings in a
    // single 15-minute window on merytshost, 2026-09-07, every one with an
    // EMPTY stderr. A genuine failure (spawn error, timeout, exit >1) still
    // degrades and is still reported.
    match run_probe_quiet(
        cmd,
        CENSUS_GIT_LOCAL_TIMEOUT,
        "worktree_census: merge-base --is-ancestor",
    ) {
        ProbeOutcome::Captured(_) => return Some(true),
        // Exit 1 is the legitimate "not an ancestor" answer — fall through to
        // the patch-id test below.
        ProbeOutcome::Degraded(DegradeReason::Status) => {}
        ProbeOutcome::Degraded(_) => return None,
    }

    // (2) Patch-id test via `git cherry`. Lines starting `-` are commits
    // whose patch-id already exists on the upstream; `+` lines are
    // genuinely-unlanded. ALL lines must be `-` (and there must be ≥1).
    let cherry = git_capture(worktree, &["cherry", &trunk, "HEAD"])?;
    let mut saw_line = false;
    for line in cherry.lines() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        saw_line = true;
        if !line.starts_with('-') {
            // A `+` (unlanded) line → not fully landed.
            return Some(false);
        }
    }
    if saw_line {
        // Every line was `-` → all HEAD-unique commits already upstream.
        return Some(true);
    }

    // (3) No cherry lines + not an ancestor: HEAD == the trunk tip would
    // have been caught by the ancestry test, so this is the no-info case —
    // treat as not landed (there is nothing showing it landed).
    Some(false)
}

/// Ξ_Worktree P7.3 — current branch of the canonical checkout
/// (`git symbolic-ref --short HEAD`). `None` on detached HEAD (the command
/// errors), an empty result, or any git failure.
pub(crate) fn compute_canonical_branch(canonical: &Path) -> Option<String> {
    git_capture(canonical, &["symbolic-ref", "--short", "HEAD"]).filter(|s| !s.is_empty())
}

/// Ξ_Worktree P7.3 — dirty bit of the canonical checkout
/// (`git status --porcelain --untracked-files=all` non-empty — an untracked
/// file hidden by `status.showUntrackedFiles=no` still counts). `Some(true)` when there are
/// uncommitted changes, `Some(false)` when clean, `None` on a git failure
/// (fail-OPEN to `None` is fine: coord reads `None` as unsafe). This is the
/// P1-clean precondition input for SharedBranch.
pub(crate) fn compute_canonical_is_dirty(canonical: &Path) -> Option<bool> {
    git_capture(canonical, super::dirty::STATUS_PORCELAIN_ALL_UNTRACKED)
        .map(|s| !s.trim().is_empty())
}

/// Ξ_Worktree P7.3 — advisory base-divergence summary for the canonical
/// checkout. Never errors the census; falls back gracefully:
///
/// * On the repo's own trunk branch → `Some("on:<trunk>")`.
/// * Otherwise, with the trunk ref resolvable →
///   `Some("on:<branch>;<behind>\t<ahead>")` from
///   `git rev-list --count --left-right <trunk>...HEAD`.
/// * Otherwise (unresolvable trunk, detached HEAD, git failure) → just
///   the branch name `Some("on:<branch>")`, or `None` if even the branch is
///   unresolvable.
///
/// Shares [`resolve_trunk_ref`] with [`compute_landed_in_main`]. It used to
/// hardcode `main` twice — an `if branch == "main"` early return and an
/// `origin/main...HEAD` range — so on a `master`-trunk repo it silently
/// degraded to the bare branch name with no ahead/behind, feeding the
/// operator a wrong-but-plausible advisory.
fn compute_canonical_base_divergence(canonical: &Path) -> Option<String> {
    let branch = compute_canonical_branch(canonical)?;
    let trunk = resolve_trunk_ref(canonical);
    // On the trunk branch itself there is no divergence to report.
    if let Some(t) = trunk.as_deref() {
        if t.strip_prefix("origin/") == Some(branch.as_str()) {
            return Some(format!("on:{branch}"));
        }
    }
    // Best-effort ahead/behind vs the trunk. `--left-right` on the
    // symmetric-difference `A...B` prints `<behind>\t<ahead>`. An
    // unresolvable trunk makes this fail → fall back to just the branch name.
    let Some(trunk) = trunk else {
        return Some(format!("on:{branch}"));
    };
    let range = format!("{trunk}...HEAD");
    match git_capture(canonical, &["rev-list", "--count", "--left-right", &range]) {
        Some(lr) if !lr.is_empty() => Some(format!("on:{branch};{lr}")),
        _ => Some(format!("on:{branch}")),
    }
}

/// Build the census row for a single worktree dir.
fn capture_worktree(repo: &str, worktree: &Path) -> WorktreeCensus {
    // Run provenance: WHICH dir this worktree's builds write to, and whether
    // that dir is a shared pool slot. Filesystem-only + cheap (a couple of
    // `is_file` probes plus at most one small TOML parse) — no git spawn.
    capture_worktree_with(
        repo,
        worktree,
        resolve_build_target_live(worktree),
        &super::reclaim::probe_building_for_census,
    )
}

/// [`capture_worktree`] with the build target already resolved and the
/// in-flight-build probe supplied, so a test can drive the whole row builder
/// without the live `CARGO_TARGET_DIR` (which a `cargo-guard.sh` test run sets
/// for itself) leaking into the row, and without the HOST's process table
/// deciding `building`: production passes
/// [`super::reclaim::probe_building_for_census`], whose Linux snapshot is
/// box-wide, so another build on a shared CI host whose dir cannot be read
/// turns every row's `building` into UNKNOWN (finding `b583b390`).
fn capture_worktree_with(
    repo: &str,
    worktree: &Path,
    build_target: BuildTarget,
    probe_build: &dyn Fn(&Path) -> super::reclaim::CensusBuild,
) -> WorktreeCensus {
    let branch =
        git_capture(worktree, &["symbolic-ref", "--short", "HEAD"]).filter(|s| !s.is_empty());
    let head_sha = git_capture(worktree, &["rev-parse", "HEAD"]).filter(|s| !s.is_empty());

    // ONE spawn for two facts. `%ct%n%B` puts the committer epoch on the
    // first line and the full commit body after it, so reading the
    // `Session-Id:` trailer costs NOTHING on a walk that already takes 33
    // minutes -- the alternative (a second `git log`) would have added
    // ~1,250 process spawns per census.
    let head_log = git_capture(worktree, &["log", "-1", "--format=%ct%n%B"]);
    let (head_epoch_raw, head_body) = match head_log.as_deref() {
        Some(s) => match s.split_once('\n') {
            Some((ct, body)) => (Some(ct), body),
            // A single line: an empty commit message. The capture is then
            // just the epoch -- degrade the trailer half, never the
            // timestamp.
            None => (Some(s), ""),
        },
        None => (None, ""),
    };
    let head_age_secs = head_epoch_raw
        .map(str::trim)
        .and_then(|s| s.parse::<i64>().ok())
        .map(|committed| chrono::Utc::now().timestamp().saturating_sub(committed));
    let (head_session_id, head_session_name) = super::custody::parse_session_trailers(head_body);

    // is_dirty — reclaim-scoped: `git status --porcelain` MINUS the runner's
    // own untracked scaffolding (`.claude/`, `.coord-mcp-status`, `.mcp.json`).
    // Plain non-emptiness marked ~34% of agent worktrees dirty forever purely
    // because the runner provisioned them, which made them permanently
    // unreclaimable. See `super::dirty` for the full rationale and scope.
    //
    // ## An unreadable tree publishes `true`, not `false`
    //
    // This used to be `git_capture(..).map(..).unwrap_or(false)`, and
    // `git_capture` folds a KILLED, TIMED-OUT child into the same `None` as a
    // clean non-zero exit. That made a wedged git publish
    // `is_dirty = false` — a confident "no uncommitted work" — which is coord's
    // green light: the G1 gate (`worktree_reclaim.rs`, "never act on a dirty
    // worktree — inviolable") passes, a `Remove` instruction is issued, and the
    // runner's execution-time re-check ([`super::reclaim::worktree_is_dirty`])
    // re-runs the SAME wedged git and degrades the SAME way. A git stuck across
    // one 300s census tick and one 300s reclaim tick therefore deleted
    // uncommitted work.
    //
    // **Why `true` rather than widening the field to `Option<bool>`** (the
    // shape its sibling `canonical_is_dirty` uses): coord's ingest DTO declares
    // `#[serde(default)] pub is_dirty: bool` (`crates/coord/src/
    // worktree_census.rs`). `serde(default)` covers a MISSING field, not an
    // explicit `null` — posting `"is_dirty": null` fails deserialization for the
    // whole census body, so every runner on the fleet would stop reporting until
    // a matching coord change shipped. `true` needs no coord change at all and
    // is already the value coord's inviolable G1 gate reads as "never act"
    // (`DeferReason::Dirty`). Fail-closed, wire-compatible, and it defers rather
    // than deletes.
    //
    // The carve-out (a dir with NO `.git` stays clean) and the
    // degrade-is-never-clean rule are decided once, in `super::dirty`, so this
    // row and the reclaim executor can never disagree.
    // The verdict is kept whole so BOTH halves of it reach the wire: the
    // fail-closed bool coord's G1 gate reads, and whether that bool was
    // actually measured (`is_dirty_known`). Collapsing to the bool here is
    // what left the orphan report unable to tell a measured WIP tree from an
    // unreadable one.
    let dirty_verdict = super::dirty::probe_reclaim_dirty(
        worktree,
        CENSUS_GIT_LOCAL_TIMEOUT,
        "worktree_census: git status --porcelain",
    );
    let is_dirty = dirty_verdict.as_conservative_bool();
    let is_dirty_known = dirty_verdict.is_known();

    let (nm_present, nm_is_junction, nm_bytes, nm_exclusive_bytes) =
        measure_dir(&worktree.join("node_modules"));
    let (target_present, target_is_junction, target_bytes, target_exclusive_bytes) =
        measure_dir(&target_dir_for(worktree));

    // G6 shadow-mode: held-cargo-lock-only build probe for the FLEET census
    // (NOT the reclaim executor's `probe_building`, which also counts recent
    // file activity — editor saves / git ops are not builds and over-reported
    // coord's build-concurrency gauge). Phase 2 of
    // `plans/2026-06-08-coord-build-slot-budget-saturation-fix.md`. On Linux it
    // OBSERVES the build: a confirmed `.cargo-lock` holder running in this
    // worktree, and the target root it locks.
    let census_build = probe_build(worktree);
    let building = census_build.building;

    // Run provenance: WHICH dir this worktree's builds write to, and whether
    // that dir is a shared pool slot. An observed in-flight build reports the
    // target it actually locks (plan
    // `2026-11-19-coord-prices-every-building-linux-agent-worktree-as-a-dedicated-target`
    // D1): a wrapper build in a linked worktree locks the primary's shared
    // target, and coord prices a `build_target_dir` inside the worktree as a
    // whole dedicated target. Otherwise the predicted dir the caller resolved
    // ([`capture_worktree`]).
    let build_target = match census_build.target_dir.as_deref() {
        Some(observed) => observed_build_target(observed),
        None => build_target,
    };

    // WIP custody (Phase 3). Two bounded FILE READS on the hit path, ONE on
    // the miss path, and no subprocess at any point — `$GIT_DIR` comes from
    // the worktree's `.git` FILE (`gitdir: <path>`), never from a
    // `git rev-parse` spawn and never reconstructed from the worktree path
    // (git disambiguates admin-dir collisions, so it is not derivable).
    let custody = super::custody::read_custody(worktree);
    // Every per-session slot, not just the newest-wins mirror above — the
    // mirror collapses cohabiting sessions to one. Same bounded, spawn-free
    // reads (one directory listing plus one read per slot).
    let custody_occupants = occupants_from_slots(&super::custody::read_custody_slots(worktree));

    let last_access_mtime = std::fs::metadata(worktree)
        .ok()
        .and_then(|m| m.modified().ok())
        .map(|t| chrono::DateTime::<chrono::Utc>::from(t).to_rfc3339());

    let dir_created_at = super::reclaim::dir_birth_time(worktree).map(|t| t.to_rfc3339());

    let attributable_bytes = reclaimable_footprint(
        nm_bytes,
        nm_exclusive_bytes,
        target_bytes,
        target_exclusive_bytes,
    );

    // G2: ancestry/patch-id "landed in the repo's trunk" — local git only,
    // None when undeterminable (unresolvable trunk, git failure).
    let landed_in_main = compute_landed_in_main(worktree);

    // Ξ_Worktree P7.3 — canonical-checkout state (per-REPO, not per-worktree;
    // it's fine that every worktree row of a repo carries the same values —
    // coord reads one row per repo). Resolve the canonical path for this
    // repo; a missing/unresolvable canonical → all three facts are None
    // (`.and_then` off the canonical Option), which coord reads as unsafe.
    let canonical = super::canonical_paths::default_canonical_path(repo).ok();
    let canonical_current_branch = canonical.as_deref().and_then(compute_canonical_branch);
    let canonical_is_dirty = canonical.as_deref().and_then(compute_canonical_is_dirty);
    let canonical_base_divergence = canonical
        .as_deref()
        .and_then(compute_canonical_base_divergence);

    WorktreeCensus {
        repo: repo.to_string(),
        path: normalize_path_str(worktree),
        branch,
        head_sha,
        head_age_secs,
        is_dirty,
        is_dirty_known,
        nm_present,
        nm_is_junction,
        nm_bytes,
        nm_exclusive_bytes,
        target_present,
        target_is_junction,
        target_bytes,
        target_exclusive_bytes,
        build_target_dir: build_target.dir,
        build_slot: build_target.slot,
        build_target_volume_path: build_target.volume_path,
        worktree_volume_path: resolved_volume_path(worktree),
        last_access_mtime,
        dir_created_at,
        attributable_bytes,
        landed_in_main,
        building,
        canonical_current_branch,
        canonical_is_dirty,
        canonical_base_divergence,
        custody_session_id: custody.as_ref().and_then(|c| c.session_id.clone()),
        custody_session_name: custody.as_ref().and_then(|c| c.session_name.clone()),
        custody_last_seen: custody.as_ref().and_then(|c| c.last_seen.clone()),
        custody_last_seen_epoch: custody.as_ref().and_then(|c| c.last_seen_epoch),
        custody_work_unit_id: custody.as_ref().and_then(|c| c.work_unit_id.clone()),
        custody_plan_slug: custody.as_ref().and_then(|c| c.plan_slug.clone()),
        custody_intent: custody.as_ref().and_then(|c| c.intent.clone()),
        custody_wip_ref: custody.as_ref().and_then(|c| c.wip_ref.clone()),
        custody_wip_commit: custody.as_ref().and_then(|c| c.wip_commit.clone()),
        custody_wip_state: custody.as_ref().and_then(|c| c.wip_state.clone()),
        custody_occupants,
        head_session_id,
        head_session_name,
    }
}

/// Enumerate every worktree under `root`, dedup by canonical path, build a
/// census row for each, and hand each row to `on_row` as soon as it is
/// captured (the chunked-emission feed — a row costs ~2s of git spawns, so
/// push-per-row is what lets chunks flow DURING the walk).
///
/// Returns whether the walk was whole: a worktree that could not be looked for
/// is missing from the rows exactly as a removed one is.
fn enumerate_worktrees_with(root: &Path, on_row: &mut dyn FnMut(WorktreeCensus)) -> WalkWholeness {
    let mut wholeness = WalkWholeness::default();
    // Discover the governed repos: every top-level `qontinui-*` dir with
    // a `.git` (matches fleet::tree_publisher's notion of a governed
    // repo, but here it's the canonical checkout we anchor the worktree
    // search on).
    let mut repo_roots: Vec<(String, PathBuf)> = Vec::new();
    for path in wholeness.list_dir(root) {
        let name = match path.file_name().and_then(|n| n.to_str()) {
            // Only these can be repo roots, so only these may cost the walk
            // its wholeness when they cannot be read.
            Some(n) if n.starts_with("qontinui-") || mutant("examine_every_entry") => n.to_string(),
            Some(SCRIPT_WORKTREE_ROOT_DIRNAME) if !mutant("skip_agent_worktrees") => {
                if mutant("walk_skips_the_links") {
                    wholeness.is_listed_dir(&path);
                    continue;
                }
                note_unread_worktree_links(&path, &mut wholeness);
                continue;
            }
            _ => continue,
        };
        // Canonical checkout: `qontinui-*` whose `.git` is a DIRECTORY.
        // Linked worktrees are excluded structurally (their `.git` is a
        // file) — they're discovered as worktrees OF their repo, not as
        // repos themselves.
        if wholeness.is_listed_dir(&path) && is_canonical_repo_root(&path) {
            repo_roots.push((name, path));
        }
    }

    let mut seen: HashSet<String> = HashSet::new();

    for (repo, canonical) in &repo_roots {
        // Also try the canonical-path resolver so a repo whose dir name
        // differs from its slug still anchors correctly. (For the flat
        // layout the two agree.)
        let _ = default_canonical_path(repo);

        // Refresh this repo's trunk ONCE, before any of its worktrees are
        // captured. `refs/remotes/origin/*` lives in the shared `.git`
        // common dir, so this single fetch is what makes `landed_in_main`
        // fresh for EVERY worktree of the repo below. Best-effort: on
        // failure the walk proceeds against the staler trunk, exactly as it
        // did before this call existed.
        fetch_trunk(canonical);

        let mut candidates = git_registered_worktrees(canonical, &mut wholeness);
        for worktree in &candidates {
            note_unread_worktree_root(root, canonical, worktree, &mut wholeness);
        }
        candidates.extend(sibling_and_claude_worktrees(
            root,
            canonical,
            repo,
            &mut wholeness,
        ));
        // The canonical tree itself is reported too (it's a worktree of
        // the repo and its node_modules/target footprint matters).
        candidates.push(canonical.clone());

        for wt in candidates {
            if !wholeness.is_dir(&wt) {
                continue;
            }
            let key = dedup_key(&wt);
            if !seen.insert(key) {
                continue;
            }
            on_row(capture_worktree(repo, &wt));
        }
    }
    wholeness
}

// ---------------------------------------------------------------------------
// The walk + spawn.
// ---------------------------------------------------------------------------

/// The census walk, chunked: enumerate every worktree under `root`, streaming
/// each row through a [`ChunkEmitter`] onto `tx` (a chunk every
/// `QONTINUI_CENSUS_CHUNK_ROWS` rows or `QONTINUI_CENSUS_CHUNK_SECS` seconds,
/// whichever first), then compute the volume reports and emit them on the
/// FINAL chunk only. Returns the complete census body for the walk-completion
/// snapshot replace.
///
/// Synchronous — always run on the blocking pool ([`stream_walk`] is the
/// only caller, and [`build_and_publish`] the only place a walk starts).
fn build_census_chunked(
    root: &Path,
    device_id: Uuid,
    tenant_id: Option<Uuid>,
    tx: tokio::sync::mpsc::UnboundedSender<CensusChunk>,
) -> WorktreeCensusReq {
    let mut emitter = ChunkEmitter::new(
        Chunker::new(
            census_chunk_rows(),
            Duration::from_secs(census_chunk_secs()),
        ),
        tx,
    );
    let mut worktrees: Vec<WorktreeCensus> = Vec::new();
    let wholeness = enumerate_worktrees_with(root, &mut |row| {
        worktrees.push(row.clone());
        emitter.on_row(row);
    });

    let paths: Vec<PathBuf> = worktrees.iter().map(|w| PathBuf::from(&w.path)).collect();
    // ONE `sysinfo::Disks` enumeration per walk: the wire volumes and the
    // low-disk alarm's volumes are both derived from this reading.
    let mounts = mounts();
    let volumes = collect_volumes(&mounts, &paths, inodes_at);
    emitter.finish(volumes.clone(), wholeness);

    let req = WorktreeCensusReq {
        device_id,
        tenant_id,
        volumes,
        worktrees,
        cargo_locks: None,
        temp_volumes: None,
        walk_complete: None,
    };
    // Low-free-space alarm — a LEADING signal so low disk surfaces here rather
    // than as phantom cargo build failures (`os error 112`). Runs on every
    // completed walk regardless of coord reachability. Read-only.
    let _alarms = warn_on_walked_low_disk(
        &mounts,
        &req,
        declared_external_mount().as_deref(),
        &essential_paths(),
        LowDiskFloors::from_env(),
    );
    req
}

/// Env override (bytes) for the low-disk WARN floor. Default ~100 GB.
pub const LOW_DISK_WARN_BYTES_ENV: &str = "COORD_LOW_DISK_WARN_BYTES";
/// Env override (bytes) for the critical-disk ERROR floor. Default ~25 GB.
pub const LOW_DISK_CRIT_BYTES_ENV: &str = "COORD_LOW_DISK_CRIT_BYTES";
const DEFAULT_LOW_DISK_WARN_BYTES: u64 = 100 * 1024 * 1024 * 1024;
const DEFAULT_LOW_DISK_CRIT_BYTES: u64 = 25 * 1024 * 1024 * 1024;

fn env_bytes(name: &str, default: u64) -> u64 {
    std::env::var(name)
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(default)
}

/// Which floor a volume's free space is under.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LowDiskLevel {
    /// Under the critical floor ([`LOW_DISK_CRIT_BYTES_ENV`]).
    Critical,
    /// Under the warn floor ([`LOW_DISK_WARN_BYTES_ENV`]), above the critical one.
    Warn,
}

/// The two low-disk floors, read ONCE per alarm pass
/// ([`LowDiskFloors::from_env`]) and handed to every decision made on them.
/// The publisher's "look for in-use paths?" gate and the verdict that uses
/// those paths therefore cannot read two different pairs of floors.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct LowDiskFloors {
    warn: u64,
    crit: u64,
}

impl LowDiskFloors {
    /// From the environment overrides, or the defaults.
    fn from_env() -> Self {
        Self {
            warn: env_bytes(LOW_DISK_WARN_BYTES_ENV, DEFAULT_LOW_DISK_WARN_BYTES),
            crit: env_bytes(LOW_DISK_CRIT_BYTES_ENV, DEFAULT_LOW_DISK_CRIT_BYTES),
        }
    }

    /// Does the in-use rule govern `v`? True for a removable volume, and for
    /// a fixed one whose total is at or below the critical floor: such a
    /// volume (an EFI system partition, a small boot partition) is under the
    /// critical floor however empty it is, so an absolute-floor alarm on it
    /// carries no information unless the runner uses it.
    ///
    /// Never for the POSIX root `/`: a full root disk breaks the box whether
    /// or not a worktree is on it, so a small fixed `/` (a VM with `/home` on
    /// another disk) alarms like any large fixed volume. The Windows system
    /// drive and the runner's own config, data and log dirs are kept in use
    /// by [`essential_paths`] at the alarm's edges instead, because naming
    /// them takes the environment.
    fn in_use_rule_applies(&self, v: &VolumeReport) -> bool {
        v.removable || (v.total_bytes <= self.crit && v.volume != "/")
    }

    /// The floor `free_bytes` is under, or `None` when it is above both.
    ///
    /// Critical is tested first, and the overrides do not enforce an order: a
    /// critical floor set ABOVE the warn floor still makes everything under
    /// it Critical. So "under a floor" means under `max(warn, crit)`, and
    /// every gate on it must use this method rather than the warn floor alone.
    fn level(&self, free_bytes: u64) -> Option<LowDiskLevel> {
        if free_bytes < self.crit {
            Some(LowDiskLevel::Critical)
        } else if free_bytes < self.warn {
            Some(LowDiskLevel::Warn)
        } else {
            None
        }
    }
}

/// What [`low_disk_alarms`] decided for one set of volumes.
#[derive(Debug, Default)]
struct LowDiskVerdict<'a> {
    /// Volumes under a floor that the alarm speaks for, each with its level.
    alarms: Vec<(&'a VolumeReport, LowDiskLevel)>,
    /// Volumes under a floor the alarm does not speak for, each with why.
    /// Silenced; [`log_low_disk_verdict`] logs each once per process so a
    /// missing alarm can be explained.
    suppressed: Vec<(&'a VolumeReport, LowDiskSuppression)>,
}

/// Why [`low_disk_alarms`] silenced a volume under a floor.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LowDiskSuppression {
    /// Read-only: its free space is not a capacity question.
    ReadOnly,
    /// Removable, or fixed but no larger than the critical floor, and nothing
    /// the runner uses is on it.
    NotInUse,
}

/// PURE: which volumes under a floor the low-disk alarm speaks for.
///
/// A volume under a floor alarms, unless it is REMOVABLE and nothing the
/// runner uses is on it. The floors are absolute (25 GiB / 100 GiB by
/// default), so a small thumb drive is under the critical floor however empty
/// it is. On 2026-10-27 spaceship logged `CRITICAL low disk on E: — 3.7 GB
/// free (98.0%)` 228 times in twenty hours, for a ~3.8 GiB stick holding BIOS
/// files that no worktree path ever referenced (plan
/// `2026-10-28-runner-spawn-bursts-overwhelm-the-box-beyond-the-continuation-cap`
/// Phase 7). An alarm that fires on a stick the runner never writes to trains
/// the reader to ignore the line that matters.
///
/// `in_use` is what decides "in use" for a removable volume:
///
/// * `Some(paths)` — the volume is in use when one of `paths` (see
///   [`in_use_paths`]) or the declared external volume's mount
///   (`external_mount`) resolves to it through [`volume_holding`].
/// * `None` — UNKNOWN: the runner does not yet know where its worktrees are
///   (a primary with no census snapshot since start; see
///   [`publisher_probe_from`]). Every removable volume under a floor then
///   alarms. An unknown is not evidence the volume is unused.
///
/// A READ-ONLY volume never alarms: it reads 0 free by construction (nawa's
/// `/mnt/winiso` ISO), nothing can consume it, and a full one is its normal
/// state (plan
/// `2026-11-03-devops-headroom-grades-read-only-and-esp-volumes-against-the-disk-floor`
/// Phase 4).
///
/// A FIXED volume whose total is at or below the critical floor follows the
/// same in-use rule as a removable one ([`LowDiskFloors::in_use_rule_applies`]):
/// a 1 GB EFI system partition is "under the 25 GiB floor" however empty it
/// is, so the alarm speaks for it only when the runner uses it.
///
/// Any other FIXED volume is never filtered. "How much disk is left,
/// anywhere?" is the publisher's question, and an internal disk filling up is
/// the runner's problem whether or not a worktree is on it.
fn low_disk_alarms<'a>(
    volumes: &'a [VolumeReport],
    in_use: Option<&[PathBuf]>,
    external_mount: Option<&Path>,
    floors: LowDiskFloors,
) -> LowDiskVerdict<'a> {
    // Resolved only once a volume the in-use rule governs is under a floor,
    // so a box with only large fixed volumes never walks the paths.
    let mut held: Option<HashSet<&str>> = None;
    let mut verdict = LowDiskVerdict::default();
    for v in volumes {
        let Some(level) = floors.level(v.free_bytes) else {
            continue;
        };
        if v.read_only {
            verdict.suppressed.push((v, LowDiskSuppression::ReadOnly));
            continue;
        }
        if let (true, Some(paths)) = (floors.in_use_rule_applies(v), in_use) {
            let held = held.get_or_insert_with(|| volumes_in_use(volumes, paths, external_mount));
            if !held.contains(v.volume.as_str()) {
                verdict.suppressed.push((v, LowDiskSuppression::NotInUse));
                continue;
            }
        }
        verdict.alarms.push((v, level));
    }
    verdict
}

/// The keys of the volumes in `volumes` that hold one of `paths` or the
/// declared external volume's mount.
fn volumes_in_use<'a>(
    volumes: &'a [VolumeReport],
    paths: &[PathBuf],
    external_mount: Option<&Path>,
) -> HashSet<&'a str> {
    paths
        .iter()
        .map(PathBuf::as_path)
        .chain(external_mount)
        .filter_map(|p| volume_holding(volumes, p))
        .map(|v| v.volume.as_str())
        .collect()
}

/// The volume in `volumes` that holds `path`: of the volumes whose key holds
/// it ([`volume_key_holds`]), the one with the longest key.
///
/// The same longest-mount preference as
/// [`crate::ci_node::admission::pick_volume`], but NOT the same matcher:
/// `pick_volume` compares raw mount paths with `Path::starts_with`, while this
/// compares the separator-normalized [`volume_key`] strings — case-insensitive
/// for a drive-lettered key, with a `\\?\` prefix dropped. The two can
/// disagree on an unusual spelling of the same path.
fn volume_holding<'a>(volumes: &'a [VolumeReport], path: &Path) -> Option<&'a VolumeReport> {
    let path = comparable_path(path);
    volumes
        .iter()
        .filter(|v| volume_key_holds(&v.volume, &path))
        .max_by_key(|v| v.volume.trim_end_matches('/').len())
}

/// `path` in the separator-normalized form [`volume_key`] produces, with a
/// Windows verbatim prefix dropped so a canonicalized path still compares
/// against the plain key ([`strip_verbatim_prefix`]).
pub(super) fn comparable_path(path: &Path) -> String {
    strip_verbatim_prefix(&normalize_path_str(path))
}

/// Drop a Windows verbatim prefix from an already forward-slashed path.
///
/// `canonicalize` on Windows yields `\\?\D:\...` for a drive path and
/// `\\?\UNC\srv\share\...` for a UNC share. (What it yields for a mapped
/// network drive is unverified here.)
/// Forward-slashed, those are `//?/D:/...` -> `D:/...`, and `//?/UNC/srv/share/...`
/// -> `//srv/share/...` — the proper UNC form, which is how [`volume_key`]
/// spells a share's mount. Stripping only `//?/` from the UNC form would leave
/// `UNC/srv/share/...`, a relative-looking string that matches no volume key
/// and that coord would still prefer over the lexical path. The `UNC` marker
/// is matched case-insensitively, as Windows treats it.
fn strip_verbatim_prefix(normalized: &str) -> String {
    const VERBATIM_UNC: &str = "//?/UNC/";
    let split = (
        normalized.get(..VERBATIM_UNC.len()),
        normalized.get(VERBATIM_UNC.len()..),
    );
    if let (Some(head), Some(rest)) = split {
        if head.eq_ignore_ascii_case(VERBATIM_UNC) {
            return format!("//{rest}");
        }
    }
    match normalized.strip_prefix("//?/") {
        Some(rest) => rest.to_string(),
        None => normalized.to_string(),
    }
}

/// Does the mount a volume is keyed under ([`volume_key`]) hold `path`, which
/// is already [`comparable_path`]-normalized? A prefix match on a component
/// boundary (`D:/data` holds `D:/data/x`, not `D:/database`), case-insensitive
/// for a drive-lettered key because Windows paths are.
fn volume_key_holds(key: &str, path: &str) -> bool {
    let key = key.trim_end_matches('/');
    if key.is_empty() {
        // The POSIX root `/` holds every absolute POSIX path.
        return path.starts_with('/');
    }
    let (key, path) = if drive_letter_of(Path::new(key)).is_some() {
        (key.to_lowercase(), path.to_lowercase())
    } else {
        (key.to_string(), path.to_string())
    };
    path == key
        || path
            .strip_prefix(key.as_str())
            .is_some_and(|rest| rest.starts_with('/'))
}

/// Volume keys whose low-disk suppression has already been logged this process.
static LOW_DISK_SUPPRESSED_LOGGED: OnceLock<Mutex<HashSet<String>>> = OnceLock::new();

/// True the FIRST time `key` is offered to `seen`, false on every repeat.
/// Cell-parametrized so the once-per-key rule is testable without the global.
fn first_low_disk_suppression(seen: &Mutex<HashSet<String>>, key: &str) -> bool {
    seen.lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .insert(key.to_string())
}

/// Emit an `error!`/`warn!` per volume [`low_disk_alarms`] names. A leading
/// signal for the disk-full condition that otherwise only manifests as
/// phantom cargo build failures. Read-only; best-effort logging only.
///
/// Every input is passed straight to [`low_disk_alarms`]. The callers read
/// the declared external volume ([`declared_external_mount`]) and the floors
/// ([`LowDiskFloors::from_env`]) at their edge, so this function reads nothing
/// from the environment.
///
/// Returns whether it ACTUALLY emitted an alarm — see
/// [`log_low_disk_verdict`]. The throttled wrapper needs that answer:
/// stamping the throttle epoch on a healthy (silent) tick lets a routine 60 s
/// sample consume the alarm's budget and suppress the FIRST CRITICAL line of a
/// real emergency — see [`warn_on_low_disk_throttled`].
#[must_use]
fn warn_on_low_disk(
    volumes: &[VolumeReport],
    in_use: Option<&[PathBuf]>,
    external_mount: Option<&Path>,
    floors: LowDiskFloors,
) -> bool {
    log_low_disk_verdict(&low_disk_alarms(volumes, in_use, external_mount, floors))
}

/// Log one verdict: an `error!`/`warn!` per alarm, and ONE `info!` per
/// process for each removable volume it silenced, so a missing alarm can be
/// explained from the log. Returns whether an alarm was emitted (the
/// suppression `info!` does not count).
fn log_low_disk_verdict(verdict: &LowDiskVerdict<'_>) -> bool {
    const GB: f64 = 1_073_741_824.0;
    let seen = LOW_DISK_SUPPRESSED_LOGGED.get_or_init(|| Mutex::new(HashSet::new()));
    for (v, why) in &verdict.suppressed {
        if first_low_disk_suppression(seen, &v.volume) {
            let reason = match why {
                LowDiskSuppression::ReadOnly => "read-only",
                LowDiskSuppression::NotInUse if v.removable => {
                    "removable, under floor, not in use by this instance"
                }
                LowDiskSuppression::NotInUse => {
                    "small fixed volume (no larger than the critical floor), \
                     not in use by this instance"
                }
            };
            info!(
                "worktree_census: {} {reason}; low-disk alarm suppressed ({:.1} GB free). \
                 Logged once per process.",
                v.volume,
                v.free_bytes as f64 / GB
            );
        }
    }
    for (v, level) in &verdict.alarms {
        let free_gb = v.free_bytes as f64 / GB;
        let pct = if v.total_bytes > 0 {
            v.free_bytes as f64 / v.total_bytes as f64 * 100.0
        } else {
            100.0
        };
        match level {
            LowDiskLevel::Critical => tracing::error!(
                "worktree_census: CRITICAL low disk on {} — {:.1} GB free ({:.1}%). \
                 Builds will manufacture phantom failures (os error 112). Arm \
                 COORD_ORPHAN_TARGET_REAP_ENABLED and/or reclaim target dirs.",
                v.volume,
                free_gb,
                pct
            ),
            LowDiskLevel::Warn => warn!(
                "worktree_census: low disk on {} — {:.1} GB free ({:.1}%).",
                v.volume, free_gb, pct
            ),
        }
    }
    !verdict.alarms.is_empty()
}

/// The declared external volume's mount ([`crate::external_volume::declared`]),
/// read at the alarm's two edges — the census walk and the publisher probe —
/// and handed down from there.
fn declared_external_mount() -> Option<PathBuf> {
    crate::external_volume::declared().map(|v| v.mount)
}

/// The paths that keep a volume in use whatever the census holds: the
/// system root (`/`, or `%SystemDrive%\` on Windows) and the runner's own
/// config, data and log dirs. Read at the alarm's two edges and appended to
/// the in-use paths, so a small fixed volume holding one of them alarms
/// rather than being treated like an unused EFI partition (see
/// [`LowDiskFloors::in_use_rule_applies`]).
fn essential_paths() -> Vec<PathBuf> {
    let mut paths = Vec::new();
    if cfg!(windows) {
        if let Some(drive) = std::env::var_os("SystemDrive").filter(|d| !d.is_empty()) {
            let mut root = PathBuf::from(drive);
            root.push("\\");
            paths.push(root);
        }
    } else {
        paths.push(PathBuf::from("/"));
    }
    paths.extend(qontinui_runner_lib::instance_env::runner_config_dir().map(|(d, _)| d));
    paths.extend(qontinui_runner_lib::instance_env::runner_data_local_base());
    paths.extend(qontinui_runner_lib::instance_env::runner_app_data_dir());
    paths.push(crate::startup_panic::resolve_log_dir());
    paths
}

/// PURE: the paths that put a removable volume in use. That is the workspace
/// root when known, and for every census row its worktree path and its
/// effective cargo target dir (`build_target_dir`). A `CARGO_TARGET_DIR` on a
/// removable volume makes that volume the runner's even when no worktree is on
/// it.
///
/// Each row contributes its symlink-RESOLVED path when the census observed one
/// (`worktree_volume_path` / `build_target_volume_path`), because that is the
/// volume the bytes are on; the unresolved path is the fallback.
fn in_use_paths(root: Option<PathBuf>, snapshot: Option<&WorktreeCensusReq>) -> Vec<PathBuf> {
    let mut paths: Vec<PathBuf> = root.into_iter().collect();
    if let Some(req) = snapshot {
        for w in &req.worktrees {
            paths.push(PathBuf::from(
                w.worktree_volume_path.as_ref().unwrap_or(&w.path),
            ));
            if let Some(dir) = w
                .build_target_volume_path
                .as_ref()
                .or(w.build_target_dir.as_ref())
            {
                paths.push(PathBuf::from(dir));
            }
        }
    }
    paths
}

/// The census walk's low-disk alarm, run once per COMPLETED walk.
///
/// Its volume set is path-scoped: the volumes under the drive letters of the
/// walked rows' worktree paths and build target dirs. That has two limits, and
/// the 60 s publisher ([`sample_and_publish_volumes`]) is the alarm that
/// covers removable media in use, not this one:
///
/// * [`collect_volumes`] keys on drive letters, so on POSIX it returns nothing
///   and this alarm never fires there.
/// * It fires once per completed walk, which on a large Windows box is hours
///   apart.
///
/// The wire `volumes` stay worktree-scoped ([`collect_volumes`] over the
/// worktree paths alone); this alarm derives its own set from the SAME
/// `mounts` reading. The walk passes no root: its in-use list is the walked
/// rows' worktree paths and build target dirs.
///
/// Unthrottled: the walk is multi-hour, so only the 60 s publisher needs a
/// rate limit. Returns the alarms it raised as `(volume key, level)`, which
/// the walk ignores and the tests pin.
fn warn_on_walked_low_disk(
    mounts: &[MountReading],
    req: &WorktreeCensusReq,
    external_mount: Option<&Path>,
    essential: &[PathBuf],
    floors: LowDiskFloors,
) -> Vec<(String, LowDiskLevel)> {
    let mut in_use = in_use_paths(None, Some(req));
    // The volume SET stays scoped to the walked rows; only the in-use test
    // also counts the essential paths.
    // The alarm judges bytes only, so it reads no inodes.
    let volumes = collect_volumes(mounts, &in_use, |_| InodeReading::default());
    in_use.extend_from_slice(essential);
    let verdict = low_disk_alarms(&volumes, Some(&in_use), external_mount, floors);
    log_low_disk_verdict(&verdict);
    verdict
        .alarms
        .iter()
        .map(|(v, level)| (v.volume.clone(), *level))
        .collect()
}

// ---------------------------------------------------------------------------
// The decoupled volume publisher (disk-monitoring Phase 1, step 1 + 2).
// ---------------------------------------------------------------------------

/// One free-space reading of every mounted volume, with the instant it was
/// taken. Held process-locally so the runner's own surfaces can answer the
/// disk question with NO dependency on coord (INV-D1).
#[derive(Debug, Clone)]
pub(crate) struct VolumeSample {
    pub(crate) volumes: Vec<VolumeReport>,
    pub(crate) taken_at: chrono::DateTime<chrono::Utc>,
}

/// The most recent volume sample, or `None` before the first one lands.
/// `None` is UNKNOWN — never "no disks" and never "0 bytes free".
static LATEST_VOLUMES: OnceLock<RwLock<Option<VolumeSample>>> = OnceLock::new();

fn latest_volumes_cell() -> &'static RwLock<Option<VolumeSample>> {
    LATEST_VOLUMES.get_or_init(|| RwLock::new(None))
}

/// The latest volume sample. NEVER blocks, never probes, never fabricates —
/// a caller that gets `None` must render UNKNOWN.
pub(crate) fn latest_volume_sample() -> Option<VolumeSample> {
    latest_volumes_cell()
        .read()
        .ok()
        .and_then(|g| g.as_ref().cloned())
}

/// Publish a sample locally. Called BEFORE any network attempt so a coord
/// outage costs the reading nothing.
fn publish_volume_sample(volumes: Vec<VolumeReport>) -> VolumeSample {
    let sample = VolumeSample {
        volumes,
        taken_at: chrono::Utc::now(),
    };
    if let Ok(mut g) = latest_volumes_cell().write() {
        *g = Some(sample.clone());
    }
    sample
}

/// "Nothing has been emitted yet" for the throttle cells below.
///
/// NOT `0`: zero is a perfectly well-formed clock reading (the Unix epoch, and
/// the natural starting point of any injected test clock), so using it as the
/// sentinel makes the first emission at `now == 0` stamp a value that reads
/// back as "never" — and the throttle then lets every subsequent call through.
/// `u64::MAX` is unreachable as a stamp (it is year 584-billion).
pub(super) const THROTTLE_NEVER: u64 = u64::MAX;

/// Epoch-seconds of the last low-disk log emission from the publisher.
static LAST_LOW_DISK_LOG_EPOCH: AtomicU64 = AtomicU64::new(THROTTLE_NEVER);

/// Epoch-seconds of the last empty-probe warning from the publisher.
static LAST_EMPTY_PROBE_LOG_EPOCH: AtomicU64 = AtomicU64::new(THROTTLE_NEVER);

/// Minimum spacing between empty-probe warnings. The condition it reports —
/// no readable mounts at all — is a STANDING state on a machine that has it
/// (a container with no mounted host volumes), not an event, so an
/// unthrottled multi-line `warn!` every 60 s is pure log flood, forever.
const EMPTY_PROBE_LOG_THROTTLE_SECS: u64 = LOW_DISK_LOG_THROTTLE_SECS;

/// Compile-time: a throttle at or below the publisher's cadence throttles
/// nothing — every tick would clear the window and the flood returns.
const _: () = assert!(
    EMPTY_PROBE_LOG_THROTTLE_SECS > MIN_VOLUME_INTERVAL_SECS
        && LOW_DISK_LOG_THROTTLE_SECS > MIN_VOLUME_INTERVAL_SECS,
    "both log throttles must exceed the publisher's minimum cadence"
);

pub(super) fn now_epoch_secs() -> u64 {
    chrono::Utc::now().timestamp().max(0) as u64
}

/// Rate-limit a log emission to one per `throttle_secs`, stamping the budget
/// ONLY when `emit` reports that it actually wrote something.
///
/// That conditional stamp is the whole point, and its absence was a real
/// suppression bug: the previous code stamped the epoch BEFORE calling
/// [`warn_on_low_disk`], which emits nothing when every volume is above the
/// floor. A healthy boot at t=0 therefore burned the budget, and a disk that
/// crossed the CRITICAL floor at t=301 s hit `now - last = 1 < 300` and had
/// its FIRST `error!` DROPPED — the alarm arrived ~5 minutes late, at exactly
/// the moment it mattered most. A silent (healthy) tick must cost nothing.
///
/// Returns whether the emission happened, for the tests to pin.
pub(super) fn emit_throttled(
    cell: &AtomicU64,
    now: u64,
    throttle_secs: u64,
    emit: impl FnOnce() -> bool,
) -> bool {
    let last = cell.load(Ordering::Acquire);
    if last != THROTTLE_NEVER && now.saturating_sub(last) < throttle_secs {
        return false;
    }
    if emit() {
        cell.store(now, Ordering::Release);
        true
    } else {
        false
    }
}

/// [`warn_on_low_disk`], rate-limited to [`LOW_DISK_LOG_THROTTLE_SECS`].
/// The alarm is a leading signal, not a heartbeat: at the publisher's 60 s
/// cadence an unthrottled `error!` would bury the very logs used to diagnose
/// the disk emergency it is announcing.
fn warn_on_low_disk_throttled(
    volumes: &[VolumeReport],
    in_use: Option<&[PathBuf]>,
    external_mount: Option<&Path>,
    floors: LowDiskFloors,
) {
    emit_throttled(
        &LAST_LOW_DISK_LOG_EPOCH,
        now_epoch_secs(),
        LOW_DISK_LOG_THROTTLE_SECS,
        || warn_on_low_disk(volumes, in_use, external_mount, floors),
    );
}

/// The empty-probe warning, rate-limited to
/// [`EMPTY_PROBE_LOG_THROTTLE_SECS`]. Always "emits" when the throttle lets
/// it through, so unlike the low-disk alarm it does consume the budget every
/// time it is reached — which is correct: reaching it IS the condition.
fn warn_on_empty_probe_throttled() {
    emit_throttled(
        &LAST_EMPTY_PROBE_LOG_EPOCH,
        now_epoch_secs(),
        EMPTY_PROBE_LOG_THROTTLE_SECS,
        || {
            warn!(
                "worktree_census: volume probe returned no mounted volumes — keeping the \
                 previous sample. This reading is UNKNOWN, not zero free space."
            );
            true
        },
    );
}

/// Take ONE volume sample: probe every mount, publish it locally, log the
/// low-disk alarm (throttled), then POST a volumes-only census body to coord.
///
/// Returns the published sample, or `None` when the probe produced nothing —
/// in which case the previous sample is deliberately LEFT IN PLACE and no
/// empty reading is published (invariant 2: absent is UNKNOWN, not zero).
///
/// Nothing here consults arming, coord reachability, build state or the
/// census walk: this is the measurement half of INV-D1 and it must answer
/// mid-build, mid-emergency and offline.
pub(crate) async fn sample_and_publish_volumes() -> Option<VolumeSample> {
    // sysinfo's enumeration is a syscall per mount and can block on an
    // unresponsive network drive, so it never runs on the shared publishers
    // runtime's single async worker.
    let probe = match spawn_blocking_tracked(probe_volumes_for_publisher).await {
        Ok(p) => p,
        Err(e) => {
            warn!("worktree_census: volume probe task failed: {e} — keeping the previous sample");
            return None;
        }
    };
    if probe.volumes.is_empty() {
        // Throttled: on a machine with no readable mounts this is a standing
        // condition, and the publisher ticks every 60 s forever.
        warn_on_empty_probe_throttled();
        return None;
    }
    let PublisherProbe {
        volumes,
        in_use,
        external_mount,
        floors,
    } = probe;
    let sample = publish_volume_sample(volumes);
    warn_on_low_disk_throttled(
        &sample.volumes,
        in_use.as_deref(),
        external_mount.as_deref(),
        floors,
    );
    post_volumes_to_coord(sample.volumes.clone()).await;
    Some(sample)
}

/// What the publisher's blocking half hands the 60 s low-disk alarm.
#[derive(Debug)]
struct PublisherProbe {
    volumes: Vec<VolumeReport>,
    /// The paths that put a removable volume in use ([`in_use_paths`]).
    /// `None` is UNKNOWN: a primary with no census snapshot yet, so a
    /// removable volume under a floor alarms (see [`publisher_probe_from`]).
    in_use: Option<Vec<PathBuf>>,
    /// The declared external volume's mount, read at this edge.
    external_mount: Option<PathBuf>,
    /// The floors, read ONCE for this tick: the same pair gated the in-use
    /// paths here and judges the volumes in [`warn_on_low_disk`].
    floors: LowDiskFloors,
}

/// The publisher's blocking half: every mounted volume, and what decides
/// whether the low-disk alarm speaks for a removable one. On the blocking pool
/// because the mount enumeration and the settings read may both touch the
/// filesystem.
///
/// The workspace root comes through the READ-ONLY door
/// ([`crate::workspace_paths::runner_workspace_root_readonly`]), not
/// [`qontinui_root`]: this runs every 60 s, and the full settings loader
/// behind [`qontinui_root`] can write `settings.json` and reaches the OS
/// keyring. A rejected root candidate is not re-logged here; the census walk
/// already reports it.
///
/// "Secondary" is `!`[`runs_machine_census`], the predicate [`spawn_census`]
/// gates on, so it is true exactly where no periodic census runs. A
/// secondary's own build output is this process's `CARGO_TARGET_DIR`; a
/// relative value resolves to no volume and so changes nothing.
fn probe_volumes_for_publisher() -> PublisherProbe {
    let mut probe = publisher_probe_from(
        collect_all_volumes(),
        LowDiskFloors::from_env(),
        || !runs_machine_census(),
        || crate::workspace_paths::runner_workspace_root_readonly().into_root(),
        latest_census,
        declared_external_mount(),
        || std::env::var_os("CARGO_TARGET_DIR").map(PathBuf::from),
    );
    // A KNOWN in-use list also counts the essential paths; an UNKNOWN one
    // (`None`) already alarms on every volume the in-use rule governs.
    if let Some(paths) = probe.in_use.as_mut() {
        paths.extend(essential_paths());
    }
    probe
}

/// PURE core of [`probe_volumes_for_publisher`], with every live source
/// injected.
///
/// The in-use paths are built only when a writable volume the in-use rule
/// governs ([`LowDiskFloors::in_use_rule_applies`]: removable, or no larger
/// than the critical floor) is under a floor ([`LowDiskFloors::level`], so a
/// critical floor set above the warn floor counts), which is the only case in
/// which [`low_disk_alarms`] reads them.
/// Otherwise they are an empty, KNOWN list. When such a volume is present:
///
/// * On a SECONDARY instance (`is_secondary`), which runs no census, they are
///   KNOWN as this instance's own paths: its root, and its own cargo target
///   dir (`secondary_target_dir`) when it has one. The machine-wide removable
///   alarm belongs to the primary, which has the census; without this a
///   secondary's in-use set would be UNKNOWN for its whole life and it would
///   alarm on every stick. The residual: on a box where no primary runs, no
///   instance covers removable media holding paths outside a secondary's own
///   root and target dir.
/// * On a primary with no census snapshot yet (`snapshot` answers `None`) they
///   are UNKNOWN (`None`), and that volume alarms. That covers the time before
///   the first chunk of the first walk, and a census the resource guard is
///   shedding.
/// * Once a snapshot exists they are [`in_use_paths`] over the root and the
///   snapshot's rows. A snapshot mid-walk holds only the rows walked so far,
///   so a removable volume holding only not-yet-walked worktrees outside the
///   root stays suppressed until the walk reaches them (first walk after start
///   only; chunk merges never drop rows).
fn publisher_probe_from(
    volumes: Vec<VolumeReport>,
    floors: LowDiskFloors,
    is_secondary: impl FnOnce() -> bool,
    root: impl FnOnce() -> Option<PathBuf>,
    snapshot: impl FnOnce() -> Option<CensusSnapshot>,
    external_mount: Option<PathBuf>,
    secondary_target_dir: impl FnOnce() -> Option<PathBuf>,
) -> PublisherProbe {
    let needs_paths = volumes.iter().any(|v| {
        !v.read_only && floors.in_use_rule_applies(v) && floors.level(v.free_bytes).is_some()
    });
    let in_use = if !needs_paths {
        Some(Vec::new())
    } else if is_secondary() {
        let mut own = in_use_paths(root(), None);
        own.extend(secondary_target_dir());
        Some(own)
    } else {
        snapshot().map(|s| in_use_paths(root(), Some(s.req.as_ref())))
    };
    PublisherProbe {
        volumes,
        in_use,
        external_mount,
        floors,
    }
}

/// What a cached [`ChunkPoster`] was built against. A change in ANY component
/// (an enrolled device, a tenant switch, an active-profile switch that moves
/// the coord base, or coord being configured/unconfigured) rebuilds the
/// poster; an unchanged key reuses it, TLS connection pool included.
#[derive(Debug, Clone, PartialEq, Eq)]
struct VolumePosterKey {
    device_id: Uuid,
    tenant_id: Option<Uuid>,
    base: Option<String>,
}

/// A [`ChunkPoster`] plus the key it was built from.
struct CachedVolumePoster {
    key: VolumePosterKey,
    poster: ChunkPoster,
}

/// Outcome of one resolution pass on the blocking pool.
enum VolumePosterResolution {
    /// The cached poster is still valid for the current identity/base.
    Reuse,
    /// Identity or base moved (or there was no cache) — here is a fresh one.
    Rebuilt(Box<CachedVolumePoster>),
    /// No `device_id`: nothing to POST as. The cache is cleared so a later
    /// enrollment is picked up.
    NoIdentity,
}

/// The process-wide volume poster, built at most once per identity/base.
static VOLUME_POSTER: OnceLock<tokio::sync::Mutex<Option<CachedVolumePoster>>> = OnceLock::new();

fn volume_poster_cell() -> &'static tokio::sync::Mutex<Option<CachedVolumePoster>> {
    VOLUME_POSTER.get_or_init(|| tokio::sync::Mutex::new(None))
}

/// Resolve identity + destination, reusing `prev` when nothing moved.
///
/// SYNCHRONOUS by design and called only from `spawn_blocking`: every step is
/// blocking work — two `std::fs::read` of `~/.qontinui/machine.json`
/// ([`load_device_id`], [`resolve_tenant_id`]), the active-profile read behind
/// [`connected_coord_base`], the `owns_shared_root_state()` probe, and a
/// `reqwest::Client` build that loads the OS trust store.
fn resolve_volume_poster(prev: Option<VolumePosterKey>) -> VolumePosterResolution {
    let Some(device_id) = load_device_id() else {
        return VolumePosterResolution::NoIdentity;
    };
    let key = VolumePosterKey {
        device_id,
        tenant_id: resolve_tenant_id(),
        base: connected_coord_base(),
    };
    if !volume_poster_needs_rebuild(prev.as_ref(), &key) {
        return VolumePosterResolution::Reuse;
    }
    let poster = ChunkPoster::new(device_id, key.tenant_id);
    VolumePosterResolution::Rebuilt(Box::new(CachedVolumePoster { key, poster }))
}

/// PURE cache decision: rebuild only when there is no cached poster or the
/// identity/base it was built against moved. Split out so the reuse property
/// — the whole point of R3 — is testable without a machine.json, a profile or
/// a coord.
fn volume_poster_needs_rebuild(prev: Option<&VolumePosterKey>, next: &VolumePosterKey) -> bool {
    prev != Some(next)
}

/// Ship one volumes-only body to coord. Best-effort and fully optional: a
/// missing identity, an unconfigured coord, a secondary instance or a failed
/// POST all leave the LOCAL sample untouched — telemetry may be absent, the
/// measurement never is.
///
/// ## Why the poster is CACHED rather than rebuilt per tick
///
/// The per-walk poster is rebuilt once per multi-hour walk, where the cost is
/// noise. This publisher ticks every 60 s on the PUBLISHERS runtime, which is
/// `worker_threads(1)` and shared with the census, reclaim, the orphan reaper,
/// the maintenance executor and the fs backstop. Rebuilding here meant two
/// synchronous `std::fs::read`s, a profile resolution, an instance probe and a
/// full TLS client build on that single async worker every minute — stalling
/// every other poller during exactly the disk/IO emergency this feature
/// exists to report — plus a fresh TCP+TLS handshake to coord every 60 s
/// forever, because the client (and its connection pool) was dropped each
/// tick.
///
/// So: resolve on the BLOCKING pool (matching the mount probe in
/// [`sample_and_publish_volumes`]), and keep the poster alive across ticks,
/// keyed on the resolved identity + coord base so an active-profile switch
/// still rebuilds it and `resolve_dest` stays the one place the
/// secondary-instance identity guard is enforced.
async fn post_volumes_to_coord(volumes: Vec<VolumeReport>) {
    // Held across the resolution await: there is exactly one publisher task,
    // so this serializes nothing that was ever concurrent, and it keeps the
    // cache read and its refresh atomic.
    let mut guard = volume_poster_cell().lock().await;
    let prev = guard.as_ref().map(|c| c.key.clone());
    match spawn_blocking_tracked(move || resolve_volume_poster(prev)).await {
        Ok(VolumePosterResolution::Reuse) => {}
        Ok(VolumePosterResolution::Rebuilt(cached)) => *guard = Some(*cached),
        Ok(VolumePosterResolution::NoIdentity) => {
            *guard = None;
            debug!(
                "worktree_census: no device_id — volume sample stays local this tick (not an error)"
            );
            return;
        }
        Err(e) => {
            warn!(
                "worktree_census: volume poster resolution task failed: {e} — the LOCAL sample \
                 is unaffected, retrying next tick"
            );
            return;
        }
    }
    let Some(cached) = guard.as_mut() else {
        return;
    };
    // Nothing will be sent (coord unconfigured, or a secondary instance): skip
    // both probes entirely rather than measure for nobody.
    if cached.poster.dest.is_none() {
        return;
    }
    // Here, after the local sample and the low-disk alarm: a temp directory can
    // sit on a hung network mount, which must cost only this one key.
    let volumes_seen = volumes.clone();
    let temp_volumes = bounded_probe(&TEMP_VOLUMES_PROBE, PROBE_TIMEOUT, move || {
        probe_temp_volumes(&volumes_seen)
    })
    .await;
    let cargo_locks = bounded_probe(
        &CARGO_LOCK_PROBE,
        PROBE_TIMEOUT,
        super::cargo_locks::probe_current,
    )
    .await
    .flatten();
    cached
        .poster
        .post_volumes(volumes, temp_volumes, cargo_locks)
        .await;
}

/// Upper bound on each side probe of the volume tick: the temp mounts and the
/// shared-target locks (`/proc/locks`, plus a scan of `/proc/*/fd` on an
/// unconfirmed holder or an idle lock file). Normally milliseconds, but a
/// saturated box or a hung mount must not stall the volume POST behind it.
const PROBE_TIMEOUT: Duration = Duration::from_secs(5);

/// One side probe's standing state, kept across ticks.
struct ProbeState {
    name: &'static str,
    /// Set while the probe runs on the blocking pool (cleared by
    /// [`ClearOnDrop`] when that thread finishes, even on panic).
    in_flight: AtomicBool,
    last_timeout_log_epoch: AtomicU64,
}

impl ProbeState {
    const fn new(name: &'static str) -> Self {
        Self {
            name,
            in_flight: AtomicBool::new(false),
            last_timeout_log_epoch: AtomicU64::new(THROTTLE_NEVER),
        }
    }
}

static CARGO_LOCK_PROBE: ProbeState = ProbeState::new("cargo_locks");
static TEMP_VOLUMES_PROBE: ProbeState = ProbeState::new("temp_volumes");

/// Throttle for the probe-timeout warning: one per 10 minutes.
const PROBE_TIMEOUT_LOG_THROTTLE_SECS: u64 = 600;

/// Run `probe` on the blocking pool, for at most `timeout`. A failed or
/// timed-out probe is UNKNOWN (`None` → its field is omitted), never an empty
/// answer.
async fn bounded_probe<T: Send + 'static>(
    state: &'static ProbeState,
    timeout: Duration,
    probe: impl FnOnce() -> T + Send + 'static,
) -> Option<T> {
    let name = state.name;
    // A timed-out probe keeps running on its blocking thread; while it does,
    // later ticks skip instead of stacking one more blocked thread each.
    if state
        .in_flight
        .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
        .is_err()
    {
        debug!("worktree_census: previous {name} probe still running — UNKNOWN this tick");
        return None;
    }
    // The guard exists BEFORE the spawn and moves into the closure, so the flag
    // clears on every path: normal return, panic, and a closure dropped unrun
    // (runtime shutdown while queued, or a panicking spawn).
    let in_flight = ClearOnDrop(&state.in_flight);
    let task = spawn_blocking_tracked(move || {
        let _in_flight = in_flight;
        probe()
    });
    match tokio::time::timeout(timeout, task).await {
        Ok(Ok(answer)) => Some(answer),
        Ok(Err(e)) => {
            debug!("worktree_census: {name} probe task failed: {e} — UNKNOWN this tick");
            None
        }
        Err(_) => {
            emit_throttled(
                &state.last_timeout_log_epoch,
                now_epoch_secs(),
                PROBE_TIMEOUT_LOG_THROTTLE_SECS,
                || {
                    warn!(
                        "worktree_census: {name} probe exceeded {}s — UNKNOWN; later ticks \
                         skip the probe until it finishes",
                        timeout.as_secs()
                    );
                    true
                },
            );
            None
        }
    }
}

/// Clears an in-flight flag when dropped.
struct ClearOnDrop(&'static AtomicBool);

impl Drop for ClearOnDrop {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}

/// Spawn the dedicated volume publisher on the ambient tokio runtime.
///
/// Cadence from [`VOLUME_INTERVAL_SECS_ENV`] (default 60 s, clamped to
/// 60 s..=3600 s — the ceiling exists so the knob cannot silently turn disk
/// monitoring off),
/// `MissedTickBehavior::Skip` like every other poller here. `tokio::interval`
/// fires its first tick immediately, so a boot has a free-space reading
/// within milliseconds instead of waiting out the first multi-hour census
/// walk.
///
/// **Deliberately unguarded by `machine_state_publish_allowed`**, unlike
/// [`spawn_census`]: the walk's guard is a COST decision (don't burn a
/// multi-hour walk you cannot publish), while a volume probe costs
/// microseconds and its LOCAL half must answer on a secondary instance too.
/// The identity half — never speak for the machine from a secondary — is
/// enforced where it belongs, at `ChunkPoster::resolve_dest`.
pub fn spawn_volume_publisher() {
    let secs = volume_sample_interval_secs();
    info!("worktree_census: starting volume publisher, interval={secs}s");
    tokio::spawn(async move {
        let mut tick = tokio::time::interval(Duration::from_secs(secs));
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            tick.tick().await;
            // Best-effort by construction: `sample_and_publish_volumes`
            // swallows every failure class into `None` and the loop never
            // panics — a telemetry gap must never stall the runner.
            let _ = sample_and_publish_volumes().await;
        }
    });
}

/// Whether THIS instance runs the machine-wide census: the primary does, a
/// secondary does not (`fleet::machine_state_publish_allowed` over
/// `instance::owns_shared_root_state`).
///
/// The one spelling of that rule in this module. The periodic walk spawn
/// ([`spawn_census`]), the POST chokepoint (`ChunkPoster::resolve_dest`) and
/// the volume probe's secondary rule ([`probe_volumes_for_publisher`]) all
/// ask it, so they cannot drift apart.
fn runs_machine_census() -> bool {
    crate::fleet::machine_state_publish_allowed(crate::instance::owns_shared_root_state())
}

/// Spawn the periodic census task on the ambient tokio runtime.
///
/// Interval read from `QONTINUI_WORKTREE_CENSUS_INTERVAL_SECS` (default
/// 300s, floored at 30s). `MissedTickBehavior::Skip` matches
/// `fleet::spawn_heartbeat` / `fleet::spawn_tree_publisher` — a system
/// suspend skips catch-up rather than blasting back-to-back ticks.
/// Failures `warn!` and retry on the next tick; the loop never panics.
///
/// Each tick runs [`build_and_publish`], which streams the census to coord in
/// bounded chunks DURING the walk — there is no separate whole-walk POST any
/// more (that single 3.3MB end-of-walk POST is what left coord's census table
/// empty for the whole multi-hour walk, and its server-side persist blew the
/// old 15s client timeout).
pub fn spawn_census() {
    // Device-keyed machine state: a secondary's walk would overwrite the
    // machine's worktree inventory with its own view, and the reclaim/reaper
    // path acts on whichever landed last. Same rule as the fleet publishers —
    // see `fleet::machine_state_publish_allowed`.
    //
    // This guard is the COST half: no periodic multi-hour walk on an instance
    // whose result cannot be published. The IDENTITY half — never POST the
    // machine's inventory from a secondary — is enforced at the chokepoint in
    // `ChunkPoster::resolve_dest`, because this is not the only walk trigger
    // (`spawn_census_rebuild` reaches `build_and_publish` directly) and a guard
    // that only covers the periodic tick can be routed around.
    if !runs_machine_census() {
        return;
    }
    let secs: u64 = std::env::var("QONTINUI_WORKTREE_CENSUS_INTERVAL_SECS")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(DEFAULT_CENSUS_INTERVAL_SECS)
        .max(30);

    info!(
        "worktree_census: starting periodic census task, interval={}s",
        secs
    );

    tokio::spawn(async move {
        let mut tick = tokio::time::interval(Duration::from_secs(secs));
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let mut shed = crate::resource_guard::BackgroundShed::new(
            "worktree_census",
            crate::resource_guard::ShedPolicy::ThrottleAndBackoff,
        );
        loop {
            tick.tick().await;
            census_cycle(
                &mut shed,
                &crate::resource_guard::background_work_verdict(),
                build_and_publish,
            )
            .await;
        }
    });
}

/// One periodic census tick: consult the background-work verdict at the HEAD
/// of the tick, and walk only if it admits.
///
/// Plan `2026-09-23-resource-guard-floors-are-constants-and-the-runners-own-git-spawns-are-ungated`,
/// Phase 3. The census is the largest single burst the runner makes — ~12–15
/// `git` per worktree row, ≈2,500 spawns per tick on a ~200-row box — and until
/// this gate it ran on schedule straight through a commit exhaustion, each
/// failed spawn one more WARN. Below the warn floor the walk runs one tick in
/// four (a quarter of the rate, never stopped); below the critical floor it is
/// skipped and the loop backs off
/// ([`crate::resource_guard::ShedPolicy::ThrottleAndBackoff`]), so an oscillating
/// box is not handed the whole burst on the first tick it pokes back above the
/// floor. A skipped census loses nothing: the next walk recomputes every row.
///
/// Gated HERE, on the periodic tick, and not inside `build_and_publish` —
/// `spawn_census_rebuild` (`?refresh=1`) reaches the walk directly, and that is
/// an operator asking for an answer now; shedding it would turn memory pressure
/// into a silently missing census.
///
/// The verdict and the walk are injected so a test can prove a shed tick
/// spawns nothing at all.
async fn census_cycle<F, Fut>(
    shed: &mut crate::resource_guard::BackgroundShed,
    verdict: &crate::resource_guard::BackgroundWork,
    walk: F,
) where
    F: FnOnce() -> Fut,
    Fut: std::future::Future<Output = Result<BuildOutcome, String>>,
{
    if !shed.admit(verdict) {
        return;
    }
    match walk().await {
        Ok(BuildOutcome::Built(req)) => debug!(
            "worktree_census: periodic walk published {} rows",
            req.worktrees.len()
        ),
        Ok(BuildOutcome::AlreadyRunning | BuildOutcome::Skipped) => {}
        Err(e) => warn!("worktree_census: {e}"),
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod walk_proof_tests;

#[cfg(test)]
mod tests {
    use super::*;

    /// The body a poster actually builds carries the machine's tenant into
    /// the gate, so a presentable default is declared AND presented (never
    /// `Device`, which would present the default binding instead), and an
    /// unpresentable one is `Unbacked`. Drives [`ChunkPoster::body`], the
    /// builder both `post` and `post_volumes` use.
    #[test]
    fn chunk_poster_body_feeds_the_machine_tenant_into_the_gate() {
        use crate::auth::TenantScope;
        let t = Uuid::from_u128(0xC0FFEE);
        let poster = ChunkPoster {
            dest: None,
            device_id: Uuid::from_u128(1),
            tenant_id: Some(t),
            posted: 0,
            failed: 0,
            proof: WalkProof::begin(),
        };
        let (body, scope) =
            scope_census_body(poster.body(Vec::new(), Vec::new(), None), &|x| *x == t);
        assert_eq!(scope, TenantScope::Owned(t));
        assert_eq!(body.tenant_id, Some(t));

        let (body, scope) =
            scope_census_body(poster.body(Vec::new(), Vec::new(), None), &|_| false);
        assert_eq!(scope, TenantScope::Unbacked(t));
        assert_eq!(body.tenant_id, None);
    }

    /// A census body declares the device default only when this device can
    /// present it: an unbacked default declares nothing (and presents no
    /// tenant slot), a backed one declares itself, and a machine naming no
    /// default stays `Device` (no D2 degrade).
    #[test]
    fn census_declares_the_device_default_only_when_it_is_presentable() {
        use crate::auth::TenantScope;
        let t = Uuid::from_u128(0xC0FFEE);

        let unbacked = census_tenant_scope(Some(t), &|_| false);
        assert_eq!(unbacked, TenantScope::Unbacked(t));
        assert_eq!(unbacked.declared_tenant(), None);

        let backed = census_tenant_scope(Some(t), &|x| *x == t);
        assert_eq!(backed, TenantScope::Owned(t));
        assert_eq!(backed.declared_tenant(), Some(t));

        assert_eq!(census_tenant_scope(None, &|_| false), TenantScope::Device);
    }

    /// The census body's declared tenant is rewritten from the SAME scope the
    /// send presents, decided per send: an unbacked default is stripped from
    /// the body, a backed one kept, and the presentability check is consulted
    /// on every call (so a slot that dies or appears mid-walk is seen).
    #[test]
    fn census_body_tenant_and_bearer_come_from_one_per_send_scope() {
        use crate::auth::TenantScope;
        use std::cell::Cell;
        let t = Uuid::from_u128(0xC0FFEE);
        let body = || WorktreeCensusReq {
            device_id: Uuid::from_u128(1),
            tenant_id: Some(t),
            volumes: Vec::new(),
            worktrees: Vec::new(),
            cargo_locks: None,
            temp_volumes: None,
            walk_complete: None,
        };
        let live = Cell::new(true);
        let calls = Cell::new(0u32);
        let check = |x: &Uuid| {
            calls.set(calls.get() + 1);
            live.get() && *x == t
        };

        let (b, scope) = scope_census_body(body(), &check);
        assert_eq!(scope, TenantScope::Owned(t));
        assert_eq!(b.tenant_id, Some(t));

        live.set(false);
        let (b, scope) = scope_census_body(body(), &check);
        assert_eq!(scope, TenantScope::Unbacked(t));
        assert_eq!(b.tenant_id, None);
        assert_eq!(calls.get(), 2, "presentability must be re-read per send");

        // No default: `Device`, and the body stays tenant-less.
        let (b, scope) = scope_census_body(
            WorktreeCensusReq {
                tenant_id: None,
                ..body()
            },
            &check,
        );
        assert_eq!(scope, TenantScope::Device);
        assert_eq!(b.tenant_id, None);
    }

    /// Phase 3 (plan 2026-09-23-…-ungated): at a CRITICAL verdict the periodic
    /// census tick never starts the walk — zero `git` spawns — across any
    /// number of ticks, and says so exactly once. Once the reading recovers it
    /// waits out its capped backoff and then walks again.
    #[test]
    fn census_cycle_sheds_the_walk_at_critical_and_logs_once() {
        use crate::resource_guard::{
            capture_logs, test_skip_verdict, BackgroundShed, BackgroundWork, ShedPolicy,
            SHED_BACKOFF_MAX_CYCLES,
        };
        use std::sync::atomic::{AtomicUsize, Ordering};

        let walks = AtomicUsize::new(0);
        let counter = &walks;
        let walk = move || async move {
            counter.fetch_add(1, Ordering::SeqCst);
            Ok(BuildOutcome::Skipped)
        };
        let rt = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        let ((), logs) = capture_logs(|| {
            rt.block_on(async {
                let mut shed =
                    BackgroundShed::new("worktree_census", ShedPolicy::ThrottleAndBackoff);
                let skip = test_skip_verdict();
                for _ in 0..10 {
                    census_cycle(&mut shed, &skip, walk).await;
                }
                assert_eq!(walks.load(Ordering::SeqCst), 0, "a shed tick walks nothing");

                // Recovery: the backoff (capped) is served first, then it walks.
                for _ in 0..SHED_BACKOFF_MAX_CYCLES {
                    census_cycle(&mut shed, &BackgroundWork::Run, walk).await;
                }
                assert_eq!(walks.load(Ordering::SeqCst), 0, "still holding off");
                census_cycle(&mut shed, &BackgroundWork::Run, walk).await;
                assert_eq!(walks.load(Ordering::SeqCst), 1);
            })
        });
        assert_eq!(
            logs.matches("skipping worktree_census's background work")
                .count(),
            1,
            "{logs}"
        );
    }

    /// Sustained WARN thins the census, it does not stop it: one walk every
    /// fourth tick, logged once.
    #[test]
    fn census_cycle_runs_one_tick_in_four_at_sustained_warn() {
        use crate::resource_guard::{
            capture_logs, test_throttle_verdict, BackgroundShed, ShedPolicy,
        };
        use std::sync::atomic::{AtomicUsize, Ordering};

        let walks = AtomicUsize::new(0);
        let counter = &walks;
        let walk = move || async move {
            counter.fetch_add(1, Ordering::SeqCst);
            Ok(BuildOutcome::Skipped)
        };
        let rt = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        let ((), logs) = capture_logs(|| {
            rt.block_on(async {
                let mut shed =
                    BackgroundShed::new("worktree_census", ShedPolicy::ThrottleAndBackoff);
                let throttle = test_throttle_verdict();
                for _ in 0..12 {
                    census_cycle(&mut shed, &throttle, walk).await;
                }
            })
        });
        assert_eq!(walks.load(Ordering::SeqCst), 3);
        assert_eq!(
            logs.matches("throttling worktree_census's background work")
                .count(),
            1,
            "{logs}"
        );
    }

    /// UNKNOWN runs as today: a `Run` verdict walks on every tick.
    #[test]
    fn census_cycle_walks_every_tick_when_run() {
        use crate::resource_guard::{BackgroundShed, BackgroundWork, ShedPolicy};
        use std::sync::atomic::{AtomicUsize, Ordering};

        let walks = AtomicUsize::new(0);
        let counter = &walks;
        let walk = move || async move {
            counter.fetch_add(1, Ordering::SeqCst);
            Ok(BuildOutcome::Skipped)
        };
        let rt = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        rt.block_on(async {
            let mut shed = BackgroundShed::new("worktree_census", ShedPolicy::ThrottleAndBackoff);
            for _ in 0..3 {
                census_cycle(&mut shed, &BackgroundWork::Run, walk).await;
            }
        });
        assert_eq!(walks.load(Ordering::SeqCst), 3);
    }

    #[test]
    fn custody_occupants_are_none_without_slots_and_omit_absent_fields() {
        assert_eq!(occupants_from_slots(&[]), None);

        let slots = vec![
            super::super::custody::CustodyRecord {
                session_id: Some("newer".into()),
                session_name: Some("amber-otter".into()),
                last_seen_epoch: Some(2_000),
                wip_state: Some("captured".into()),
                wip_ref: Some("refs/wip/newer".into()),
                // Fields outside the occupant shape must not leak into it.
                intent: Some("not an occupant field".into()),
                ..Default::default()
            },
            super::super::custody::CustodyRecord {
                session_id: Some("older".into()),
                ..Default::default()
            },
        ];
        let occ = occupants_from_slots(&slots).expect("two slots");
        assert_eq!(occ.len(), 2, "one occupant per slot, order preserved");
        let json = serde_json::to_value(&occ).unwrap();
        assert_eq!(
            json,
            serde_json::json!([
                {
                    "session_id": "newer",
                    "session_name": "amber-otter",
                    "last_seen_epoch": 2000,
                    "wip_state": "captured",
                    "wip_ref": "refs/wip/newer"
                },
                { "session_id": "older" }
            ])
        );
    }

    /// [`remove_link`] must handle every Windows link SHAPE, not only a
    /// directory junction — `is_junction` reports all three, so all three
    /// can reach it.
    ///
    /// Measured on `x86_64-pc-windows-msvc`, rustc 1.95.0: `remove_dir` on a
    /// FILE symlink is `NotADirectory` (os error 267) and `remove_file` on a
    /// junction or a directory symlink is `PermissionDenied` (os error 5).
    /// Each call refuses the other's shape, which is why the helper
    /// dispatches on `FILE_ATTRIBUTE_DIRECTORY` instead of picking one. With
    /// the Windows arm reverted to a bare `remove_dir`, the file-symlink half
    /// below fails.
    #[cfg(windows)]
    #[test]
    fn remove_link_removes_every_windows_link_shape_and_never_its_target() {
        let tmp = tempfile::tempdir().unwrap();
        let dir_target = tmp.path().join("dir-target");
        std::fs::create_dir(&dir_target).unwrap();
        std::fs::write(dir_target.join("keep.txt"), b"canonical").unwrap();
        let file_target = tmp.path().join("file-target.txt");
        std::fs::write(&file_target, b"canonical-file").unwrap();

        // (a) A directory junction. `mklink /J` needs no privilege.
        let junction = tmp.path().join("junction");
        let made = std::process::Command::new("cmd")
            .args([
                "/C",
                "mklink",
                "/J",
                &junction.to_string_lossy(),
                &dir_target.to_string_lossy(),
            ])
            .output()
            .map(|o| o.status.success())
            .unwrap_or(false);
        if made {
            assert!(is_junction(&junction), "is_junction must see a junction");
            remove_link(&junction).expect("a junction must be removable");
            assert!(
                std::fs::symlink_metadata(&junction).is_err(),
                "the junction link itself must be gone"
            );
            assert!(
                dir_target.join("keep.txt").exists(),
                "the junction's target must survive"
            );
        } else {
            eprintln!("skipping the junction half: mklink /J unavailable here");
        }

        // (b) A FILE symlink — the shape the previous `remove_dir`-only arm
        // refused. Creating one needs the developer symlink privilege, so a
        // box without it skips this half rather than failing.
        let file_link = tmp.path().join("file-link.txt");
        if std::os::windows::fs::symlink_file(&file_target, &file_link).is_ok() {
            assert!(
                is_junction(&file_link),
                "is_junction reports a file symlink too, so remove_link must handle it"
            );
            remove_link(&file_link).expect("a file symlink must be removable");
            assert!(
                std::fs::symlink_metadata(&file_link).is_err(),
                "the file link itself must be gone"
            );
            assert_eq!(
                std::fs::read(&file_target).unwrap(),
                b"canonical-file",
                "the file link's target must survive"
            );
        } else {
            eprintln!("skipping the file-symlink half: symlink privilege unavailable here");
        }
    }

    /// A Unix symlink is unlinked with `unlink(2)` whatever it points at —
    /// a directory, a file, or nothing — and its target is never touched.
    #[cfg(unix)]
    #[test]
    fn remove_link_unlinks_a_unix_symlink_and_never_its_target() {
        use std::os::unix::fs::symlink;
        let tmp = tempfile::tempdir().unwrap();
        let dir_target = tmp.path().join("dir-target");
        std::fs::create_dir(&dir_target).unwrap();
        std::fs::write(dir_target.join("keep.txt"), b"canonical").unwrap();

        for (name, target) in [
            ("to-dir", dir_target.clone()),
            ("to-nothing", tmp.path().join("never-existed")),
        ] {
            let link = tmp.path().join(name);
            symlink(&target, &link).unwrap();
            assert!(is_junction(&link), "{name} must read as a link");
            remove_link(&link).unwrap_or_else(|e| panic!("{name}: {e}"));
            assert!(
                std::fs::symlink_metadata(&link).is_err(),
                "{name}: the link itself must be gone"
            );
        }
        assert!(dir_target.join("keep.txt").exists(), "the target survives");
    }

    /// The instance guard must sit on the POST CHOKEPOINT, not only on the
    /// periodic spawn.
    ///
    /// `fleet.rs`'s `every_machine_scoped_writer_consults_the_guard` pins that
    /// this module has guards at all; it does not pin WHERE. That distinction is
    /// the whole bug this test exists for: the guard shipped on `spawn_census`
    /// alone, and `spawn_census_rebuild` — the survey's `?refresh=1` — reaches
    /// [`build_and_publish`] without passing it, so a secondary asked to refresh
    /// still POSTed the machine's inventory. Moving both guards back onto spawn
    /// paths would satisfy the count in `fleet.rs` and re-open that hole; this
    /// assertion is what refuses it.
    ///
    /// Source-level for the same reason `fleet.rs`'s pin is: the predicate reads
    /// `QONTINUI_PORT`, which other harness threads mutate, so an env-driven
    /// assertion flakes here (`instance::primary_keeps_the_unscoped_path`).
    #[test]
    fn the_census_post_chokepoint_carries_the_guard() {
        const SRC: &str = include_str!("census.rs");
        const GUARD: &str =
            "machine_state_publish_allowed(crate::instance::owns_shared_root_state())";

        let prod = SRC
            .split_once(
                "
#[cfg(test)]
mod tests {",
            )
            .map(|(before, _)| before)
            .unwrap_or(SRC);

        let dest_fn = prod
            .split_once("fn resolve_dest(")
            .map(|(_, after)| after)
            .expect(
                "ChunkPoster::resolve_dest is the single place a census leaves this process; \
                 if it was renamed, move this pin with it rather than deleting it",
            );
        // Bound the window to the method itself: its closing brace is the first
        // one at the method's own indent (every nested closer is deeper), so a
        // guard sitting in a LATER method cannot satisfy this pin.
        let body = dest_fn
            .split_once("\n    }\n")
            .map(|(b, _)| b)
            .unwrap_or(dest_fn);
        let squeezed: String = body.chars().filter(|c| !c.is_whitespace()).collect();

        assert!(
            squeezed.contains("if!runs_machine_census()"),
            "the census POST destination is resolved without consulting \
             `runs_machine_census`. Every walk trigger routes through here \
             (the periodic tick AND `spawn_census_rebuild`), so a guard anywhere else can be \
             routed around by a caller that reaches `build_and_publish` directly."
        );
        assert!(
            squeezed_prod_fn("fn runs_machine_census(").contains(GUARD),
            "`runs_machine_census` must be the `fleet::machine_state_publish_allowed` \
             instance rule"
        );
    }

    /// The whitespace-free body of the top-level PRODUCTION fn whose
    /// signature starts with `sig`, up to its closing brace at column 0.
    fn squeezed_prod_fn(sig: &str) -> String {
        const SRC: &str = include_str!("census.rs");
        let prod = SRC
            .split_once("\n#[cfg(test)]\nmod tests {")
            .map(|(before, _)| before)
            .unwrap_or(SRC);
        let after = prod
            .split_once(sig)
            .map(|(_, after)| after)
            .unwrap_or_else(|| panic!("`{sig}` not found in production census.rs"));
        let body = after.split_once("\n}\n").map(|(b, _)| b).unwrap_or(after);
        body.chars().filter(|c| !c.is_whitespace()).collect()
    }

    /// Nit 1: the instance rule is spelled ONCE, in `runs_machine_census`, and
    /// the walk spawn and the volume probe's secondary rule both ask it.
    /// Source-level for the reason the chokepoint pin above is: the predicate
    /// reads `QONTINUI_PORT`, which other harness threads mutate.
    #[test]
    fn the_walk_spawn_and_the_volume_probe_ask_runs_machine_census() {
        assert!(
            squeezed_prod_fn("fn probe_volumes_for_publisher(")
                .contains("||!runs_machine_census(),"),
            "the volume probe must decide secondary-ness through `runs_machine_census`"
        );
        assert!(
            squeezed_prod_fn("pub fn spawn_census(").contains("if!runs_machine_census(){return;}"),
            "the periodic walk spawn must gate on `runs_machine_census`"
        );
        const SRC: &str = include_str!("census.rs");
        let prod = SRC
            .split_once("\n#[cfg(test)]\nmod tests {")
            .map(|(before, _)| before)
            .unwrap_or(SRC);
        let squeezed: String = prod.chars().filter(|c| !c.is_whitespace()).collect();
        assert_eq!(
            squeezed
                .matches("machine_state_publish_allowed(crate::instance::owns_shared_root_state())")
                .count(),
            1,
            "the instance rule must be spelled once, in `runs_machine_census`"
        );
    }

    /// `<root>/<name>` with `.git` as a DIRECTORY — a real clone.
    fn make_clone(root: &Path, name: &str) -> PathBuf {
        let p = root.join(name);
        std::fs::create_dir_all(p.join(".git")).unwrap();
        p
    }

    /// `<root>/<name>` with `.git` as a FILE — a linked worktree.
    fn make_worktree(root: &Path, name: &str) -> PathBuf {
        let p = root.join(name);
        std::fs::create_dir_all(&p).unwrap();
        std::fs::write(
            p.join(".git"),
            "gitdir: D:/qontinui-root/x/.git/worktrees/y",
        )
        .unwrap();
        p
    }

    /// The pre-fix predicate, reproduced verbatim.
    fn legacy_is_dir_clone_root(path: &Path) -> bool {
        path.join(".git").is_dir()
    }

    /// `probe_clone_rootness` is tri-state: only a MEASURED reading may permit
    /// a recursive delete. Each row that differs from `is_dir()` is shown
    /// against it.
    #[test]
    fn clone_rootness_is_tri_state_where_is_dir_was_two() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();

        // Measured: a clone.
        let clone = make_clone(root, "qontinui-runner");
        assert_eq!(probe_clone_rootness(&clone), CloneRootness::CloneRoot);
        assert!(!probe_clone_rootness(&clone).permits_destructive_removal());

        // Measured: a linked worktree's gitfile. Removable — this is the shape
        // reclaim exists for, so the guard must not refuse it.
        let wt = make_worktree(root, "qontinui-runner-wt-pnpm");
        assert_eq!(probe_clone_rootness(&wt), CloneRootness::NotCloneRoot);
        assert!(probe_clone_rootness(&wt).permits_destructive_removal());

        // Measured: no `.git` at all.
        let plain = root.join("node_modules");
        std::fs::create_dir_all(&plain).unwrap();
        assert_eq!(probe_clone_rootness(&plain), CloneRootness::NotCloneRoot);
        assert!(probe_clone_rootness(&plain).permits_destructive_removal());

        // NOT measured: ENOTDIR — the candidate is a file.
        let f = root.join("a-file");
        std::fs::write(&f, b"x").unwrap();
        assert!(
            !legacy_is_dir_clone_root(&f),
            "NEUTER CHECK: is_dir() folded ENOTDIR into `not a clone`"
        );
        assert_eq!(probe_clone_rootness(&f), CloneRootness::Undetermined);
        assert!(!probe_clone_rootness(&f).permits_destructive_removal());
    }

    /// A dangling `.git` symlink — a real clone whose object store moved or
    /// whose volume is unmounted.
    ///
    /// NEUTER CHECK: `is_dir()` traverses, finds nothing, and answers `false` —
    /// "not a clone", i.e. safe to `remove_dir_all`.
    #[cfg(unix)]
    #[test]
    fn a_dangling_git_symlink_is_undetermined_though_is_dir_says_not_a_clone() {
        let dir = tempfile::tempdir().unwrap();
        let clone = dir.path().join("qontinui-coord");
        std::fs::create_dir_all(&clone).unwrap();
        std::os::unix::fs::symlink("/nonexistent/moved-gitdir", clone.join(".git")).unwrap();

        assert!(!legacy_is_dir_clone_root(&clone));
        assert_eq!(probe_clone_rootness(&clone), CloneRootness::Undetermined);
        assert!(
            may_be_git_clone_root(&clone),
            "the classifying callers must keep an unmeasurable path OUT of the \
             worktree candidate set"
        );
    }

    /// An unreadable candidate directory (`EACCES` on the `.git` lookup).
    ///
    /// NEUTER CHECK: `is_dir()` maps EACCES to `false` exactly as it maps
    /// ENOENT, so a directory nobody could look inside read as "plain dir".
    #[cfg(unix)]
    #[test]
    fn an_unreadable_candidate_is_undetermined_though_is_dir_says_not_a_clone() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let wt = dir.path().join("qontinui-coord-wt-x");
        std::fs::create_dir_all(&wt).unwrap();
        std::fs::write(wt.join(".git"), "gitdir: /x").unwrap();
        std::fs::set_permissions(&wt, std::fs::Permissions::from_mode(0o000)).unwrap();

        let rootness = probe_clone_rootness(&wt);
        let legacy = legacy_is_dir_clone_root(&wt);
        std::fs::set_permissions(&wt, std::fs::Permissions::from_mode(0o755)).unwrap();

        if rootness != CloneRootness::Undetermined {
            eprintln!("skipping: this process can read a mode-000 directory (root?)");
            return;
        }
        assert!(!legacy, "NEUTER CHECK: EACCES read as `not a clone`");
        assert!(!rootness.permits_destructive_removal());
    }

    #[test]
    fn clone_root_is_structural_not_name_based() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();

        assert!(may_be_git_clone_root(&make_clone(root, "qontinui-runner")));
        assert!(!may_be_git_clone_root(&make_worktree(
            root,
            "qontinui-runner-wt-pnpm"
        )));
        // No `.git` at all — a plain dir is not a clone.
        std::fs::create_dir_all(root.join("node_modules")).unwrap();
        assert!(!may_be_git_clone_root(&root.join("node_modules")));

        // THE REGRESSION: a real clone whose NAME matches the worktree
        // pattern. The old name-based predicate called this a worktree, which
        // is what put a 26.5 GB clone into a cleared reclaim cohort.
        assert!(may_be_git_clone_root(&make_clone(
            root,
            "qontinui-coord-wt-prcreate-fix"
        )));
    }

    #[test]
    fn canonical_repo_root_excludes_worktrees_and_includes_wt_named_clones() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();

        // Real repo roots.
        assert!(is_canonical_repo_root(&make_clone(root, "qontinui-runner")));
        assert!(is_canonical_repo_root(&make_clone(root, "qontinui-coord")));
        // Linked worktrees — `.git` is a file.
        assert!(!is_canonical_repo_root(&make_worktree(
            root,
            "qontinui-runner-wt-pnpm"
        )));
        assert!(!is_canonical_repo_root(&make_worktree(
            root,
            "qontinui-runner-xrepo-wt"
        )));
        // Non-qontinui dirs stay out of the governed set.
        assert!(!is_canonical_repo_root(&make_clone(root, "node_modules")));
        // A `-wt-`-NAMED real clone IS a repo root — the name no longer decides.
        assert!(is_canonical_repo_root(&make_clone(
            root,
            "qontinui-coord-wt-prcreate-fix"
        )));
    }

    #[test]
    fn sibling_scan_skips_real_clones() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let canonical = make_clone(root, "qontinui-coord");

        let real_wt = make_worktree(root, "qontinui-coord-wt-verify");
        // Same naming shape, but a separate repository.
        make_clone(root, "qontinui-coord-wt-prcreate-fix");

        let found = sibling_and_claude_worktrees(
            root,
            &canonical,
            "qontinui-coord",
            &mut WalkWholeness::default(),
        );
        assert!(
            found.contains(&real_wt),
            "genuine sibling worktree must still be discovered"
        );
        assert!(
            !found
                .iter()
                .any(|p| p.ends_with("qontinui-coord-wt-prcreate-fix")),
            "a real clone must never be reported as a worktree of another repo"
        );
    }

    #[test]
    fn normalize_path_str_forces_forward_slashes() {
        // A sibling-scan PathBuf can carry Windows backslashes; the emitted
        // census path must be separator-stable so coord's DISTINCT ON
        // (device, repo, path) doesn't keep `\` and `/` variants as two rows.
        let p = Path::new(r"D:\qontinui-root\qontinui-runner-wt-verify");
        assert_eq!(
            normalize_path_str(p),
            "D:/qontinui-root/qontinui-runner-wt-verify"
        );
        // Already-forward paths are unchanged.
        let q = Path::new("D:/qontinui-root/qontinui-coord-wt-cpw");
        assert_eq!(
            normalize_path_str(q),
            "D:/qontinui-root/qontinui-coord-wt-cpw"
        );
    }

    #[test]
    fn normal_dir_is_not_a_junction() {
        // A freshly-created plain directory must read as non-junction on
        // every platform. (We can't portably create a junction in a unit
        // test, so this pins the non-junction arm — the common case.)
        let dir = tempfile::tempdir().unwrap();
        assert!(!is_junction(dir.path()));
    }

    /// The exclusive bytes a hardlink-free tree of `n` bytes measures: all of
    /// them on unix, UNKNOWN elsewhere.
    fn ex(n: u64) -> Option<u64> {
        if cfg!(unix) {
            Some(n)
        } else {
            None
        }
    }

    #[test]
    fn missing_dir_measures_as_absent() {
        let dir = tempfile::tempdir().unwrap();
        let missing = dir.path().join("node_modules");
        let (present, is_junction, bytes, exclusive) = measure_dir(&missing);
        assert!(!present);
        assert!(!is_junction);
        assert_eq!(bytes, 0);
        assert_eq!(exclusive, Some(0), "an absent dir frees nothing, known");
    }

    #[test]
    fn dir_size_sums_real_files_and_skips_nothing_when_no_junctions() {
        let dir = tempfile::tempdir().unwrap();
        let sub = dir.path().join("sub");
        std::fs::create_dir(&sub).unwrap();
        std::fs::write(dir.path().join("a.bin"), vec![0u8; 100]).unwrap();
        std::fs::write(sub.join("b.bin"), vec![0u8; 250]).unwrap();
        let m = super::super::orphan_target_reaper::measure_dir_size(dir.path()).unwrap();
        assert_eq!(m.bytes, 350, "should sum nested real files");
        #[cfg(unix)]
        assert_eq!(m.exclusive_bytes, Some(350), "no hardlinks: all exclusive");
        #[cfg(not(unix))]
        assert_eq!(m.exclusive_bytes, None);
    }

    #[test]
    fn a_memoised_size_never_hides_a_removed_dir() {
        // Only the BYTE total is memoised: presence is read live, so a tree
        // that was sized and then removed reads absent at once.
        let dir = tempfile::tempdir().unwrap();
        let nm = dir.path().join("node_modules");
        std::fs::create_dir(&nm).unwrap();
        std::fs::write(nm.join("pkg.json"), vec![0u8; 42]).unwrap();
        assert_eq!(measure_dir(&nm), (true, false, 42, ex(42)));
        std::fs::remove_dir_all(&nm).unwrap();
        assert_eq!(measure_dir(&nm), (false, false, 0, Some(0)));
    }

    #[test]
    fn a_rebuilt_dir_is_sized_again_not_served_from_the_memo() {
        // Sized, removed, recreated with different contents inside the TTL
        // (a `cargo clean` + rebuild): the dir's own mtime moved, so the memo
        // must not answer with the old total.
        let dir = tempfile::tempdir().unwrap();
        let t = dir.path().join("target");
        std::fs::create_dir(&t).unwrap();
        std::fs::write(t.join("old.bin"), vec![0u8; 42]).unwrap();
        assert_eq!(measure_dir(&t), (true, false, 42, ex(42)));
        std::fs::remove_dir_all(&t).unwrap();
        std::thread::sleep(Duration::from_millis(50));
        std::fs::create_dir(&t).unwrap();
        std::fs::write(t.join("new.bin"), vec![0u8; 9]).unwrap();
        assert_eq!(measure_dir(&t), (true, false, 9, ex(9)));
    }

    #[cfg(windows)]
    #[test]
    fn a_sized_dir_swapped_for_a_junction_reads_as_a_junction() {
        let dir = tempfile::tempdir().unwrap();
        let nm = dir.path().join("node_modules");
        std::fs::create_dir(&nm).unwrap();
        std::fs::write(nm.join("pkg.json"), vec![0u8; 42]).unwrap();
        assert_eq!(measure_dir(&nm), (true, false, 42, ex(42)));
        std::fs::remove_dir_all(&nm).unwrap();
        let elsewhere = dir.path().join("elsewhere");
        std::fs::create_dir(&elsewhere).unwrap();
        std::fs::write(elsewhere.join("big.bin"), vec![0u8; 5000]).unwrap();
        let made = Command::new("cmd")
            .args(["/C", "mklink", "/J"])
            .arg(&nm)
            .arg(&elsewhere)
            .output()
            .map(|o| o.status.success())
            .unwrap_or(false);
        if !made {
            eprintln!("skipping: mklink /J unavailable on this host");
            return;
        }
        assert_eq!(
            measure_dir(&nm),
            (true, true, 0, Some(0)),
            "the junction is read live"
        );
    }

    #[test]
    fn measure_present_real_dir_reports_bytes() {
        let dir = tempfile::tempdir().unwrap();
        let nm = dir.path().join("node_modules");
        std::fs::create_dir(&nm).unwrap();
        std::fs::write(nm.join("pkg.json"), vec![0u8; 42]).unwrap();
        let (present, is_junction, bytes, exclusive) = measure_dir(&nm);
        assert!(present);
        assert!(!is_junction);
        assert_eq!(bytes, 42);
        assert_eq!(exclusive, ex(42));
    }

    #[test]
    fn drive_letter_parsing() {
        assert_eq!(
            drive_letter_of(Path::new("D:/qontinui-root/x")),
            Some("D:".to_string())
        );
        assert_eq!(
            drive_letter_of(Path::new("c:\\Users\\foo")),
            Some("C:".to_string())
        );
        assert_eq!(drive_letter_of(Path::new("/home/user/x")), None);
        assert_eq!(drive_letter_of(Path::new("relative/path")), None);
    }

    /// (a) The runner / merytshost case: a ROOT workspace manifest beside a
    /// `src-tauri/Cargo.toml` member, a `src-tauri/target` stub and NO root
    /// `target` yet → still `<root>/target`, where cargo writes.
    #[test]
    fn target_dir_follows_root_workspace_over_src_tauri_stub() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::fs::write(
            root.join("Cargo.toml"),
            "[workspace]\nmembers = [\"src-tauri\"]\n",
        )
        .unwrap();
        std::fs::create_dir_all(root.join("src-tauri").join("target")).unwrap();
        std::fs::write(root.join("src-tauri").join("Cargo.toml"), "[package]").unwrap();
        assert!(!root.join("target").exists());
        assert_eq!(target_dir_for(root), root.join("target"));
    }

    /// (b) Tauri-only: `src-tauri/Cargo.toml` and no root manifest →
    /// `src-tauri/target`, whether or not it exists yet.
    #[test]
    fn target_dir_tauri_only_layout_uses_src_tauri_target() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::fs::create_dir_all(root.join("src-tauri")).unwrap();
        std::fs::write(root.join("src-tauri").join("Cargo.toml"), "[package]").unwrap();
        assert_eq!(target_dir_for(root), root.join("src-tauri").join("target"));
    }

    /// (c) Plain cargo repo: root `Cargo.toml` only → `<root>/target`.
    #[test]
    fn target_dir_plain_cargo_repo_uses_root_target() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::fs::write(root.join("Cargo.toml"), "[package]").unwrap();
        assert_eq!(target_dir_for(root), root.join("target"));
    }

    /// (d) No manifest anywhere, even with a `src-tauri/` dir → `<root>/target`
    /// (the retired "prefer src-tauri when present" fallback was the defect).
    #[test]
    fn target_dir_without_manifest_ignores_bare_src_tauri_dir() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::fs::create_dir_all(root.join("src-tauri").join("target")).unwrap();
        assert_eq!(target_dir_for(root), root.join("target"));
    }

    // -----------------------------------------------------------------
    // Run provenance — build_target_dir / build_slot resolution rules.
    // Every test drives `resolve_build_target` with an EXPLICIT
    // `env_target_dir` argument rather than mutating the process
    // environment: `std::env::set_var` is process-global and cargo runs
    // unit tests on a shared thread pool, so an env-mutating test races
    // every other test in the binary.
    // -----------------------------------------------------------------

    /// A worktree that IS a cargo project, laid out like the runner
    /// (`src-tauri/Cargo.toml` under the repo root).
    fn tauri_worktree() -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("src-tauri")).unwrap();
        std::fs::write(dir.path().join("src-tauri").join("Cargo.toml"), "[package]").unwrap();
        dir
    }

    // --- symlink-resolved volume paths (plan
    // `2026-11-22-coord-charges-a-build-in-a-symlinked-agent-worktree-to-root`).

    /// A symlinked worktree dir resolves to its TARGET's path, while the
    /// identity field stays the unresolved link path.
    #[cfg(unix)]
    #[test]
    fn a_symlinked_worktree_resolves_to_the_link_targets_prefix() {
        let tmp = tempfile::tempdir().unwrap();
        let real = tmp.path().join("data").join("agent-worktrees").join("01a");
        std::fs::create_dir_all(&real).unwrap();
        let link = tmp.path().join("agent-worktrees-01a");
        std::os::unix::fs::symlink(&real, &link).unwrap();
        let canon_real = std::fs::canonicalize(&real).unwrap();

        assert_eq!(
            resolved_volume_path(&link).as_deref(),
            Some(comparable_path(&canon_real).as_str())
        );
        assert_ne!(resolved_volume_path(&link), Some(normalize_path_str(&link)));
    }

    /// The census case the plan is about: a cargo worktree reached through a
    /// symlinked parent, whose in-tree `target/` does NOT exist yet. The
    /// target resolves through its nearest existing ancestor (the repo dir,
    /// under the link) to the link target's volume, and `dir` stays
    /// unresolved.
    #[cfg(unix)]
    #[test]
    fn a_not_yet_built_target_under_a_symlinked_parent_resolves_through_the_link() {
        let tmp = tempfile::tempdir().unwrap();
        let real_id = tmp.path().join("data").join("01a");
        let real_repo = real_id.join("qontinui-runner");
        std::fs::create_dir_all(real_repo.join("src-tauri")).unwrap();
        std::fs::write(real_repo.join("src-tauri").join("Cargo.toml"), "[package]").unwrap();
        let link_id = tmp.path().join("agent-worktrees").join("01a");
        std::fs::create_dir_all(link_id.parent().unwrap()).unwrap();
        std::os::unix::fs::symlink(&real_id, &link_id).unwrap();
        let worktree = link_id.join("qontinui-runner");

        let bt = resolve_build_target(&worktree, None);
        let unresolved_target = lexical_normalize(&target_dir_for(&worktree));
        assert!(!unresolved_target.exists(), "the target must not exist yet");
        assert_eq!(
            bt.dir.as_deref(),
            Some(normalize_path_str(&unresolved_target).as_str())
        );

        let canon_repo = std::fs::canonicalize(&real_repo).unwrap();
        let rel = unresolved_target.strip_prefix(&worktree).unwrap();
        let expect = comparable_path(&canon_repo.join(rel));
        assert_eq!(bt.volume_path.as_deref(), Some(expect.as_str()));
        let canon_data = comparable_path(&std::fs::canonicalize(tmp.path().join("data")).unwrap());
        assert!(
            bt.volume_path.as_deref().unwrap().starts_with(&canon_data),
            "{:?} is not under the link target {canon_data}",
            bt.volume_path
        );
    }

    /// A plain (non-symlinked) dir is unchanged, modulo canonicalisation of
    /// the temp root itself (macOS `/var` -> `/private/var`).
    #[test]
    fn a_plain_dir_resolves_to_itself() {
        let wt = tauri_worktree();
        let canon = std::fs::canonicalize(wt.path()).unwrap();
        assert_eq!(
            resolved_volume_path(wt.path()).as_deref(),
            Some(comparable_path(&canon).as_str())
        );
        let bt = resolve_build_target(wt.path(), None);
        let rel = lexical_normalize(&target_dir_for(wt.path()));
        let rel = rel.strip_prefix(wt.path()).unwrap();
        assert_eq!(
            bt.volume_path.as_deref(),
            Some(comparable_path(&canon.join(rel)).as_str())
        );
    }

    /// No build target, no resolved build-target path.
    #[test]
    fn a_non_cargo_worktree_has_no_build_target_volume_path() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(
            resolve_build_target(dir.path(), None),
            BuildTarget::default()
        );
    }

    /// ARMING test for the plan: the production row builder
    /// ([`capture_worktree_with`], which `capture_worktree` calls with the live
    /// `CARGO_TARGET_DIR` and the production build probe, as this test does) run on a cargo worktree reached
    /// through a symlinked `agent-worktrees/<id>`. BOTH volume fields must land
    /// under the symlink TARGET, while the identity fields (`path`,
    /// `build_target_dir`) stay spelled through the link.
    #[cfg(unix)]
    #[test]
    fn capture_worktree_on_a_symlinked_worktree_reports_both_volume_paths_under_the_link_target() {
        let _amb = crate::test_env::isolated_ambient();
        let tmp = tempfile::tempdir().unwrap();
        let real_id = tmp.path().join("data").join("01a");
        let real_repo = real_id.join("qontinui-runner");
        std::fs::create_dir_all(real_repo.join("src-tauri")).unwrap();
        std::fs::write(real_repo.join("src-tauri").join("Cargo.toml"), "[package]").unwrap();
        let link_id = tmp.path().join("agent-worktrees").join("01a");
        std::fs::create_dir_all(link_id.parent().unwrap()).unwrap();
        std::os::unix::fs::symlink(&real_id, &link_id).unwrap();
        let worktree = link_id.join("qontinui-runner");

        let row = capture_worktree_with(
            "qontinui-runner",
            &worktree,
            resolve_build_target(&worktree, None),
            &super::super::reclaim::probe_building_for_census,
        );

        let canon_data = comparable_path(&std::fs::canonicalize(tmp.path().join("data")).unwrap());
        let link_prefix = normalize_path_str(&link_id);

        // Identity fields: unresolved, through the link.
        assert_eq!(row.path, normalize_path_str(&worktree));
        let target_dir = row
            .build_target_dir
            .as_deref()
            .expect("a cargo worktree has a target");
        assert!(
            target_dir.starts_with(&link_prefix),
            "{target_dir} not via the link"
        );

        // Volume fields: resolved, under the link target.
        let wt_vol = row
            .worktree_volume_path
            .as_deref()
            .expect("worktree volume observed");
        assert_eq!(
            wt_vol,
            comparable_path(&std::fs::canonicalize(&real_repo).unwrap())
        );
        assert!(
            wt_vol.starts_with(&canon_data),
            "{wt_vol} not under {canon_data}"
        );
        let bt_vol = row
            .build_target_volume_path
            .as_deref()
            .expect("build target volume observed");
        assert!(
            bt_vol.starts_with(&canon_data),
            "{bt_vol} not under {canon_data}"
        );
        assert!(
            !bt_vol.starts_with(&link_prefix),
            "{bt_vol} still via the link"
        );
    }

    /// A10 at the census: a worktree reached through a DANGLING symlink has no
    /// observed volume path — coord falls back to the lexical path rather than
    /// being handed the link's parent joined with the link's name as
    /// "resolved".
    #[cfg(unix)]
    #[test]
    fn a_dangling_symlinked_worktree_has_no_volume_path() {
        let tmp = tempfile::tempdir().unwrap();
        let link = tmp.path().join("agent-worktrees-01a");
        std::os::unix::fs::symlink(tmp.path().join("gone"), &link).unwrap();
        assert_eq!(resolved_volume_path(&link), None);
        assert_eq!(resolved_volume_path(&link.join("qontinui-runner")), None);
    }

    /// Rule 1 — an ABSOLUTE `CARGO_TARGET_DIR` wins over everything, and a
    /// pool path yields the bare slot id.
    #[test]
    fn build_target_honours_absolute_cargo_target_dir_and_extracts_the_slot() {
        let wt = tauri_worktree();
        let pool = wt.path().join("target-pool").join("slot-2");
        let bt = resolve_build_target(wt.path(), Some(&pool.to_string_lossy()));
        assert_eq!(bt.dir.as_deref(), Some(normalize_path_str(&pool).as_str()));
        assert_eq!(bt.slot.as_deref(), Some("slot-2"));
    }

    /// Rule 1, relative form — `CARGO_TARGET_DIR=../target-pool/slot-0` is
    /// exactly what `cargo-guard.sh` passes after `cd`ing to `src-tauri`, so
    /// it must resolve against the invocation dir and normalize the `..`
    /// away (no `\\?\`, no literal `..` left in the emitted path).
    #[test]
    fn build_target_resolves_relative_cargo_target_dir_against_the_invocation_dir() {
        let wt = tauri_worktree();
        let bt = resolve_build_target(wt.path(), Some("../target-pool/slot-0"));
        let expect = normalize_path_str(&wt.path().join("target-pool").join("slot-0"));
        assert_eq!(bt.dir.as_deref(), Some(expect.as_str()));
        assert_eq!(bt.slot.as_deref(), Some("slot-0"));
        assert!(!bt.dir.unwrap().contains(".."));
    }

    /// The `lkg` (last-known-good) slot is a pool slot too.
    #[test]
    fn build_slot_recognises_the_lkg_pool_slot() {
        let wt = tauri_worktree();
        let pool = wt.path().join("target-pool").join("lkg");
        let bt = resolve_build_target(wt.path(), Some(&pool.to_string_lossy()));
        assert_eq!(bt.slot.as_deref(), Some("lkg"));
    }

    /// Rule 2 — a NON-POOL target dir is reported, but `build_slot` stays
    /// `None`. A slot is never synthesised: the consumer is a deletion
    /// engine, so charging `target-agent/` to some slot would be worse than
    /// reporting nothing.
    #[test]
    fn build_slot_is_none_for_a_non_pool_target_dir() {
        let wt = tauri_worktree();
        let agent = wt.path().join("target-agent");
        let bt = resolve_build_target(wt.path(), Some(&agent.to_string_lossy()));
        assert_eq!(bt.dir.as_deref(), Some(normalize_path_str(&agent).as_str()));
        assert_eq!(bt.slot, None, "target-agent/ is not a pool slot");

        // A `target-pool` child that is NOT a recognised slot name is also
        // None — not a guess at the nearest slot.
        let odd = wt.path().join("target-pool").join("scratch");
        let bt = resolve_build_target(wt.path(), Some(&odd.to_string_lossy()));
        assert!(bt.dir.is_some());
        assert_eq!(bt.slot, None, "`scratch` is not slot-<N> and not lkg");
    }

    /// Rule 3 — with no override anywhere, the dir falls back to the SAME
    /// in-tree dir `target_bytes` measures, so the two fields describe one
    /// directory. No pool ⇒ no slot.
    #[test]
    fn build_target_falls_back_to_the_measured_in_tree_target() {
        let wt = tauri_worktree();
        let bt = resolve_build_target(wt.path(), None);
        let expect = normalize_path_str(&target_dir_for(wt.path()));
        assert_eq!(bt.dir.as_deref(), Some(expect.as_str()));
        assert_eq!(bt.slot, None);
    }

    /// Rule 4 (UNRESOLVABLE) — a worktree with no `Cargo.toml` at either
    /// candidate root is not a cargo project, so BOTH fields are `None`.
    /// This is the `qontinui-web` case: emitting `<worktree>/target` there
    /// would attribute a directory that no build will ever write.
    #[test]
    fn build_target_is_none_for_a_non_cargo_worktree() {
        let wt = tempfile::tempdir().unwrap();
        assert_eq!(
            resolve_build_target(wt.path(), None),
            BuildTarget::default()
        );
        // …and an env override does NOT rescue it — the worktree still has
        // no cargo build to attribute.
        assert_eq!(
            resolve_build_target(wt.path(), Some("D:/pool/target-pool/slot-1")),
            BuildTarget::default()
        );
        // A `src-tauri/` dir without a manifest is still not a cargo project.
        std::fs::create_dir_all(wt.path().join("src-tauri")).unwrap();
        assert_eq!(
            resolve_build_target(wt.path(), None),
            BuildTarget::default()
        );
    }

    /// An empty / whitespace-only `CARGO_TARGET_DIR` is treated as UNSET
    /// (cargo ignores it too) and must not produce the invocation dir itself
    /// as the target.
    #[test]
    fn empty_cargo_target_dir_is_treated_as_unset() {
        let wt = tauri_worktree();
        let fallback = resolve_build_target(wt.path(), None);
        assert_eq!(resolve_build_target(wt.path(), Some("")), fallback);
        assert_eq!(resolve_build_target(wt.path(), Some("   ")), fallback);
    }

    /// The configured-pool-slot tier: `.cargo/config.toml` `[build]
    /// target-dir`, relative to the dir CONTAINING `.cargo`.
    #[test]
    fn cargo_config_build_target_dir_is_the_middle_tier() {
        let wt = tauri_worktree();
        let cargo_dir = wt.path().join("src-tauri").join(".cargo");
        std::fs::create_dir_all(&cargo_dir).unwrap();
        std::fs::write(
            cargo_dir.join("config.toml"),
            "[build]\ntarget-dir = \"../target-pool/slot-1\"\n",
        )
        .unwrap();

        let bt = resolve_build_target(wt.path(), None);
        let expect = normalize_path_str(&wt.path().join("target-pool").join("slot-1"));
        assert_eq!(bt.dir.as_deref(), Some(expect.as_str()));
        assert_eq!(bt.slot.as_deref(), Some("slot-1"));

        // …and an env var still outranks it.
        let bt = resolve_build_target(wt.path(), Some("../target-pool/slot-2"));
        assert_eq!(bt.slot.as_deref(), Some("slot-2"));
    }

    /// Within one config file, `[env] CARGO_TARGET_DIR` outranks
    /// `[build] target-dir`, and `relative = true` rebases it onto the
    /// config's own directory.
    #[test]
    fn cargo_config_env_table_outranks_build_target_dir() {
        let wt = tauri_worktree();
        let cargo_dir = wt.path().join("src-tauri").join(".cargo");
        std::fs::create_dir_all(&cargo_dir).unwrap();
        std::fs::write(
            cargo_dir.join("config.toml"),
            "[build]\ntarget-dir = \"../target-pool/slot-1\"\n\
             [env]\nCARGO_TARGET_DIR = { value = \"../../target-pool/lkg\", relative = true }\n",
        )
        .unwrap();
        // `relative = true` ⇒ base is the dir holding `.cargo`
        // (`<wt>/src-tauri`), so `../../target-pool/lkg` lands beside the
        // tempdir's parent — assert on the SLOT, which is what a consumer
        // groups by, plus that the build table lost.
        let bt = resolve_build_target(wt.path(), None);
        assert_eq!(bt.slot.as_deref(), Some("lkg"));
        assert!(!bt.dir.unwrap().ends_with("slot-1"));
    }

    /// The real runner `.cargo/config.toml` sets `[env] SCCACHE_SERVER_PORT`
    /// and no target dir at all — a config file that names neither key must
    /// not short-circuit the walk into a bogus value.
    #[test]
    fn cargo_config_without_a_target_dir_falls_through() {
        let wt = tauri_worktree();
        let cargo_dir = wt.path().join("src-tauri").join(".cargo");
        std::fs::create_dir_all(&cargo_dir).unwrap();
        std::fs::write(
            cargo_dir.join("config.toml"),
            "[env]\nSCCACHE_SERVER_PORT = { value = \"4230\", force = false }\n",
        )
        .unwrap();
        let bt = resolve_build_target(wt.path(), None);
        assert_eq!(
            bt.dir.as_deref(),
            Some(normalize_path_str(&target_dir_for(wt.path())).as_str())
        );
        assert_eq!(bt.slot, None);
    }

    /// The config walk STOPS at the worktree root. A `.cargo/config.toml`
    /// ABOVE the repo (the shape `$CARGO_HOME/config.toml` takes when a
    /// checkout happens to live under the user profile) must NOT be picked
    /// up — otherwise resolution would depend on where the checkout sits
    /// rather than on how the repo is configured.
    #[test]
    fn cargo_config_above_the_worktree_root_is_ignored() {
        let outer = tempfile::tempdir().unwrap();
        let wt = outer.path().join("repo");
        std::fs::create_dir_all(wt.join("src-tauri")).unwrap();
        std::fs::write(wt.join("src-tauri").join("Cargo.toml"), "[package]").unwrap();

        // Config one level ABOVE the worktree root — out of bounds.
        let above = outer.path().join(".cargo");
        std::fs::create_dir_all(&above).unwrap();
        std::fs::write(
            above.join("config.toml"),
            "[build]\ntarget-dir = \"/somewhere/target-pool/slot-9\"\n",
        )
        .unwrap();

        let bt = resolve_build_target(&wt, None);
        assert_eq!(
            bt.dir.as_deref(),
            Some(normalize_path_str(&target_dir_for(&wt)).as_str()),
            "an out-of-repo config must not win"
        );
        assert_eq!(bt.slot, None);

        // The SAME file at the worktree root IS in bounds.
        let at_root = wt.join(".cargo");
        std::fs::create_dir_all(&at_root).unwrap();
        std::fs::write(
            at_root.join("config.toml"),
            "[build]\ntarget-dir = \"target-pool/slot-9\"\n",
        )
        .unwrap();
        assert_eq!(
            resolve_build_target(&wt, None).slot.as_deref(),
            Some("slot-9")
        );
    }

    /// `build_slot_for` is pure — pin the vocabulary directly, including the
    /// case-insensitivity Windows paths force on us.
    #[test]
    fn build_slot_vocabulary() {
        let cases: &[(&str, Option<&str>)] = &[
            (
                "D:/qontinui-root/qontinui-runner/target-pool/slot-2",
                Some("slot-2"),
            ),
            (
                "D:/qontinui-root/qontinui-runner/target-pool/slot-10",
                Some("slot-10"),
            ),
            (
                "D:/qontinui-root/qontinui-runner/target-pool/lkg",
                Some("lkg"),
            ),
            // Windows paths are case-insensitive; one slot must not key twice.
            (
                "D:/qontinui-root/qontinui-runner/Target-Pool/SLOT-2",
                Some("slot-2"),
            ),
            // Not a pool at all.
            ("D:/qontinui-root/qontinui-runner/target", None),
            ("D:/qontinui-root/qontinui-runner/target-agent", None),
            // Pool dir with nothing under it, or a non-slot child.
            ("D:/qontinui-root/qontinui-runner/target-pool", None),
            ("D:/qontinui-root/qontinui-runner/target-pool/scratch", None),
            ("D:/qontinui-root/qontinui-runner/target-pool/slot-", None),
            ("D:/qontinui-root/qontinui-runner/target-pool/slot-x", None),
        ];
        for (path, want) in cases {
            assert_eq!(
                build_slot_for(Path::new(path)).as_deref(),
                *want,
                "build_slot_for({path})"
            );
        }
    }

    #[test]
    fn collect_volumes_empty_when_no_drive_letters() {
        // POSIX-style paths have no drive letter → no volume rows (so CI
        // on linux gets a deterministic empty result).
        let paths = vec![PathBuf::from("/tmp/x"), PathBuf::from("/home/y")];
        assert!(collect_volumes(&sample_mounts(), &paths, unread).is_empty());
    }

    /// Mount list used by the pure volume-mapping tests: two Windows drives,
    /// a case-differing duplicate of one of them, a volume mounted into a
    /// FOLDER on one of them, a POSIX mount, and an empty optical drive.
    fn sample_mounts() -> Vec<MountReading> {
        vec![
            fixed_mount(r"C:\", 500, 100),
            fixed_mount(r"D:\", 4_000, 93),
            // The SAME volume reported twice, differing only in case (Windows
            // paths are case-insensitive) — a genuine duplicate, must collapse.
            fixed_mount(r"d:\", 4_000, 93),
            // A DIFFERENT volume that merely borrows D:'s letter — the normal
            // Windows way to attach a large data disk. Must NOT collapse into
            // `D:\`; keying on the drive letter used to drop it silently.
            fixed_mount(r"D:\data", 8_000, 7_000),
            fixed_mount("/mnt/data", 900, 800),
            // No media in the drive: total 0. NOT a volume with no space.
            fixed_mount(r"E:\", 0, 0),
        ]
    }

    /// A non-removable [`MountReading`] for the pure volume-mapping tests.
    fn fixed_mount(path: &str, total: u64, available: u64) -> MountReading {
        MountReading {
            mount: PathBuf::from(path),
            total,
            available,
            removable: false,
            read_only: false,
        }
    }

    /// A removable [`MountReading`].
    fn removable_mount(path: &str, total: u64, available: u64) -> MountReading {
        MountReading {
            removable: true,
            ..fixed_mount(path, total, available)
        }
    }

    /// THE Phase-1 step-2 property: a volume with no worktree on it is still
    /// reported. The path-filtered collector answers the census's attribution
    /// question and is deliberately kept; the all-volumes collector answers
    /// the product question ("how much disk is left?").
    #[test]
    fn all_volumes_sees_drives_the_worktree_filter_never_would() {
        let mounts = sample_mounts();

        let wanted: HashSet<String> = ["D:".to_string()].into_iter().collect();
        let filtered = volumes_from_mounts(&mounts, Some(&wanted), unread);
        assert_eq!(
            filtered
                .iter()
                .map(|v| v.volume.as_str())
                .collect::<Vec<_>>(),
            vec!["D:", "D:/data"],
            "the path-filtered collector reports the volumes reachable under the \
             wanted drive letter — the letter's root AND anything folder-mounted \
             on it, since a worktree under `D:\\data\\...` resolves to `D:`"
        );

        let all = volumes_from_mounts(&mounts, None, unread);
        // Key-sorted and de-duplicated (`BTreeMap`), so the wire order is
        // deterministic; `/mnt/data` sorts before `C:` on ASCII.
        assert_eq!(
            all.iter().map(|v| v.volume.as_str()).collect::<Vec<_>>(),
            vec!["/mnt/data", "C:", "D:", "D:/data"],
            "every mounted volume must be reported — including ones hosting no \
             worktree (C:), POSIX mounts, which have no drive letter, and a volume \
             mounted into a folder on another volume's letter"
        );
        let d = all
            .iter()
            .find(|v| v.volume == "D:")
            .expect("D: must be reported");
        assert_eq!(d.free_bytes, 93);
        assert_eq!(d.total_bytes, 4_000);
    }

    /// A volume mounted into a FOLDER is a real volume and must survive.
    ///
    /// Keying on the drive letter collapsed `D:\data` into `D:`, and
    /// [`volumes_from_mounts`]'s keep-the-first rule then discarded it with no
    /// log and no marker — a whole 8 TB data disk simply absent from a
    /// disk-monitoring feature, which is the fabricated absence invariant 2
    /// forbids. Genuine duplicates (`d:\` vs `D:\`, one volume Windows reports
    /// twice) must still collapse: the fix distinguishes DIFFERENT MOUNT POINTS
    /// from the SAME mount point spelled differently.
    #[test]
    fn a_folder_mounted_volume_is_reported_and_not_collapsed_into_its_drive_letter() {
        let all = volumes_from_mounts(&sample_mounts(), None, unread);

        let folder = all
            .iter()
            .find(|v| v.volume == "D:/data")
            .expect("a volume mounted into a folder must be reported, not silently dropped");
        assert_eq!(
            (folder.total_bytes, folder.free_bytes),
            (8_000, 7_000),
            "the folder-mounted volume must carry ITS OWN capacity, not the \
             root volume's"
        );
        assert_eq!(
            folder.drive_letter.as_deref(),
            Some("D:"),
            "the drive letter survives as a LABEL — it is just no longer the key"
        );

        let root = all
            .iter()
            .find(|v| v.volume == "D:")
            .expect("the drive root keeps its stable `D:` key (unchanged wire value)");
        assert_eq!((root.total_bytes, root.free_bytes), (4_000, 93));

        // …and the genuine duplicate is still collapsed.
        assert_eq!(
            all.iter().filter(|v| v.volume == "D:").count(),
            1,
            "`d:\\` and `D:\\` are ONE volume (Windows paths are case-insensitive) \
             and must not both be reported: {all:?}"
        );
    }

    /// The keying rule itself, at the unit level: a drive ROOT keys to the
    /// letter (the stable, pre-existing wire value), anything else keys to its
    /// own mount point.
    #[test]
    fn volume_key_is_the_letter_only_for_a_drive_root() {
        assert_eq!(volume_key(Path::new(r"D:\")), "D:");
        assert_eq!(volume_key(Path::new("D:/")), "D:");
        assert_eq!(volume_key(Path::new("d:")), "D:");
        assert_eq!(volume_key(Path::new(r"D:\data")), "D:/data");
        assert_eq!(volume_key(Path::new(r"C:\mnt\big")), "C:/mnt/big");
        assert_eq!(volume_key(Path::new("/mnt/data")), "/mnt/data");
        assert_eq!(volume_key(Path::new("/")), "/");

        // Windows dedup is case-insensitive; POSIX dedup is NOT.
        assert_eq!(
            volume_dedup_key("D:/Data", true),
            volume_dedup_key("d:/data", true)
        );
        assert_ne!(
            volume_dedup_key("/mnt/Data", false),
            volume_dedup_key("/mnt/data", false)
        );
    }

    /// A drive with no media reports `total_space() == 0`. Reporting it would
    /// render as "0 bytes free" — a fabricated zero for a volume that could
    /// not be read at all (INV-D1: absent is UNKNOWN, never zero).
    #[test]
    fn an_unreadable_zero_capacity_mount_is_dropped_not_reported_as_full() {
        let all = volumes_from_mounts(&sample_mounts(), None, unread);
        assert!(
            !all.iter().any(|v| v.volume == "E:"),
            "a zero-capacity mount must never appear as a volume: {all:?}"
        );
        assert!(
            all.iter().all(|v| v.total_bytes > 0),
            "no reported volume may claim zero capacity: {all:?}"
        );
    }

    /// The live probe, on whatever machine the tests run: it may legitimately
    /// return nothing (a container with no readable mounts), but anything it
    /// DOES return must be a usable reading.
    #[test]
    fn the_live_all_volumes_probe_never_emits_a_fabricated_zero() {
        for v in collect_all_volumes() {
            assert!(
                v.total_bytes > 0,
                "live probe emitted a zero-capacity volume: {v:?}"
            );
            assert!(!v.volume.is_empty(), "live probe emitted an unnamed volume");
        }
    }

    // -----------------------------------------------------------------
    // Low-disk alarm vs removable media — plan
    // `2026-10-28-runner-spawn-bursts-overwhelm-the-box-beyond-the-continuation-cap`
    // Phase 7. The incident: a ~3.8 GiB removable thumb drive (E:) holding
    // BIOS files logged `CRITICAL low disk on E: — 3.7 GB free (98.0%)` 228
    // times in twenty hours.
    // -----------------------------------------------------------------

    const GIB: u64 = 1024 * 1024 * 1024;

    /// No inode reading, for tests about bytes and keys.
    fn unread(_: &Path) -> InodeReading {
        InodeReading::default()
    }

    /// The floors with no environment override (warn 100 GiB, crit 25 GiB).
    const DEFAULT_FLOORS: LowDiskFloors = LowDiskFloors {
        warn: DEFAULT_LOW_DISK_WARN_BYTES,
        crit: DEFAULT_LOW_DISK_CRIT_BYTES,
    };

    /// A 16 GiB removable stick with ~3.7 GB free: under the 25 GiB critical
    /// floor however empty it is. (Larger than the incident's ~3.8 GiB stick;
    /// what matters is that it is under the floor.)
    fn removable_stick() -> VolumeReport {
        VolumeReport {
            volume: "E:".to_string(),
            drive_letter: Some("E:".to_string()),
            total_bytes: 16 * GIB,
            free_bytes: 3_700_000_000,
            removable: true,
            read_only: false,
            inodes: InodeReading::default(),
        }
    }

    /// A healthy internal drive holding the workspace.
    fn healthy_internal() -> VolumeReport {
        VolumeReport {
            volume: "D:".to_string(),
            drive_letter: Some("D:".to_string()),
            total_bytes: 4_000 * GIB,
            free_bytes: 2_000 * GIB,
            removable: false,
            read_only: false,
            inodes: InodeReading::default(),
        }
    }

    /// A verdict's alarms as `(volume key, level)` pairs.
    fn alarm_keys(verdict: &LowDiskVerdict<'_>) -> Vec<(String, LowDiskLevel)> {
        verdict
            .alarms
            .iter()
            .map(|(v, level)| (v.volume.clone(), *level))
            .collect()
    }

    /// The low-disk alarms for `volumes` at the default floors, with the
    /// in-use set KNOWN to be `in_use`.
    fn alarms_for(
        volumes: &[VolumeReport],
        in_use: &[&str],
        external_mount: Option<&str>,
    ) -> Vec<(String, LowDiskLevel)> {
        let paths: Vec<PathBuf> = in_use.iter().map(PathBuf::from).collect();
        alarm_keys(&low_disk_alarms(
            volumes,
            Some(&paths),
            external_mount.map(Path::new),
            DEFAULT_FLOORS,
        ))
    }

    /// A census snapshot holding `rows`, as `latest_census` would return it.
    fn snapshot_of(rows: Vec<WorktreeCensus>) -> CensusSnapshot {
        CensusSnapshot {
            req: Arc::new(WorktreeCensusReq {
                device_id: Uuid::nil(),
                tenant_id: None,
                volumes: vec![],
                worktrees: rows,
                cargo_locks: None,
                temp_volumes: None,
                walk_complete: None,
            }),
            taken_at: chrono::Utc::now(),
            build_ms: 0,
        }
    }

    /// A census row whose worktree is at `path` and whose builds land in
    /// `build_target_dir`.
    fn row_building_into(path: &str, build_target_dir: Option<&str>) -> WorktreeCensus {
        let mut r = row("qontinui-runner", path, 0);
        r.build_target_dir = build_target_dir.map(str::to_string);
        r
    }

    /// The publisher's whole pure path on a PRIMARY at the default floors.
    fn publisher_alarms(
        volumes: Vec<VolumeReport>,
        root: Option<&str>,
        snapshot: Option<CensusSnapshot>,
        external_mount: Option<&str>,
    ) -> Vec<(String, LowDiskLevel)> {
        publisher_alarms_with(
            volumes,
            DEFAULT_FLOORS,
            false,
            root,
            snapshot,
            external_mount,
        )
    }

    /// The publisher's whole pure path: [`publisher_probe_from`] with the
    /// given sources, then [`low_disk_alarms`] over what it handed on,
    /// including the floors the probe carried.
    fn publisher_alarms_with(
        volumes: Vec<VolumeReport>,
        floors: LowDiskFloors,
        secondary: bool,
        root: Option<&str>,
        snapshot: Option<CensusSnapshot>,
        external_mount: Option<&str>,
    ) -> Vec<(String, LowDiskLevel)> {
        let probe = publisher_probe_from(
            volumes,
            floors,
            || secondary,
            || root.map(PathBuf::from),
            || snapshot,
            external_mount.map(PathBuf::from),
            || None,
        );
        alarm_keys(&low_disk_alarms(
            &probe.volumes,
            probe.in_use.as_deref(),
            probe.external_mount.as_deref(),
            probe.floors,
        ))
    }

    /// THE Phase 7 property: a removable volume nothing the runner uses is on
    /// raises no alarm, even far under the critical floor.
    #[test]
    fn a_removable_volume_holding_no_worktree_raises_no_low_disk_alarm() {
        let volumes = vec![healthy_internal(), removable_stick()];
        assert_eq!(
            alarms_for(
                &volumes,
                &[
                    r"D:\qontinui-root\qontinui-runner",
                    "D:/qontinui-root/agent-worktrees/x"
                ],
                None,
            ),
            vec![],
            "a stick holding no worktree must not alarm"
        );
    }

    /// Removable media the runner IS using alarms exactly as before — a
    /// worktree on a stick that fills up is a real emergency.
    #[test]
    fn a_removable_volume_holding_a_worktree_path_raises_critical() {
        let volumes = vec![healthy_internal(), removable_stick()];
        assert_eq!(
            alarms_for(
                &volumes,
                &[
                    r"D:\qontinui-root\qontinui-runner",
                    r"e:\scratch\qontinui-coord"
                ],
                None,
            ),
            vec![("E:".to_string(), LowDiskLevel::Critical)],
            "a worktree path on the stick (any case, any separator) puts it in use"
        );
    }

    /// The filter is removable-only: a FIXED volume under the floor alarms
    /// with no worktree on it at all, exactly as before Phase 7.
    #[test]
    fn a_fixed_volume_under_the_floor_still_raises_critical() {
        let full_internal = VolumeReport {
            volume: "C:".to_string(),
            drive_letter: Some("C:".to_string()),
            total_bytes: 500 * GIB,
            free_bytes: 10 * GIB,
            removable: false,
            read_only: false,
            inodes: InodeReading::default(),
        };
        let nearly_full = VolumeReport {
            volume: "/mnt/data".to_string(),
            drive_letter: None,
            total_bytes: 1_000 * GIB,
            free_bytes: 60 * GIB,
            removable: false,
            read_only: false,
            inodes: InodeReading::default(),
        };
        assert_eq!(
            alarms_for(&[full_internal, nearly_full], &[], None),
            vec![
                ("C:".to_string(), LowDiskLevel::Critical),
                ("/mnt/data".to_string(), LowDiskLevel::Warn),
            ]
        );
    }

    /// nawa's ESP, measured 2026-11-03: a 1.02 GB fixed `/boot/efi` with
    /// 1.01 GB free. It cannot hold the 25 GiB critical floor even empty, so
    /// it follows the in-use rule a removable stick does: silent while nothing
    /// the runner uses is on it, Critical once something is (plan
    /// `2026-11-03-devops-headroom-grades-read-only-and-esp-volumes-against-the-disk-floor`
    /// Phase 4).
    #[test]
    fn a_fixed_volume_too_small_for_the_critical_floor_follows_the_in_use_rule() {
        let root = VolumeReport {
            volume: "/".to_string(),
            drive_letter: None,
            total_bytes: 500 * GIB,
            free_bytes: 200 * GIB,
            removable: false,
            read_only: false,
            inodes: InodeReading::default(),
        };
        let esp = VolumeReport {
            volume: "/boot/efi".to_string(),
            drive_letter: None,
            total_bytes: 1_020_000_000,
            free_bytes: 1_010_000_000,
            removable: false,
            read_only: false,
            inodes: InodeReading::default(),
        };
        let volumes = vec![root, esp];
        assert_eq!(
            alarms_for(&volumes, &["/home/u/qontinui-root/qontinui-runner"], None),
            vec![],
            "an ESP holding no in-use path must not alarm"
        );
        assert_eq!(
            alarms_for(&volumes, &["/boot/efi/scratch"], None),
            vec![("/boot/efi".to_string(), LowDiskLevel::Critical)],
            "a small fixed volume the runner uses alarms as before"
        );
        // UNKNOWN in-use set: it alarms, exactly as an unknown stick does.
        assert_eq!(
            alarm_keys(&low_disk_alarms(&volumes, None, None, DEFAULT_FLOORS)),
            vec![("/boot/efi".to_string(), LowDiskLevel::Critical)]
        );
        // The boundary is inclusive: total == crit is small; crit + 1 is not.
        let at_floor = VolumeReport {
            volume: "/var".to_string(),
            drive_letter: None,
            total_bytes: DEFAULT_LOW_DISK_CRIT_BYTES,
            free_bytes: GIB,
            removable: false,
            read_only: false,
            inodes: InodeReading::default(),
        };
        let above_floor = VolumeReport {
            volume: "/srv".to_string(),
            total_bytes: DEFAULT_LOW_DISK_CRIT_BYTES + 1,
            ..at_floor.clone()
        };
        assert_eq!(
            alarms_for(&[at_floor, above_floor], &[], None),
            vec![("/srv".to_string(), LowDiskLevel::Critical)],
            "a fixed volume above the critical floor alarms with nothing on it"
        );
    }

    /// A small fixed ROOT disk (a 20 GB `/` on a VM whose `/home` is on
    /// another disk) alarms with no worktree on it, while a small fixed
    /// `/boot/efi` holding nothing stays quiet.
    #[test]
    fn a_small_fixed_root_volume_still_alarms_with_nothing_in_use_on_it() {
        let small_root = VolumeReport {
            volume: "/".to_string(),
            drive_letter: None,
            total_bytes: 20_000_000_000,
            free_bytes: 500_000_000,
            removable: false,
            read_only: false,
            inodes: InodeReading::default(),
        };
        let home = VolumeReport {
            volume: "/home".to_string(),
            total_bytes: 2_000 * GIB,
            free_bytes: 1_000 * GIB,
            ..small_root.clone()
        };
        let esp = VolumeReport {
            volume: "/boot/efi".to_string(),
            total_bytes: 1_020_000_000,
            free_bytes: 1_010_000_000,
            ..small_root.clone()
        };
        assert_eq!(
            alarms_for(&[small_root, home, esp], &["/home/u/qontinui-root/w"], None),
            vec![("/".to_string(), LowDiskLevel::Critical)]
        );
    }

    /// The essential paths keep a small fixed volume in use: a small Windows
    /// system drive, or a small volume holding the runner's data dir, alarms
    /// with no worktree on it once [`essential_paths`]' entries are in the
    /// in-use list, as both edges put them.
    #[test]
    fn an_essential_path_keeps_a_small_fixed_volume_in_use() {
        let system = VolumeReport {
            volume: "C:".to_string(),
            drive_letter: Some("C:".to_string()),
            total_bytes: 20_000_000_000,
            free_bytes: 500_000_000,
            removable: false,
            read_only: false,
            inodes: InodeReading::default(),
        };
        let data = VolumeReport {
            volume: "/var/lib/qontinui".to_string(),
            drive_letter: None,
            ..system.clone()
        };
        let volumes = vec![system, data];
        assert_eq!(alarms_for(&volumes, &[], None), vec![]);
        assert_eq!(
            alarms_for(
                &volumes,
                &[r"C:\", "/var/lib/qontinui/com.qontinui.runner"],
                None
            ),
            vec![
                ("C:".to_string(), LowDiskLevel::Critical),
                ("/var/lib/qontinui".to_string(), LowDiskLevel::Critical),
            ]
        );
        assert!(
            essential_paths().iter().any(|p| p.is_absolute()),
            "the edge must name at least one absolute path"
        );
    }

    /// A read-only mount (nawa's `/mnt/winiso`, 0 free by construction) is
    /// not a capacity question: it never alarms, whatever is on it.
    #[test]
    fn a_read_only_volume_never_raises_a_low_disk_alarm() {
        let iso = VolumeReport {
            volume: "/mnt/winiso".to_string(),
            drive_letter: None,
            total_bytes: 8_150_000_000,
            free_bytes: 0,
            removable: false,
            read_only: true,
            inodes: InodeReading::default(),
        };
        let big_full_ro = VolumeReport {
            volume: "/mnt/archive".to_string(),
            total_bytes: 2_000 * GIB,
            ..iso.clone()
        };
        let volumes = vec![iso, big_full_ro];
        for in_use in [None, Some(vec![PathBuf::from("/mnt/winiso/x")])] {
            let verdict = low_disk_alarms(&volumes, in_use.as_deref(), None, DEFAULT_FLOORS);
            assert_eq!(alarm_keys(&verdict), vec![], "in_use = {in_use:?}");
            assert_eq!(
                verdict
                    .suppressed
                    .iter()
                    .map(|(v, why)| (v.volume.as_str(), *why))
                    .collect::<Vec<_>>(),
                vec![
                    ("/mnt/winiso", LowDiskSuppression::ReadOnly),
                    ("/mnt/archive", LowDiskSuppression::ReadOnly),
                ]
            );
        }
        // The publisher needs no in-use paths for a read-only volume.
        let probe = publisher_probe_from(
            volumes,
            DEFAULT_FLOORS,
            || panic!("the instance role must not be read"),
            || panic!("the root must not be read"),
            || panic!("the census must not be read"),
            None,
            || panic!("the target dir must not be read"),
        );
        assert_eq!(probe.in_use, Some(vec![]));
    }

    /// The publisher looks up in-use paths for a small fixed volume, because
    /// the alarm now reads them for one.
    #[test]
    fn the_publisher_probe_reads_paths_for_a_small_fixed_volume() {
        let esp = VolumeReport {
            volume: "/boot/efi".to_string(),
            drive_letter: None,
            total_bytes: 1_020_000_000,
            free_bytes: 1_010_000_000,
            removable: false,
            read_only: false,
            inodes: InodeReading::default(),
        };
        assert_eq!(
            publisher_alarms(
                vec![esp.clone()],
                Some("/home/u/qontinui-root"),
                Some(snapshot_of(vec![])),
                None,
            ),
            vec![]
        );
        assert_eq!(
            publisher_alarms(vec![esp], Some("/home/u/qontinui-root"), None, None),
            vec![("/boot/efi".to_string(), LowDiskLevel::Critical)],
            "no snapshot yet: in-use is UNKNOWN, so it alarms"
        );
    }

    /// A removable volume declared as the external volume
    /// (`crate::external_volume`) is in use by declaration, worktree or not.
    /// It is bound into a folder (`D:\qontinui-ext`), so this also pins the
    /// longest-mount resolution: the mount resolves to the folder-mounted
    /// volume, not to the `D:` it sits on.
    #[test]
    fn a_removable_volume_declared_external_alarms() {
        let external = VolumeReport {
            volume: "D:/qontinui-ext".to_string(),
            drive_letter: Some("D:".to_string()),
            total_bytes: 16 * GIB,
            free_bytes: 2 * GIB,
            removable: true,
            read_only: false,
            inodes: InodeReading::default(),
        };
        let volumes = vec![healthy_internal(), external];
        assert_eq!(
            alarms_for(&volumes, &[], Some(r"D:\qontinui-ext")),
            vec![("D:/qontinui-ext".to_string(), LowDiskLevel::Critical)]
        );
        assert_eq!(
            alarms_for(&volumes, &[], None),
            vec![],
            "undeclared and holding no worktree, the same volume is silent"
        );
    }

    /// The external mount a CALLER passes reaches the verdict: the edge reads
    /// `external_volume::declared()`, and `warn_on_low_disk` must not drop
    /// what it was handed.
    #[test]
    fn warn_on_low_disk_honours_the_callers_external_mount() {
        let volumes = vec![healthy_internal(), removable_stick()];
        let none_in_use: Vec<PathBuf> = vec![];
        assert!(
            warn_on_low_disk(
                &volumes,
                Some(&none_in_use),
                Some(Path::new(r"E:\")),
                DEFAULT_FLOORS
            ),
            "a stick the caller declares external must alarm"
        );
        assert!(
            !warn_on_low_disk(&volumes, Some(&none_in_use), None, DEFAULT_FLOORS),
            "the same stick, undeclared and unused, must not"
        );
    }

    /// W1: a `CARGO_TARGET_DIR` on a removable volume makes it the runner's
    /// even with no worktree on it — through the publisher's whole pure path
    /// and through the in-use list the census walk builds.
    #[test]
    fn a_removable_volume_holding_only_a_build_target_dir_alarms() {
        let snapshot = snapshot_of(vec![row_building_into(
            "D:/qontinui-root/qontinui-runner",
            Some("E:/cargo-target"),
        )]);
        assert_eq!(
            publisher_alarms(
                vec![healthy_internal(), removable_stick()],
                Some(r"D:\qontinui-root"),
                Some(snapshot.clone()),
                None,
            ),
            vec![("E:".to_string(), LowDiskLevel::Critical)],
            "the publisher must count the build target dir as in use"
        );

        let walked = in_use_paths(None, Some(snapshot.req.as_ref()));
        assert_eq!(
            alarms_for(
                &[healthy_internal(), removable_stick()],
                &walked
                    .iter()
                    .map(|p| p.to_str().unwrap())
                    .collect::<Vec<_>>(),
                None,
            ),
            vec![("E:".to_string(), LowDiskLevel::Critical)],
            "the census walk's in-use list must carry the build target dir"
        );
    }

    /// W2: the in-use list is the root, every row's worktree path, and every
    /// row's build target dir (a row with none contributes only its path).
    #[test]
    fn in_use_paths_covers_the_root_every_row_and_every_build_target_dir() {
        let snapshot = snapshot_of(vec![
            row_building_into("D:/w/a", Some("E:/target-a")),
            row_building_into("D:/w/b", None),
        ]);
        assert_eq!(
            in_use_paths(Some(PathBuf::from("D:/root")), Some(snapshot.req.as_ref())),
            vec![
                PathBuf::from("D:/root"),
                PathBuf::from("D:/w/a"),
                PathBuf::from("E:/target-a"),
                PathBuf::from("D:/w/b"),
            ]
        );
        assert_eq!(
            in_use_paths(None, None),
            Vec::<PathBuf>::new(),
            "no root and no snapshot: nothing"
        );
    }

    /// A row's symlink-RESOLVED paths, when observed, are what put a volume
    /// in use: the bytes are on the link target's volume, not the link's.
    #[test]
    fn in_use_paths_prefers_the_resolved_volume_paths() {
        let mut resolved = row_building_into("/home/w/a", Some("/home/w/a/target"));
        resolved.worktree_volume_path = Some("/data/w/a".to_string());
        resolved.build_target_volume_path = Some("/data/w/a/target".to_string());
        let snapshot = snapshot_of(vec![resolved, row_building_into("/home/w/b", Some("/t/b"))]);
        assert_eq!(
            in_use_paths(None, Some(snapshot.req.as_ref())),
            vec![
                PathBuf::from("/data/w/a"),
                PathBuf::from("/data/w/a/target"),
                PathBuf::from("/home/w/b"),
                PathBuf::from("/t/b"),
            ]
        );
    }

    /// W2: the publisher probe hands on the root, the snapshot's rows and
    /// build dirs, and the caller's external mount, once a removable volume is
    /// under a floor.
    #[test]
    fn the_publisher_probe_carries_root_rows_build_dirs_and_external() {
        let probe = publisher_probe_from(
            vec![healthy_internal(), removable_stick()],
            DEFAULT_FLOORS,
            || false,
            || Some(PathBuf::from("D:/root")),
            || {
                Some(snapshot_of(vec![row_building_into(
                    "D:/w/a",
                    Some("E:/target-a"),
                )]))
            },
            Some(PathBuf::from("F:/ext")),
            || None,
        );
        assert_eq!(
            probe.in_use,
            Some(vec![
                PathBuf::from("D:/root"),
                PathBuf::from("D:/w/a"),
                PathBuf::from("E:/target-a"),
            ])
        );
        assert_eq!(probe.external_mount, Some(PathBuf::from("F:/ext")));

        // A stick that holds only the workspace root alarms through the
        // publisher's path.
        assert_eq!(
            publisher_alarms(
                vec![healthy_internal(), removable_stick()],
                Some("E:/qontinui-root"),
                Some(snapshot_of(vec![])),
                None,
            ),
            vec![("E:".to_string(), LowDiskLevel::Critical)]
        );
        // …and through it, an external mount the caller declared.
        assert_eq!(
            publisher_alarms(
                vec![healthy_internal(), removable_stick()],
                None,
                Some(snapshot_of(vec![])),
                Some(r"E:\"),
            ),
            vec![("E:".to_string(), LowDiskLevel::Critical)]
        );
    }

    /// N1: the in-use paths are built only when a removable volume is UNDER
    /// the warn floor. A removable volume above it, or a fixed volume under
    /// it, never reads the root or the census.
    #[test]
    fn the_publisher_probe_reads_paths_only_for_a_removable_volume_under_a_floor() {
        let roomy_stick = VolumeReport {
            free_bytes: 500 * GIB,
            total_bytes: 512 * GIB,
            ..removable_stick()
        };
        let full_fixed = VolumeReport {
            free_bytes: GIB,
            ..healthy_internal()
        };
        for volumes in [vec![roomy_stick], vec![full_fixed]] {
            let probe = publisher_probe_from(
                volumes,
                DEFAULT_FLOORS,
                || panic!("the instance role must not be read"),
                || panic!("the root must not be read"),
                || panic!("the census must not be read"),
                None,
                || panic!("the target dir must not be read"),
            );
            assert_eq!(probe.in_use, Some(vec![]));
        }
    }

    /// W3: before the first census snapshot since start, where the worktrees
    /// are is UNKNOWN — a removable volume under a floor alarms rather than
    /// being silenced on a guess.
    #[test]
    fn before_the_first_census_snapshot_a_removable_volume_under_a_floor_alarms() {
        let probe = publisher_probe_from(
            vec![healthy_internal(), removable_stick()],
            DEFAULT_FLOORS,
            || false,
            || Some(PathBuf::from("D:/root")),
            || None,
            None,
            || None,
        );
        assert_eq!(probe.in_use, None, "no snapshot: in-use is UNKNOWN");
        assert_eq!(
            publisher_alarms(
                vec![healthy_internal(), removable_stick()],
                Some(r"D:\qontinui-root"),
                None,
                None,
            ),
            vec![("E:".to_string(), LowDiskLevel::Critical)]
        );
        // Once a snapshot exists and nothing in it is on the stick, it goes
        // quiet.
        assert_eq!(
            publisher_alarms(
                vec![healthy_internal(), removable_stick()],
                Some(r"D:\qontinui-root"),
                Some(snapshot_of(vec![row_building_into("D:/w/a", None)])),
                None,
            ),
            vec![]
        );
    }

    /// N4: a silenced volume is reported, and reported once.
    #[test]
    fn a_suppressed_volume_is_named_in_the_verdict_and_logged_once_per_key() {
        let volumes = [healthy_internal(), removable_stick()];
        let verdict = low_disk_alarms(&volumes, Some(&[]), None, DEFAULT_FLOORS);
        assert_eq!(
            verdict
                .suppressed
                .iter()
                .map(|(v, why)| (v.volume.as_str(), *why))
                .collect::<Vec<_>>(),
            vec![("E:", LowDiskSuppression::NotInUse)]
        );

        let seen = Mutex::new(HashSet::new());
        assert!(first_low_disk_suppression(&seen, "E:"));
        assert!(!first_low_disk_suppression(&seen, "E:"));
        assert!(first_low_disk_suppression(&seen, "F:"));
    }

    /// W-A: the overrides do not enforce `crit <= warn`. With the critical
    /// floor set ABOVE the warn floor, a removable volume holding the root
    /// with free space between the two is Critical, and the publisher must
    /// still look up its in-use paths rather than call it unused.
    #[test]
    fn reversed_floors_still_alarm_critical_for_a_removable_root_volume_between_them() {
        let reversed = LowDiskFloors {
            warn: 100 * GIB,
            crit: 150 * GIB,
        };
        let stick = VolumeReport {
            total_bytes: 512 * GIB,
            free_bytes: 120 * GIB,
            ..removable_stick()
        };
        assert_eq!(
            publisher_alarms_with(
                vec![healthy_internal(), stick],
                reversed,
                false,
                Some("E:/qontinui-root"),
                Some(snapshot_of(vec![])),
                None,
            ),
            vec![("E:".to_string(), LowDiskLevel::Critical)]
        );
    }

    /// W-B: a secondary instance runs no census, so its in-use set is KNOWN as
    /// its own root alone instead of UNKNOWN for its whole life. A stick
    /// holding none of its paths is suppressed; one holding its root alarms.
    #[test]
    fn a_secondary_instance_knows_its_own_root_and_never_waits_for_a_census() {
        let probe = publisher_probe_from(
            vec![healthy_internal(), removable_stick()],
            DEFAULT_FLOORS,
            || true,
            || Some(PathBuf::from("D:/secondary-root")),
            || panic!("a secondary must not wait on a census snapshot"),
            None,
            || None,
        );
        assert_eq!(probe.in_use, Some(vec![PathBuf::from("D:/secondary-root")]));
        assert_eq!(
            publisher_alarms_with(
                vec![healthy_internal(), removable_stick()],
                DEFAULT_FLOORS,
                true,
                Some("D:/secondary-root"),
                None,
                None,
            ),
            vec![],
            "a stick holding none of the secondary's paths is suppressed"
        );
        assert_eq!(
            publisher_alarms_with(
                vec![healthy_internal(), removable_stick()],
                DEFAULT_FLOORS,
                true,
                Some("E:/secondary-root"),
                None,
                None,
            ),
            vec![("E:".to_string(), LowDiskLevel::Critical)],
            "a stick holding the secondary's root alarms"
        );
    }

    /// Nit 2: a secondary's own cargo target dir is part of its KNOWN in-use
    /// set, so a stick holding only that build output alarms. Injected, never
    /// read from the process environment.
    #[test]
    fn a_secondary_counts_its_own_cargo_target_dir_as_in_use() {
        let probe = publisher_probe_from(
            vec![healthy_internal(), removable_stick()],
            DEFAULT_FLOORS,
            || true,
            || Some(PathBuf::from("D:/secondary-root")),
            || panic!("a secondary must not wait on a census snapshot"),
            None,
            || Some(PathBuf::from("E:/cargo-target")),
        );
        assert_eq!(
            probe.in_use,
            Some(vec![
                PathBuf::from("D:/secondary-root"),
                PathBuf::from("E:/cargo-target"),
            ])
        );
        assert_eq!(
            alarm_keys(&low_disk_alarms(
                &probe.volumes,
                probe.in_use.as_deref(),
                probe.external_mount.as_deref(),
                probe.floors,
            )),
            vec![("E:".to_string(), LowDiskLevel::Critical)]
        );
    }

    /// N-1: the census walk's alarm reaches `low_disk_alarms` with a KNOWN
    /// in-use list (the walked rows' worktree paths AND build target dirs),
    /// derived from one mount reading. `E:` holds only a build target dir and
    /// alarms. `D:\stick` is removable, under the floor and shares the walked
    /// row's drive letter, but holds none of its paths, so it is suppressed.
    #[test]
    fn the_walk_alarm_carries_build_dirs_and_its_known_in_use_list() {
        let mounts = vec![
            fixed_mount(r"D:\", 4_000 * GIB, 2_000 * GIB),
            removable_mount(r"D:\stick", 16 * GIB, GIB),
            removable_mount(r"E:\", 16 * GIB, GIB),
        ];
        let walked = snapshot_of(vec![row_building_into(r"D:\w\a", Some("E:/target"))]);
        assert_eq!(
            warn_on_walked_low_disk(&mounts, &walked.req, None, &[], DEFAULT_FLOORS),
            vec![("E:".to_string(), LowDiskLevel::Critical)]
        );
    }

    /// A path in a sibling folder that merely shares the mount's prefix
    /// (`D:/qontinui-extra` vs `D:/qontinui-ext`) is not on that volume.
    #[test]
    fn a_volume_holds_a_path_only_on_a_component_boundary() {
        assert!(volume_key_holds(
            "D:/qontinui-ext",
            "D:/qontinui-ext/targets"
        ));
        assert!(volume_key_holds("D:/qontinui-ext/", "d:/QONTINUI-EXT"));
        assert!(!volume_key_holds("D:/qontinui-ext", "D:/qontinui-extra/x"));
        assert!(volume_key_holds("E:", "E:/x"));
        assert!(!volume_key_holds("E:", "F:/x"));
        assert!(volume_key_holds("/", "/home/x"));
        assert!(
            !volume_key_holds("/mnt/Data", "/mnt/data/x"),
            "POSIX is case-sensitive"
        );
        assert_eq!(
            comparable_path(Path::new(r"\\?\E:\scratch")),
            "E:/scratch",
            "a canonicalized (verbatim) path compares against the plain key"
        );
    }

    /// A2: a verbatim UNC path (a share, as
    /// `canonicalize` returns it on Windows) becomes the proper `//srv/share`
    /// form, never the relative-looking `UNC/srv/share`. Pure string
    /// transform, so it runs on any OS.
    #[test]
    fn a_verbatim_unc_path_becomes_a_proper_unc_path() {
        assert_eq!(
            strip_verbatim_prefix("//?/UNC/srv/share/agent-worktrees/01a"),
            "//srv/share/agent-worktrees/01a"
        );
        assert_eq!(strip_verbatim_prefix("//?/unc/srv/share"), "//srv/share");
        assert_eq!(strip_verbatim_prefix("//?/E:/scratch"), "E:/scratch");
        assert_eq!(strip_verbatim_prefix("//srv/share/x"), "//srv/share/x");
        assert_eq!(strip_verbatim_prefix("/home/x"), "/home/x");
        // The backslashed spelling, through the full comparable form.
        assert_eq!(
            comparable_path(Path::new(r"\\?\UNC\srv\share\wt")),
            "//srv/share/wt"
        );
        // And it is held by the share's volume key, as `volume_key` spells it.
        let key = volume_key(Path::new(r"\\srv\share"));
        assert!(volume_key_holds(
            &key,
            &comparable_path(Path::new(r"\\?\UNC\srv\share\wt"))
        ));
    }

    /// `removable` flows from the mount reading into the report, and rides the
    /// wire only when true — a body with no removable volume is byte-identical
    /// to the pre-Phase-7 contract.
    #[test]
    fn removable_flows_into_the_report_and_is_skipped_on_the_wire_when_false() {
        let mut mounts = sample_mounts();
        mounts.push(MountReading {
            mount: PathBuf::from(r"F:\"),
            total: 16 * GIB,
            available: GIB,
            removable: true,
            read_only: false,
        });
        let all = volumes_from_mounts(&mounts, None, unread);
        let stick = all.iter().find(|v| v.volume == "F:").expect("F: reported");
        assert!(stick.removable);
        assert!(all
            .iter()
            .filter(|v| v.volume != "F:")
            .all(|v| !v.removable));

        let fixed = serde_json::to_value(healthy_internal()).unwrap();
        assert!(
            fixed.get("removable").is_none(),
            "a fixed volume must not carry the key: {fixed}"
        );
        let removable = serde_json::to_value(removable_stick()).unwrap();
        assert_eq!(removable.get("removable"), Some(&serde_json::json!(true)));
    }

    /// `read_only` is ALWAYS on the wire: `false` for a writable mount, `true`
    /// for a read-only one. Coord reads an absent key as UNKNOWN (an older
    /// runner build), so skipping `false` the way `removable` does would turn
    /// every writable volume into an unknown one.
    #[test]
    fn read_only_is_on_the_wire_for_writable_and_read_only_volumes() {
        let mut ro = fixed_mount("/mnt/winiso", 8_150_000_000, 0);
        ro.read_only = true;
        let mounts = vec![fixed_mount("/", 500 * GIB, 200 * GIB), ro];
        let all = volumes_from_mounts(&mounts, None, unread);
        let wire: Vec<serde_json::Value> = all
            .iter()
            .map(|v| serde_json::to_value(v).unwrap())
            .collect();
        let by_key = |key: &str| {
            wire.iter()
                .find(|v| v["volume"] == key)
                .unwrap_or_else(|| panic!("{key} reported: {wire:?}"))
                .clone()
        };
        assert_eq!(
            by_key("/").get("read_only"),
            Some(&serde_json::json!(false)),
            "a writable volume must carry read_only: false"
        );
        assert_eq!(
            by_key("/mnt/winiso").get("read_only"),
            Some(&serde_json::json!(true))
        );
    }

    /// Every reported volume carries the inode pair read AT ITS OWN MOUNT, and
    /// an unknown pair is `null` with its reason, never `0`.
    #[test]
    fn each_volume_carries_its_own_inode_pair_or_null_with_a_reason() {
        use super::super::fs_capacity::{capacity_from_statvfs, INODE_LIMIT_NOT_REPORTED};
        let mounts = vec![
            fixed_mount("/", 500 * GIB, 200 * GIB),
            fixed_mount("/data", 900 * GIB, 800 * GIB),
        ];
        let wire = serde_json::to_value(volumes_from_mounts(&mounts, None, |mount| {
            let (files, free) = if mount == Path::new("/") {
                (1_000, 40)
            } else {
                (0, 0)
            };
            InodeReading::from(&capacity_from_statvfs(4096, 100, 50, files, free))
        }))
        .unwrap();
        assert_eq!(
            wire,
            serde_json::json!([
                {
                    "volume": "/",
                    "total_bytes": 500 * GIB,
                    "free_bytes": 200 * GIB,
                    "read_only": false,
                    "inodes_total": 1_000,
                    "inodes_free": 40,
                    "inodes_unknown_reason": null,
                },
                {
                    "volume": "/data",
                    "total_bytes": 900 * GIB,
                    "free_bytes": 800 * GIB,
                    "read_only": false,
                    "inodes_total": null,
                    "inodes_free": null,
                    "inodes_unknown_reason": INODE_LIMIT_NOT_REPORTED,
                },
            ])
        );
    }

    /// The live collector reads inodes: each volume has a pair or a reason.
    #[test]
    fn the_live_volumes_all_say_something_about_inodes() {
        let volumes = collect_all_volumes();
        if volumes.is_empty() {
            eprintln!("SKIPPED: no readable mount here, so no inode reading was checked");
        }
        for v in volumes {
            let wire = serde_json::to_value(&v).unwrap();
            assert_ne!(
                wire["inodes_total"].is_u64(),
                wire["inodes_unknown_reason"].is_string(),
                "{wire}"
            );
        }
    }

    /// A temp mount rides the volumes-only body in its own key. A census chunk
    /// omits the key, because it did not look.
    #[test]
    fn temp_volumes_stay_out_of_volumes_and_off_census_chunks() {
        let poster = ChunkPoster {
            dest: None,
            device_id: Uuid::nil(),
            tenant_id: None,
            posted: 0,
            failed: 0,
            proof: WalkProof::begin(),
        };
        let chunk = poster.body(vec![healthy_internal()], Vec::new(), None);
        let chunk = serde_json::to_value(chunk).unwrap();
        assert!(chunk.get("temp_volumes").is_none(), "{chunk}");

        let tmp = TempVolumeReport {
            path: "/tmp".to_string(),
            volume: Some("/tmp".to_string()),
            total_bytes: Some(GIB),
            free_bytes: Some(0),
            bytes_unknown_reason: None,
            inodes: InodeReading::default(),
        };
        let tick = poster.volumes_body(vec![healthy_internal()], Some(vec![tmp]), None);
        let tick = serde_json::to_value(tick).unwrap();
        assert_eq!(tick["temp_volumes"][0]["volume"], "/tmp");
        assert_eq!(tick["volumes"], chunk["volumes"]);
    }

    /// The same volume is recognised across spellings; a folder mount is not its
    /// parent drive.
    #[test]
    fn a_mount_already_reported_is_recognised_by_its_key() {
        let volumes = volumes_from_mounts(
            &[
                fixed_mount(r"D:\", 500 * GIB, 200 * GIB),
                fixed_mount("/", 500 * GIB, 200 * GIB),
            ],
            None,
            unread,
        );
        assert!(is_reported_volume(&volumes, Path::new("d:/")));
        assert!(is_reported_volume(&volumes, Path::new("/")));
        assert!(!is_reported_volume(&volumes, Path::new("D:/tmp")));
        assert!(!is_reported_volume(&volumes, Path::new("/tmp")));
    }

    /// Before the first sample the reading is ABSENT, and absence is the
    /// UNKNOWN state — there is no zero-filled placeholder to mistake for a
    /// measurement. After a publish it is readable without touching disk,
    /// coord, or the census walk.
    #[test]
    fn a_published_volume_sample_is_readable_and_absence_is_unknown() {
        // Local cell so this never races the process-global one.
        let cell: RwLock<Option<VolumeSample>> = RwLock::new(None);
        assert!(
            cell.read().unwrap().is_none(),
            "an unsampled cell must hold None (UNKNOWN), never an empty reading"
        );

        let published = publish_volume_sample(vec![VolumeReport {
            volume: "D:".to_string(),
            drive_letter: Some("D:".to_string()),
            total_bytes: 4_000,
            free_bytes: 93,
            removable: false,
            read_only: false,
            inodes: InodeReading::default(),
        }]);
        assert_eq!(published.volumes.len(), 1);
        let read_back = latest_volume_sample().expect("a published sample must be readable");
        assert_eq!(read_back.volumes, published.volumes);
        assert_eq!(read_back.taken_at, published.taken_at);
    }

    #[test]
    fn the_volume_cadence_is_floored_and_survives_garbage() {
        assert_eq!(resolve_volume_interval(None), DEFAULT_VOLUME_INTERVAL_SECS);
        assert_eq!(
            resolve_volume_interval(Some("")),
            DEFAULT_VOLUME_INTERVAL_SECS
        );
        assert_eq!(
            resolve_volume_interval(Some("not-a-number")),
            DEFAULT_VOLUME_INTERVAL_SECS
        );
        // The knob may make the publisher QUIETER…
        assert_eq!(resolve_volume_interval(Some("300")), 300);
        assert_eq!(
            resolve_volume_interval(Some("3600")),
            MAX_VOLUME_INTERVAL_SECS,
            "the ceiling itself is a legal value"
        );
        // …never fast enough to hammer coord…
        assert_eq!(resolve_volume_interval(Some("1")), MIN_VOLUME_INTERVAL_SECS);
        assert_eq!(resolve_volume_interval(Some("0")), MIN_VOLUME_INTERVAL_SECS);
        // …and never so quiet that the feature is silently OFF. A well-formed
        // `u64` of 999999999 used to be accepted verbatim: monitoring disabled
        // for 31 years, announced by one `info!` at boot, with every disk
        // surface rendering `pending`/`stale` forever.
        assert_eq!(
            resolve_volume_interval(Some("999999999")),
            MAX_VOLUME_INTERVAL_SECS,
            "an out-of-band cadence must be CLAMPED, never allowed to disable the feature"
        );
        assert_eq!(
            resolve_volume_interval(Some(&u64::MAX.to_string())),
            MAX_VOLUME_INTERVAL_SECS
        );
        assert_eq!(
            resolve_volume_interval(Some("3601")),
            MAX_VOLUME_INTERVAL_SECS
        );
        // (The band itself — default inside [min, max] — is pinned at COMPILE
        // time by the `const _: () = assert!(…)` beside the constants, so a
        // bad edit fails the build rather than this test.)
    }

    /// R2: a HEALTHY tick must not consume the low-disk alarm's throttle
    /// budget.
    ///
    /// The bug this pins: the epoch was stamped UNCONDITIONALLY, before
    /// calling `warn_on_low_disk` — which emits nothing when every volume is
    /// above the floor. So a healthy boot at t=0 stamped the budget, and a
    /// disk crossing the CRITICAL floor at t=301 s saw `now - last = 1 < 300`
    /// and had its FIRST `error!` DROPPED; the alarm surfaced at t≈600 s, five
    /// minutes into the emergency it exists to announce.
    ///
    /// Driven through the pure [`emit_throttled`] seam with a local cell and an
    /// injected clock, so it is deterministic and never touches the process
    /// globals or the real time source.
    #[test]
    fn a_healthy_tick_does_not_consume_the_low_disk_alarm_budget() {
        let cell = AtomicU64::new(THROTTLE_NEVER);

        // t=0..300: healthy ticks. `emit` reports "nothing written".
        for t in [0_u64, 60, 120, 180, 240, 300] {
            assert!(
                !emit_throttled(&cell, t, LOW_DISK_LOG_THROTTLE_SECS, || false),
                "a healthy tick must not report an emission (t={t})"
            );
            assert_eq!(
                cell.load(Ordering::Acquire),
                THROTTLE_NEVER,
                "a healthy tick must leave the throttle budget UNSPENT (t={t})"
            );
        }

        // t=301: the disk crosses the critical floor. This is the line that
        // used to be swallowed.
        assert!(
            emit_throttled(&cell, 301, LOW_DISK_LOG_THROTTLE_SECS, || true),
            "the FIRST real alarm must fire immediately, whatever the healthy \
             ticks before it did"
        );
        assert_eq!(cell.load(Ordering::Acquire), 301);

        // …and from there the throttle does its actual job: the alarm is a
        // leading signal, not a per-minute heartbeat.
        assert!(
            !emit_throttled(&cell, 361, LOW_DISK_LOG_THROTTLE_SECS, || true),
            "a repeat alarm inside the window must be suppressed"
        );
        assert!(
            emit_throttled(&cell, 601, LOW_DISK_LOG_THROTTLE_SECS, || true),
            "once the window elapses the alarm fires again"
        );
        assert_eq!(cell.load(Ordering::Acquire), 601);
    }

    /// R6: the empty-probe warning is throttled too. On a machine with no
    /// readable mounts (a container) the condition is STANDING, so an
    /// unthrottled multi-line `warn!` on a 60 s publisher is log flood forever.
    #[test]
    fn the_empty_probe_warning_is_throttled_like_the_low_disk_alarm() {
        let cell = AtomicU64::new(THROTTLE_NEVER);
        let mut emissions = 0_u32;
        // Ten minutes of 60 s ticks on a mountless machine, starting at the
        // epoch — `THROTTLE_NEVER` is what makes `t=0` a usable stamp rather
        // than one that reads back as "never emitted".
        for t in (0_u64..600).step_by(60) {
            if emit_throttled(&cell, t, EMPTY_PROBE_LOG_THROTTLE_SECS, || true) {
                emissions += 1;
            }
        }
        assert_eq!(
            emissions, 2,
            "ten minutes of empty probes must log twice (t=0, t=300), not ten times"
        );
        // (That the throttle exceeds the publisher's cadence at all — without
        // which it throttles nothing — is pinned at COMPILE time beside the
        // constants.)
    }

    /// The empty-probe path must actually route through the throttle — a
    /// future edit that inlines a bare `warn!` back into
    /// `sample_and_publish_volumes` would restore the per-minute flood while
    /// the unit test above still passed.
    #[test]
    fn the_empty_probe_branch_calls_the_throttled_warner() {
        const SRC: &str = include_str!("census.rs");
        let prod = SRC
            .split_once(
                "
#[cfg(test)]
mod tests {",
            )
            .map(|(before, _)| before)
            .unwrap_or(SRC);
        let sampler = prod
            .split_once("pub(crate) async fn sample_and_publish_volumes(")
            .map(|(_, after)| after)
            .expect("sample_and_publish_volumes is the publisher's per-tick body");
        let body = sampler
            .split_once("\n}\n")
            .map(|(b, _)| b)
            .unwrap_or(sampler);
        assert!(
            body.contains("warn_on_empty_probe_throttled()"),
            "the empty-probe branch must go through the throttled warner"
        );
    }

    /// A volumes-only POST carries no worktree row, so it must NOT release
    /// the R3 census-before-reclaim boot gate — a 60s telemetry tick opening
    /// that gate would hand the reclaim poller the PREVIOUS boot's census,
    /// which is exactly the husk-creating race the gate exists to prevent.
    ///
    /// Source-level for the same reason the chokepoint pin above is: the
    /// alternative needs a live HTTP server plus a coord-configured profile,
    /// and this asserts the property that would be silently lost by a future
    /// "simplification" that folds `post_volumes` back into `post`.
    #[test]
    fn a_volumes_only_post_never_releases_the_census_boot_gate() {
        const SRC: &str = include_str!("census.rs");
        let prod = SRC
            .split_once(
                "
#[cfg(test)]
mod tests {",
            )
            .map(|(before, _)| before)
            .unwrap_or(SRC);

        let volumes_fn = prod
            .split_once("async fn post_volumes(")
            .map(|(_, after)| after)
            .expect("ChunkPoster::post_volumes is the volumes-only wire path");
        let body = volumes_fn
            .split_once("\n    }\n")
            .map(|(b, _)| b)
            .unwrap_or(volumes_fn);
        let squeezed: String = body.chars().filter(|c| !c.is_whitespace()).collect();
        assert!(
            squeezed.contains("self.send(body,false)"),
            "post_volumes must send with release_boot_gate = false"
        );
        assert!(
            !squeezed.contains("mark_first_census_posted"),
            "post_volumes must never mark a census as posted"
        );

        // …and the single send site must gate the mark on that flag.
        let send_fn = prod
            .split_once("async fn send(")
            .map(|(_, after)| after)
            .expect("ChunkPoster::send is the single wire send");
        let send_squeezed: String = send_fn
            .split_once("\n    }\n")
            .map(|(b, _)| b)
            .unwrap_or(send_fn)
            .chars()
            .filter(|c| !c.is_whitespace())
            .collect();
        assert!(
            send_squeezed.contains("ifrelease_boot_gate{mark_first_census_posted();}"),
            "the R3 boot gate must be released only for bodies that refresh \
             coord's WORKTREE view"
        );
    }

    /// The MIRROR of the test above, and the direction that actually fails
    /// dangerously.
    ///
    /// `a_volumes_only_post_never_releases_the_census_boot_gate` pins that the
    /// volumes path passes `false`. Nothing pinned that the CENSUS path still
    /// passes `true`. A future edit flipping it (say, "make both call sites
    /// consistent") would leave the census-before-reclaim boot gate closed for
    /// the whole process lifetime, permanently blocking the reclaim engine on
    /// every boot — failing SAFE (no deletions) and therefore silent: nothing
    /// alarms, reclaim simply never runs again.
    ///
    /// Source-level for the same reason its mirror is: asserting it live needs
    /// a coord-configured profile and an HTTP server.
    #[test]
    fn the_census_chunk_post_still_releases_the_boot_gate() {
        const SRC: &str = include_str!("census.rs");
        let prod = SRC
            .split_once(
                "
#[cfg(test)]
mod tests {",
            )
            .map(|(before, _)| before)
            .unwrap_or(SRC);

        let post_fn = prod
            .split_once("async fn post(&mut self, chunk: CensusChunk)")
            .map(|(_, after)| after)
            .expect("ChunkPoster::post is the census-chunk wire path");
        let body = post_fn
            .split_once("\n    }\n")
            .map(|(b, _)| b)
            .unwrap_or(post_fn);
        let squeezed: String = body.chars().filter(|c| !c.is_whitespace()).collect();
        assert!(
            squeezed.contains("self.send(body,true)"),
            "the census chunk POST must send with release_boot_gate = true, or the \
             R3 census-before-reclaim gate never opens and reclaim is disabled for \
             the whole boot"
        );
    }

    /// R3: the volume poster (and its TLS client) is built ONCE and reused
    /// across ticks, rebuilding only when the identity or coord base moves.
    ///
    /// The publisher runs on the `worker_threads(1)` publishers runtime shared
    /// with the census, reclaim, the orphan reaper, the maintenance executor
    /// and the fs backstop. Rebuilding per tick meant two `std::fs::read`s, a
    /// profile resolution, an instance probe and a full `reqwest::Client`
    /// build on that single async worker every 60 s — plus a fresh TCP+TLS
    /// handshake to coord every minute, forever, because the client's
    /// connection pool was dropped with it.
    #[test]
    fn the_volume_poster_is_reused_across_ticks_and_rebuilt_only_on_a_real_change() {
        let device = Uuid::nil();
        let key = VolumePosterKey {
            device_id: device,
            tenant_id: None,
            base: Some("https://coord.example".to_string()),
        };

        assert!(
            volume_poster_needs_rebuild(None, &key),
            "the first tick has nothing cached and must build"
        );
        assert!(
            !volume_poster_needs_rebuild(Some(&key), &key),
            "an unchanged identity + base must REUSE the poster — this is the \
             whole point: no per-tick fs reads, no per-tick TLS handshake"
        );

        // …but a real change still rebuilds, so `resolve_dest` (the one place
        // the secondary-instance identity guard lives) is re-consulted.
        let moved_base = VolumePosterKey {
            base: Some("https://coord.other".to_string()),
            ..key.clone()
        };
        assert!(
            volume_poster_needs_rebuild(Some(&key), &moved_base),
            "an active-profile switch that moves the coord base must rebuild"
        );
        let unconfigured = VolumePosterKey {
            base: None,
            ..key.clone()
        };
        assert!(
            volume_poster_needs_rebuild(Some(&key), &unconfigured),
            "coord becoming unconfigured must rebuild"
        );
        let moved_tenant = VolumePosterKey {
            tenant_id: Some(Uuid::from_u128(7)),
            ..key.clone()
        };
        assert!(
            volume_poster_needs_rebuild(Some(&key), &moved_tenant),
            "a tenant rebinding must rebuild — the bearer is selected per tenant"
        );
        let moved_device = VolumePosterKey {
            device_id: Uuid::from_u128(9),
            ..key.clone()
        };
        assert!(
            volume_poster_needs_rebuild(Some(&key), &moved_device),
            "a re-enrolled device must rebuild — the URL carries the device_id"
        );
    }

    /// …and the per-tick path must actually USE that cache, off the async
    /// worker. A future edit that re-inlines `ChunkPoster::new` into the tick
    /// restores the stall and the per-minute TLS handshake while the pure test
    /// above still passes.
    #[test]
    fn the_volume_tick_resolves_identity_off_the_async_worker_and_reuses_the_cache() {
        const SRC: &str = include_str!("census.rs");
        let prod = SRC
            .split_once(
                "
#[cfg(test)]
mod tests {",
            )
            .map(|(before, _)| before)
            .unwrap_or(SRC);
        let tick = prod
            .split_once("async fn post_volumes_to_coord(")
            .map(|(_, after)| after)
            .expect("post_volumes_to_coord is the publisher's per-tick coord path");
        let body = tick.split_once("\n}\n").map(|(b, _)| b).unwrap_or(tick);

        assert!(
            body.contains("volume_poster_cell()"),
            "the tick must go through the cached poster, not build a new one"
        );
        assert!(
            body.contains("spawn_blocking"),
            "identity/base resolution is blocking fs work and must never run on \
             the shared single-worker publishers runtime"
        );
        assert!(
            !body.contains("ChunkPoster::new("),
            "the tick must not construct a ChunkPoster directly — that is what \
             rebuilt the TLS client every 60 s"
        );
    }

    /// The tick hands coord what the live temp probe found, and only after the
    /// local sample and the alarm. Source-level like its neighbours: asserting it
    /// live needs a coord-configured profile and an HTTP server.
    #[test]
    fn the_volume_tick_posts_the_live_temp_probe_after_the_alarm() {
        const SRC: &str = include_str!("census.rs");
        // Production half only, so this test's own strings can never satisfy it.
        let (prod, _) = SRC.split_once("#[cfg(test)]\nmod tests {").expect("tests");
        let body_of = |signature: &str, end: &str| -> String {
            let (_, after) = prod.split_once(signature).expect(signature);
            let (body, _) = after.split_once(end).expect("the function ends");
            body.chars().filter(|c| !c.is_whitespace()).collect()
        };
        let sample = body_of("pub(crate) async fn sample_and_publish_volumes(", "\n}\n");
        let alarm = sample.find("warn_on_low_disk_throttled(").expect("alarm");
        let post = sample.find("post_volumes_to_coord(").expect("post");
        assert!(alarm < post, "the alarm must not wait for the POST path");
        assert!(!sample.contains("probe_temp_volumes("));

        let tick = body_of("async fn post_volumes_to_coord(", "\n}\n");
        assert!(tick.contains("lettemp_volumes=bounded_probe(&TEMP_VOLUMES_PROBE,"));
        assert!(tick.contains("probe_temp_volumes(&volumes_seen)"));
        assert!(tick.contains(".post_volumes(volumes,temp_volumes,cargo_locks)"));

        let post = body_of("async fn post_volumes(", "\n    }\n");
        assert!(post.contains("letbody=self.volumes_body(volumes,temp_volumes,cargo_locks);"));
    }

    /// A probe that hangs costs its own answer and nothing else: the caller gets
    /// UNKNOWN in bounded time, the next tick does not stack a second thread, and
    /// the probe works again once the first one ends.
    #[tokio::test]
    async fn a_hung_probe_is_unknown_and_is_not_stacked() {
        static PROBE: ProbeState = ProbeState::new("test probe");
        let short = Duration::from_millis(50);
        let long = Duration::from_secs(30);
        let (release, hold) = std::sync::mpsc::channel::<()>();

        assert_eq!(
            bounded_probe(&PROBE, short, move || hold.recv().ok()).await,
            None
        );
        assert_eq!(
            bounded_probe(&PROBE, long, || 1).await,
            None,
            "still running"
        );

        release.send(()).unwrap();
        let recovered = tokio::time::timeout(long, async {
            loop {
                if let Some(answer) = bounded_probe(&PROBE, long, || 2).await {
                    break answer;
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        });
        assert_eq!(recovered.await.expect("the flag clears"), 2);
    }

    #[test]
    fn capture_worktree_on_non_git_dir_is_clean_and_unbranched() {
        let _amb = crate::test_env::isolated_ambient();
        // A plain dir (no git) → branch/sha/age None, not dirty, no nm,
        // no target.
        let dir = tempfile::tempdir().unwrap();
        // Linux: the build probe reads the real `/proc`, restricted to the
        // builds THIS test spawned (none) — the box-wide snapshot answers
        // UNKNOWN whenever an unrelated build on a shared host is unreadable.
        #[cfg(target_os = "linux")]
        let row = capture_worktree_with(
            "qontinui-runner",
            dir.path(),
            resolve_build_target_live(dir.path()),
            &probe_builds_spawned_by_this_test(&[]),
        );
        // Elsewhere the probe is a lock test on `<dir>/target`, already
        // confined to the tempdir.
        #[cfg(not(target_os = "linux"))]
        let row = capture_worktree("qontinui-runner", dir.path());
        assert_eq!(row.repo, "qontinui-runner");
        assert!(row.branch.is_none());
        assert!(row.head_sha.is_none());
        assert!(!row.is_dirty);
        assert!(!row.nm_present);
        assert!(!row.target_present);
        assert_eq!(row.attributable_bytes, 0);
        assert!(row.last_access_mtime.is_some(), "dir mtime should read");
        // No git repo → no origin/main ref → landed_in_main is the honest
        // unknown `None` (which coord's gate reads as not-landed).
        assert!(row.landed_in_main.is_none());
        // The census `building` probe is now held-cargo-lock-only
        // (`probe_building_for_census`): a freshly-created tempdir has no
        // `target/*/.cargo-lock` held by a live cargo, so it is NOT building
        // — observed idle, never UNKNOWN, when the snapshot reads cleanly.
        // (The dropped root-mtime-recency heuristic is what over-reported the
        // fleet `count_building` gauge — see this plan's Phase 2.)
        assert_eq!(row.building, Some(false));

        // The production wiring (`capture_worktree` -> the cached box-wide
        // snapshot) on the same dir. The host decides only between idle and
        // UNKNOWN here (a neighbour's unreadable build is UNKNOWN for every
        // row), but no state of the box makes an empty tempdir BUILDING.
        #[cfg(target_os = "linux")]
        assert_ne!(
            capture_worktree("qontinui-runner", dir.path()).building,
            Some(true),
            "an empty tempdir is never reported building"
        );
    }

    /// A HERMETIC census build probe: a fresh, real `/proc` reading
    /// ([`super::super::cargo_locks::build_snapshot_now`], the reader the
    /// production snapshot uses) restricted to the build processes `pids` —
    /// the ones the calling test spawned — then attributed exactly as
    /// production does ([`super::super::reclaim::census_build_from_snapshot`]).
    ///
    /// Why not the box-wide snapshot: [`super::super::reclaim::attribute_build`]
    /// answers UNKNOWN for EVERY worktree while any build process on the box
    /// has an unreadable dir. On a shared self-hosted CI host (several runner
    /// instances under one user) another job's cargo is routinely in that
    /// state, which failed these tests `None` vs `Some(false)` SOLO-RED 3/3
    /// (job 156399650579, nawa-sup-3; finding `b583b390`). The UNKNOWN rule
    /// itself is pinned by `attribute_build_reports_the_locked_target_and_every_unknown`.
    /// An unreadable `/proc/locks` still yields `None` here — the test then
    /// fails on its own box's fault, never on a neighbour's.
    #[cfg(target_os = "linux")]
    fn probe_builds_spawned_by_this_test(
        pids: &[u32],
    ) -> impl Fn(&Path) -> super::super::reclaim::CensusBuild + '_ {
        move |worktree: &Path| {
            let snap = super::super::cargo_locks::build_snapshot_now().map(|mut s| {
                s.procs.retain(|p| pids.contains(&p.pid));
                s.foreign_unattributable_uids.clear();
                s
            });
            super::super::reclaim::census_build_from_snapshot(worktree, snap.as_ref())
        }
    }

    /// A linked worktree (`.git` FILE, a `Cargo.toml`) and a `.cargo-lock`
    /// in its own `target` (`in_tree`) or the primary's shared `target-agent`.
    /// Returns `(worktree, target root, lock file)`.
    #[cfg(target_os = "linux")]
    fn linux_build_fixture(tmp: &Path, in_tree: bool) -> (PathBuf, PathBuf, PathBuf) {
        let base = std::fs::canonicalize(tmp).unwrap();
        let wt = base
            .join("agent-worktrees")
            .join("a1")
            .join("qontinui-runner");
        std::fs::create_dir_all(wt.join("src-tauri")).unwrap();
        std::fs::write(wt.join(".git"), "gitdir: /nonexistent/admin/dir\n").unwrap();
        std::fs::write(wt.join("Cargo.toml"), "[package]\nname = \"x\"\n").unwrap();
        let target = if in_tree {
            wt.join("target")
        } else {
            base.join("qontinui-runner").join("target-agent")
        };
        std::fs::create_dir_all(target.join("debug")).unwrap();
        let lock = target.join("debug").join(".cargo-lock");
        std::fs::write(&lock, b"").unwrap();
        (wt, target, lock)
    }

    /// (a) A wrapper build in a linked worktree locks the PRIMARY's shared
    /// `target-agent`. The census row must say the worktree is building and
    /// that its build lands in `target-agent` — before this, Linux rows were
    /// never `building` and always reported the lexical `<wt>/target`.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_linux_wrapper_build_is_reported_building_in_the_shared_target_it_locks() {
        let _amb = crate::test_env::isolated_ambient();
        let tmp = tempfile::tempdir().unwrap();
        let (wt, target, lock) = linux_build_fixture(tmp.path(), false);

        let fake = super::super::cargo_locks::tests::spawn_fake_build(&lock, &wt.join("src-tauri"));
        let pids = [fake.pid()];
        let probe = probe_builds_spawned_by_this_test(&pids);
        let row = capture_worktree_with(
            "qontinui-runner",
            &wt,
            resolve_build_target_live(&wt),
            &probe,
        );
        drop(fake);
        // The release is visible in an UNFILTERED reading too: the reader no
        // longer lists the fake's pid at all, so the idle row below is the
        // reader seeing the build end, not only the filter dropping a pid.
        let after =
            super::super::cargo_locks::build_snapshot_now().expect("/proc/locks reads on Linux");
        assert!(
            !after.procs.iter().any(|p| p.pid == pids[0]),
            "a released build must leave the snapshot: {after:?}"
        );

        assert_eq!(row.building, Some(true), "{row:?}");
        assert_eq!(
            row.build_target_dir.as_deref(),
            Some(normalize_path_str(&target).as_str())
        );
        assert_eq!(row.build_slot, None);

        // Released → idle again, and the row falls back to the predicted dir.
        // The same probe: the fake's pid has exited, so a clean reading of
        // the box finds no build of this worktree.
        let idle = capture_worktree_with(
            "qontinui-runner",
            &wt,
            resolve_build_target_live(&wt),
            &probe,
        );
        assert_eq!(idle.building, Some(false));
        assert_eq!(idle.build_target_dir, resolve_build_target_live(&wt).dir);
        assert_ne!(idle.build_target_dir, row.build_target_dir);
    }

    /// (b) A genuine in-tree build keeps `<wt>/target` (priced dedicated).
    #[cfg(target_os = "linux")]
    #[test]
    fn a_linux_in_tree_build_is_reported_building_in_its_own_target() {
        let _amb = crate::test_env::isolated_ambient();
        let tmp = tempfile::tempdir().unwrap();
        let (wt, target, lock) = linux_build_fixture(tmp.path(), true);

        let fake = super::super::cargo_locks::tests::spawn_fake_build(&lock, &wt);
        let pids = [fake.pid()];
        let row = capture_worktree_with(
            "qontinui-runner",
            &wt,
            resolve_build_target_live(&wt),
            &probe_builds_spawned_by_this_test(&pids),
        );
        drop(fake);

        assert_eq!(row.building, Some(true), "{row:?}");
        assert_eq!(
            row.build_target_dir.as_deref(),
            Some(normalize_path_str(&target).as_str())
        );
    }

    const LANDED_TARGET_ENV: &str = "QONTINUI_TEST_LANDED_TARGET";

    /// Child of [`compute_landed_in_main_ignores_an_inherited_git_dir`]:
    /// skipped in a normal run, run only re-executed by it.
    #[test]
    #[ignore = "re-executed by compute_landed_in_main_ignores_an_inherited_git_dir"]
    fn inherited_git_dir_child_landed_in_main_reads_the_named_repo() {
        use crate::git_trunk::inherited_git_dir_reexec as reexec;
        let Some(target) = reexec::child_input(LANDED_TARGET_ENV) else {
            eprintln!("not under the re-exec parent; nothing to assert");
            return;
        };
        let decoy_git_dir = reexec::child_input("GIT_DIR").expect("set with the child flag");
        reexec::assert_inherited_git_dir(&decoy_git_dir);
        let target = Path::new(&target);

        // Control: a raw, UNscrubbed git with `-C <target>` answers for the
        // inherited decoy, whose HEAD IS on its trunk.
        let control = Command::new("git")
            .arg("-C")
            .arg(target)
            .args(["merge-base", "--is-ancestor", "HEAD", "origin/main"])
            .status()
            .expect("git runs");
        assert!(
            control.success(),
            "control: the inherited decoy must answer unscrubbed git"
        );

        // The production function answers for the repo it names: the
        // target's HEAD carries a commit its trunk does not have.
        assert_eq!(
            compute_landed_in_main(target),
            Some(false),
            "compute_landed_in_main must read the worktree it names, not an inherited GIT_DIR — \
             a wrong Some(true) here lets a worktree with unlanded work be reclaimed"
        );
        println!("{}", reexec::ASSERTED_MARKER);
    }

    /// The REAL census predicate under a `GIT_DIR` the process INHERITED (set
    /// on a re-executed child only). The target holds unlanded work, the decoy
    /// does not, so the inherited decoy would answer `Some(true)` — the
    /// reclaim-permitting answer — for the target.
    #[test]
    fn compute_landed_in_main_ignores_an_inherited_git_dir() {
        use crate::git_trunk::inherited_git_dir_reexec as reexec;
        let target = reexec::repo_with_origin_main(true);
        let decoy = reexec::repo_with_origin_main(false);
        assert_eq!(compute_landed_in_main(target.path()), Some(false));
        assert_eq!(compute_landed_in_main(decoy.path()), Some(true));
        reexec::run_child(
            module_path!(),
            "inherited_git_dir_child_landed_in_main_reads_the_named_repo",
            &decoy.path().join(".git"),
            &[(LANDED_TARGET_ENV, target.path().as_os_str())],
        );
    }

    #[test]
    fn landed_in_main_is_none_without_origin_main() {
        // A real git repo but no `origin/main` ref → undeterminable → None.
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path();
        let run = |args: &[&str]| {
            let ok = Command::new("git")
                .args([&["-C", path.to_str().unwrap()], args].concat())
                .output()
                .map(|o| o.status.success())
                .unwrap_or(false);
            assert!(ok, "git {args:?} should succeed");
        };
        run(&["init", "-q"]);
        run(&["config", "user.email", "t@example.com"]);
        run(&["config", "user.name", "t"]);
        std::fs::write(path.join("a.txt"), b"x").unwrap();
        run(&["add", "a.txt"]);
        run(&["commit", "-q", "-m", "c1"]);
        // No origin/main ref exists → compute returns None.
        assert!(compute_landed_in_main(path).is_none());
    }

    #[test]
    fn landed_in_main_true_when_head_is_ancestor_of_origin_main() {
        // Build a repo, create an `origin/main` ref AT HEAD via a local
        // bare "remote", then verify HEAD-is-ancestor → Some(true).
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path();
        let wt = path.to_str().unwrap();
        let git = |args: &[&str]| {
            let out = Command::new("git")
                .args([&["-C", wt], args].concat())
                .output()
                .unwrap();
            assert!(out.status.success(), "git {args:?} failed");
        };
        git(&["init", "-q"]);
        git(&["config", "user.email", "t@example.com"]);
        git(&["config", "user.name", "t"]);
        std::fs::write(path.join("a.txt"), b"x").unwrap();
        git(&["add", "a.txt"]);
        git(&["commit", "-q", "-m", "c1"]);
        // Point a local origin/main remote-tracking ref straight at HEAD.
        let head = git_capture(path, &["rev-parse", "HEAD"]).unwrap();
        git(&["update-ref", "refs/remotes/origin/main", &head]);
        assert_eq!(compute_landed_in_main(path), Some(true));

        // Add an unlanded commit on top → HEAD no longer ancestor and no
        // patch-id match → Some(false).
        std::fs::write(path.join("b.txt"), b"y").unwrap();
        git(&["add", "b.txt"]);
        git(&["commit", "-q", "-m", "c2"]);
        assert_eq!(compute_landed_in_main(path), Some(false));
    }

    // -----------------------------------------------------------------
    // Trunk-agnostic `landed_in_main` (plan
    // 2026-08-08-runner-census-landed-in-main-trunk-agnostic-and-fresh).
    //
    // Every test below FAILS on the pre-fix code, which hardcoded
    // `origin/main` in the rev-parse gate, the ancestry test and the
    // `git cherry` range.
    // -----------------------------------------------------------------

    /// Build a temp git repo with one commit. Returns a `git` runner bound
    /// to it. Shared by the trunk tests below.
    fn trunk_fixture(path: &Path) -> impl Fn(&[&str]) + '_ {
        let wt = path.to_str().unwrap();
        let git = move |args: &[&str]| {
            let out = Command::new("git")
                .args([&["-C", wt], args].concat())
                .output()
                .unwrap();
            assert!(out.status.success(), "git {args:?} failed");
        };
        git(&["init", "-q"]);
        git(&["config", "user.email", "t@example.com"]);
        git(&["config", "user.name", "t"]);
        std::fs::write(path.join("a.txt"), b"x").unwrap();
        git(&["add", "a.txt"]);
        git(&["commit", "-q", "-m", "c1"]);
        git
    }

    /// Phase 3 step 7 — a `master`-trunk repo resolves and answers
    /// `Some(true)` for a landed commit.
    ///
    /// This is the whole point of the plan: pre-fix, `rev-parse --verify
    /// origin/main` failed here, `?` short-circuited, and the function
    /// returned `None` forever for every worktree of such a repo. Five
    /// governed `qontinui-*` repos on this fleet have a non-`main` trunk
    /// (measured 2026-08-19), so this is a live class, not a hypothetical.
    #[test]
    fn landed_in_main_resolves_a_master_trunk_repo() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path();
        let git = trunk_fixture(path);

        // A `master`-trunk remote: origin/master exists, origin/main does NOT.
        let head = git_capture(path, &["rev-parse", "HEAD"]).unwrap();
        git(&["update-ref", "refs/remotes/origin/master", &head]);
        git(&[
            "symbolic-ref",
            "refs/remotes/origin/HEAD",
            "refs/remotes/origin/master",
        ]);

        // Guard the premise: the OLD hardcoded ref genuinely does not exist,
        // so a pass here cannot be an accident of a stray origin/main.
        assert!(
            git_capture(path, &["rev-parse", "--verify", "--quiet", "origin/main"]).is_none(),
            "fixture must NOT have an origin/main, or the test proves nothing"
        );

        assert_eq!(resolve_trunk_ref(path).as_deref(), Some("origin/master"));
        assert_eq!(compute_landed_in_main(path), Some(true));

        // And an unlanded commit on top is still correctly Some(false).
        std::fs::write(path.join("b.txt"), b"y").unwrap();
        git(&["add", "b.txt"]);
        git(&["commit", "-q", "-m", "c2"]);
        assert_eq!(compute_landed_in_main(path), Some(false));
    }

    /// Phase 3 step 8 — no resolvable trunk still yields the honest `None`,
    /// never a silent `false`. coord's G2 reads `None` as not-landed, so a
    /// `false` here would be indistinguishable from a measured verdict.
    #[test]
    fn landed_in_main_is_none_when_no_trunk_resolves() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path();
        let _git = trunk_fixture(path);

        // Neither origin/HEAD nor origin/main exists.
        assert!(resolve_trunk_ref(path).is_none());
        assert_eq!(compute_landed_in_main(path), None);
    }

    /// A STALE `origin/HEAD` — present, but naming a branch that no longer
    /// resolves — must NOT be trusted as the trunk. `origin/HEAD` is written
    /// at clone time and never auto-refreshed, and a wrong trunk is worse
    /// than an honest unknown: it can answer `Some(true)` and let a worktree
    /// be reclaimed. Rung 1 must fall through to rung 2 here.
    #[test]
    fn stale_origin_head_falls_through_to_origin_main() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path();
        let git = trunk_fixture(path);
        let head = git_capture(path, &["rev-parse", "HEAD"]).unwrap();

        // origin/HEAD points at a branch that does not exist; origin/main does.
        git(&[
            "symbolic-ref",
            "refs/remotes/origin/HEAD",
            "refs/remotes/origin/deleted-default",
        ]);
        git(&["update-ref", "refs/remotes/origin/main", &head]);

        assert_eq!(resolve_trunk_ref(path).as_deref(), Some("origin/main"));
        assert_eq!(compute_landed_in_main(path), Some(true));
    }

    /// Phase 3 step 10 — a rebase-land (SHA rewritten, patch identical) is
    /// still recognised via the `git cherry` patch-id path, on a non-`main`
    /// trunk. This is the case coord measured at 21% wrong (52 of 249
    /// ff-landed worktrees, prod 2026-08-07); the plan does not claim to fix
    /// that rate, but the patch-id path must keep working once the trunk is
    /// resolved rather than assumed.
    #[test]
    fn rebase_land_is_recognised_by_patch_id_on_a_master_trunk() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path();
        let git = trunk_fixture(path);
        let base = git_capture(path, &["rev-parse", "HEAD"]).unwrap();

        // A feature commit on a branch off `base`.
        git(&["checkout", "-q", "-b", "feature"]);
        std::fs::write(path.join("feat.txt"), b"feature\n").unwrap();
        git(&["add", "feat.txt"]);
        git(&["commit", "-q", "-m", "feat"]);
        let feature_sha = git_capture(path, &["rev-parse", "HEAD"]).unwrap();

        // Simulate the ff-land: the SAME patch replayed onto the trunk with
        // a different committer date, so the commit SHA differs while the
        // patch-id is identical — exactly what a coord rebase-land produces.
        git(&["checkout", "-q", "--detach", &base]);
        git(&["cherry-pick", "--no-commit", &feature_sha]);
        git(&[
            "-c",
            "user.email=t@example.com",
            "-c",
            "user.name=t",
            "commit",
            "-q",
            "-m",
            "feat (rebased onto trunk)",
        ]);
        let landed_sha = git_capture(path, &["rev-parse", "HEAD"]).unwrap();
        assert_ne!(
            landed_sha, feature_sha,
            "the fixture must rewrite the SHA, or it is not testing a rebase-land"
        );

        // Publish it as the repo's `master` trunk.
        git(&["update-ref", "refs/remotes/origin/master", &landed_sha]);
        git(&[
            "symbolic-ref",
            "refs/remotes/origin/HEAD",
            "refs/remotes/origin/master",
        ]);

        // Back on the feature branch: HEAD is NOT an ancestor of the trunk
        // (the SHA was rewritten), so only the patch-id path can answer.
        git(&["checkout", "-q", "feature"]);
        assert!(
            git_capture(
                path,
                &["merge-base", "--is-ancestor", "HEAD", "origin/master"]
            )
            .is_none(),
            "fixture must not be ancestor-reachable, or the patch-id path is untested"
        );
        assert_eq!(compute_landed_in_main(path), Some(true));
    }

    /// The base-divergence advisory is trunk-agnostic too — it used to
    /// hardcode `main` twice (`if branch == "main"` and
    /// `origin/main...HEAD`), so on a `master`-trunk repo it silently
    /// degraded to the bare branch name with no ahead/behind.
    #[test]
    fn base_divergence_uses_the_repo_trunk_not_main() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path();
        let git = trunk_fixture(path);

        git(&["branch", "-M", "master"]);
        let head = git_capture(path, &["rev-parse", "HEAD"]).unwrap();
        git(&["update-ref", "refs/remotes/origin/master", &head]);
        git(&[
            "symbolic-ref",
            "refs/remotes/origin/HEAD",
            "refs/remotes/origin/master",
        ]);

        // On the trunk branch itself → no divergence reported.
        assert_eq!(
            compute_canonical_base_divergence(path).as_deref(),
            Some("on:master")
        );

        // One commit ahead on a topic branch → real ahead/behind counts,
        // which the pre-fix code could not produce here.
        git(&["checkout", "-q", "-b", "topic"]);
        std::fs::write(path.join("c.txt"), b"z").unwrap();
        git(&["add", "c.txt"]);
        git(&["commit", "-q", "-m", "c2"]);
        assert_eq!(
            compute_canonical_base_divergence(path).as_deref(),
            Some("on:topic;0\t1")
        );
    }

    /// Ξ_Worktree P7.3 — canonical-checkout facts on a real temp git repo.
    /// Mirrors the git-tempdir idiom above. Drives the three compute helpers
    /// directly (a tempdir is not a canonical `<root>/<repo>/` checkout, so
    /// `capture_worktree` would resolve canonical to a real on-disk repo or
    /// None — we exercise the helpers against a controlled repo instead).
    #[test]
    fn canonical_checkout_facts_branch_dirty_and_divergence() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path();
        let wt = path.to_str().unwrap();
        let git = |args: &[&str]| {
            let out = Command::new("git")
                .args([&["-C", wt], args].concat())
                .output()
                .unwrap();
            assert!(out.status.success(), "git {args:?} failed");
        };
        git(&["init", "-q"]);
        git(&["config", "user.email", "t@example.com"]);
        git(&["config", "user.name", "t"]);
        // Name the initial branch deterministically (default may be main or
        // master depending on git config) so the assertions are stable.
        git(&["checkout", "-q", "-b", "feature-x"]);
        std::fs::write(path.join("a.txt"), b"x").unwrap();
        git(&["add", "a.txt"]);
        git(&["commit", "-q", "-m", "c1"]);

        // Branch resolves to the current branch.
        assert_eq!(
            compute_canonical_branch(path),
            Some("feature-x".to_string())
        );

        // Clean tree → Some(false); flips to Some(true) after an uncommitted
        // write.
        assert_eq!(compute_canonical_is_dirty(path), Some(false));
        std::fs::write(path.join("b.txt"), b"y").unwrap();
        assert_eq!(compute_canonical_is_dirty(path), Some(true));

        // Divergence string is non-empty (no origin/main here → falls back to
        // just the branch name, which is still a non-empty advisory string).
        let div = compute_canonical_base_divergence(path).expect("divergence Some");
        assert!(!div.is_empty(), "divergence string should be non-empty");
        assert!(div.starts_with("on:feature-x"), "got: {div}");
    }

    /// Edge 9171555e: the SharedBranch P1-clean input must see an untracked
    /// file that `status.showUntrackedFiles=no` hides from plain porcelain.
    #[test]
    fn canonical_is_dirty_sees_an_untracked_file_hidden_by_show_untracked_no() {
        let repo = super::super::dirty::repo_with_hidden_untracked_file();
        assert_eq!(compute_canonical_is_dirty(repo.path()), Some(true));
    }

    /// End-to-end at the census layer: a worktree holding ONLY the runner's
    /// own untracked scaffolding must report `is_dirty: false`, while genuine
    /// uncommitted work must still report `true`.
    ///
    /// The regression this pins: plain porcelain non-emptiness made every
    /// provisioned agent worktree dirty forever, and since neither the census
    /// nor the reclaim executor acts on a dirty worktree, ~34% of the backlog
    /// (1,792 of 5,322 measured 2026-07-28) was permanently unreclaimable.
    #[test]
    fn capture_worktree_ignores_runner_scaffolding_but_not_real_work() {
        let _amb = crate::test_env::isolated_ambient();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path();
        let wt = path.to_str().unwrap();
        let git = |args: &[&str]| {
            let out = Command::new("git")
                .args([&["-C", wt], args].concat())
                .output()
                .unwrap();
            assert!(out.status.success(), "git {args:?} failed");
        };
        git(&["init", "-q"]);
        git(&["config", "user.email", "t@example.com"]);
        git(&["config", "user.name", "t"]);
        std::fs::write(path.join("a.txt"), b"x").unwrap();
        git(&["add", "a.txt"]);
        git(&["commit", "-q", "-m", "c1"]);
        assert!(
            !capture_worktree("qontinui-runner", path).is_dirty,
            "a freshly committed tree is clean"
        );

        // Exactly what provisioning an agent worktree leaves behind.
        std::fs::create_dir_all(path.join(".claude").join("agents")).unwrap();
        std::fs::write(path.join(".claude").join("agents").join("r.md"), b"x").unwrap();
        std::fs::write(path.join(".coord-mcp-status"), b"UNREACHABLE").unwrap();
        std::fs::write(path.join(".mcp.json"), b"{}").unwrap();
        assert!(
            !capture_worktree("qontinui-runner", path).is_dirty,
            "runner-written scaffolding alone must NOT read as dirty"
        );

        // A tracked modification still does.
        std::fs::write(path.join("a.txt"), b"edited").unwrap();
        assert!(
            capture_worktree("qontinui-runner", path).is_dirty,
            "a tracked modification must still read as dirty"
        );
    }

    /// Ξ_Worktree P7.3 — `on:main` carve-out + ahead/behind formatting when
    /// `origin/main` resolves.
    #[test]
    fn canonical_checkout_facts_on_main_and_divergence_counts() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path();
        let wt = path.to_str().unwrap();
        let git = |args: &[&str]| {
            let out = Command::new("git")
                .args([&["-C", wt], args].concat())
                .output()
                .unwrap();
            assert!(out.status.success(), "git {args:?} failed");
        };
        git(&["init", "-q"]);
        git(&["config", "user.email", "t@example.com"]);
        git(&["config", "user.name", "t"]);
        git(&["checkout", "-q", "-b", "main"]);
        std::fs::write(path.join("a.txt"), b"x").unwrap();
        git(&["add", "a.txt"]);
        git(&["commit", "-q", "-m", "c1"]);

        // On main → exact "on:main" carve-out (no rev-list needed).
        assert_eq!(
            compute_canonical_base_divergence(path),
            Some("on:main".to_string())
        );

        // Point a local origin/main at HEAD, branch off, add one ahead commit
        // → divergence string carries the rev-list left-right counts.
        let head = git_capture(path, &["rev-parse", "HEAD"]).unwrap();
        git(&["update-ref", "refs/remotes/origin/main", &head]);
        git(&["checkout", "-q", "-b", "topic"]);
        std::fs::write(path.join("c.txt"), b"z").unwrap();
        git(&["add", "c.txt"]);
        git(&["commit", "-q", "-m", "c2"]);
        let div = compute_canonical_base_divergence(path).expect("divergence Some");
        // origin/main...HEAD: 0 behind, 1 ahead → "on:topic;0\t1".
        assert!(div.starts_with("on:topic;"), "got: {div}");
        assert!(div.contains('1'), "should report the 1 ahead commit: {div}");
    }

    // -----------------------------------------------------------------
    // Chunked-emission tests. All operate on LOCAL state (a Chunker, a
    // channel, a local RwLock cell) — never on the global LATEST_CENSUS,
    // which concurrent tests in other modules also publish to.
    // -----------------------------------------------------------------

    /// Minimal census row for chunk tests.
    fn row(repo: &str, path: &str, bytes: u64) -> WorktreeCensus {
        WorktreeCensus {
            repo: repo.to_string(),
            path: path.to_string(),
            branch: None,
            head_sha: None,
            head_age_secs: None,
            is_dirty: false,
            is_dirty_known: true,
            nm_present: false,
            nm_is_junction: false,
            nm_bytes: 0,
            nm_exclusive_bytes: Some(0),
            target_present: bytes > 0,
            target_is_junction: false,
            target_bytes: bytes,
            target_exclusive_bytes: Some(bytes),
            build_target_dir: None,
            build_slot: None,
            build_target_volume_path: None,
            worktree_volume_path: None,
            last_access_mtime: None,
            dir_created_at: None,
            attributable_bytes: bytes,
            landed_in_main: None,
            building: None,
            canonical_current_branch: None,
            canonical_is_dirty: None,
            canonical_base_divergence: None,
            custody_session_id: None,
            custody_session_name: None,
            custody_last_seen: None,
            custody_last_seen_epoch: None,
            custody_work_unit_id: None,
            custody_plan_slug: None,
            custody_intent: None,
            custody_wip_ref: None,
            custody_wip_commit: None,
            custody_wip_state: None,
            custody_occupants: None,
            head_session_id: None,
            head_session_name: None,
        }
    }

    #[test]
    fn chunker_flushes_on_row_boundary() {
        let mut c = Chunker::new(3, Duration::from_secs(3600));
        let mut flushed = Vec::new();
        for i in 0..7 {
            if let Some(chunk) = c.push(row("r", &format!("p{i}"), 0)) {
                flushed.push(chunk);
            }
        }
        assert_eq!(flushed.len(), 2, "3-row bound over 7 rows → two flushes");
        assert_eq!(flushed[0].len(), 3);
        assert_eq!(flushed[1].len(), 3);
        assert_eq!(flushed[0][0].path, "p0");
        assert_eq!(flushed[1][0].path, "p3");
        let rem = c.take_remainder();
        assert_eq!(rem.len(), 1, "the 7th row stays buffered until finish");
        assert_eq!(rem[0].path, "p6");
        assert!(c.take_remainder().is_empty(), "remainder drains the buffer");
    }

    #[test]
    fn chunker_flushes_on_time_boundary_whichever_first() {
        // Row bound is huge; only the 60s age bound can flush.
        let mut c = Chunker::new(1000, Duration::from_secs(60));
        let t0 = Instant::now();
        assert!(c.push_at(row("r", "a", 0), t0).is_none());
        assert!(
            c.push_at(row("r", "b", 0), t0 + Duration::from_secs(30))
                .is_none(),
            "age below the bound must not flush"
        );
        let chunk = c
            .push_at(row("r", "c", 0), t0 + Duration::from_secs(61))
            .expect("61s since the oldest buffered row must flush");
        assert_eq!(chunk.len(), 3, "the time flush carries the whole buffer");
        // The next row starts a fresh window anchored at ITS push time.
        assert!(
            c.push_at(row("r", "d", 0), t0 + Duration::from_secs(90))
                .is_none(),
            "new window: 0s old, row bound not hit"
        );
        assert_eq!(c.take_remainder().len(), 1);
    }

    #[test]
    fn chunk_emitter_sends_volumes_only_on_final_chunk() {
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<CensusChunk>();
        let mut emitter = ChunkEmitter::new(Chunker::new(2, Duration::from_secs(3600)), tx);
        for i in 0..5 {
            emitter.on_row(row("r", &format!("p{i}"), 0));
        }
        emitter.finish(
            vec![VolumeReport {
                volume: "D:".to_string(),
                drive_letter: Some("D:".to_string()),
                total_bytes: 100,
                free_bytes: 40,
                removable: false,
                read_only: false,
                inodes: InodeReading::default(),
            }],
            WalkWholeness::default(),
        );

        let mut chunks = Vec::new();
        while let Ok(c) = rx.try_recv() {
            chunks.push(c);
        }
        assert_eq!(chunks.len(), 3, "2+2 full chunks plus the final remainder");
        assert!(
            chunks[..2].iter().all(|c| c.volumes.is_none()),
            "intermediate chunks must NEVER carry volumes (coord's \
             worktree_volume table has no retention prune)"
        );
        let last = chunks.last().unwrap();
        assert_eq!(last.rows.len(), 1, "the 5th row rides the final chunk");
        assert_eq!(
            last.volumes.as_ref().map(|v| v.len()),
            Some(1),
            "the final chunk carries the walk's volume reports"
        );
    }

    #[test]
    fn merged_snapshot_upserts_by_repo_and_path() {
        let device = Uuid::nil();
        let prev = CensusSnapshot {
            req: Arc::new(WorktreeCensusReq {
                device_id: device,
                tenant_id: None,
                volumes: vec![VolumeReport {
                    volume: "D:".to_string(),
                    drive_letter: Some("D:".to_string()),
                    total_bytes: 100,
                    free_bytes: 50,
                    removable: false,
                    read_only: false,
                    inodes: InodeReading::default(),
                }],
                worktrees: vec![
                    row("qontinui-runner", "D:/x/a", 10),
                    row("qontinui-runner", "D:/x/b", 20),
                    // Same PATH, different repo — must be a distinct key.
                    row("qontinui-coord", "D:/x/a", 30),
                ],
                cargo_locks: None,
                temp_volumes: None,
                walk_complete: None,
            }),
            taken_at: chrono::Utc::now() - chrono::Duration::hours(2),
            build_ms: 12_345,
        };

        let now = chrono::Utc::now();
        let chunk = vec![
            row("qontinui-runner", "D:/x/a", 99), // update
            row("qontinui-runner", "D:/x/c", 7),  // insert
        ];
        let merged = merged_snapshot(Some(&prev), &chunk, device, None, now);

        assert_eq!(merged.req.worktrees.len(), 4, "1 update + 1 insert over 3");
        let by_key = |repo: &str, path: &str| {
            merged
                .req
                .worktrees
                .iter()
                .find(|w| w.repo == repo && w.path == path)
                .map(|w| w.attributable_bytes)
        };
        assert_eq!(by_key("qontinui-runner", "D:/x/a"), Some(99), "updated");
        assert_eq!(by_key("qontinui-runner", "D:/x/b"), Some(20), "kept");
        assert_eq!(
            by_key("qontinui-coord", "D:/x/a"),
            Some(30),
            "same path in another repo untouched — the key is (repo, path)"
        );
        assert_eq!(by_key("qontinui-runner", "D:/x/c"), Some(7), "inserted");
        assert_eq!(merged.taken_at, now, "taken_at = time of the newest chunk");
        assert_eq!(
            merged.build_ms, 12_345,
            "build_ms stays the last COMPLETED walk's duration"
        );
        assert_eq!(
            merged.req.volumes, prev.req.volumes,
            "chunk merges never touch volumes"
        );
    }

    #[test]
    fn merged_snapshot_cold_start_has_chunk_rows_and_zero_build_ms() {
        let now = chrono::Utc::now();
        let chunk = vec![row("qontinui-runner", "D:/x/a", 1)];
        let merged = merged_snapshot(None, &chunk, Uuid::nil(), None, now);
        assert_eq!(merged.req.worktrees.len(), 1);
        assert!(merged.req.volumes.is_empty());
        assert_eq!(merged.build_ms, 0, "no walk has completed yet");
        assert_eq!(merged.taken_at, now);
    }

    #[test]
    fn chunk_merge_then_complete_walk_replace_drops_vanished_paths() {
        // Local cell — the exact production functions, no global state.
        let cell: RwLock<Option<CensusSnapshot>> = RwLock::new(None);

        // Two chunks of an in-flight walk accumulate…
        merge_chunk_into_cell(
            &cell,
            &[row("qontinui-runner", "D:/x/a", 1)],
            Uuid::nil(),
            None,
        );
        merge_chunk_into_cell(
            &cell,
            &[
                row("qontinui-runner", "D:/x/a", 2), // fresher re-observation
                row("qontinui-runner", "D:/x/b", 3),
            ],
            Uuid::nil(),
            None,
        );
        {
            let g = cell.read().unwrap();
            let snap = g.as_ref().expect("merges created a snapshot");
            assert_eq!(snap.req.worktrees.len(), 2);
            assert_eq!(snap.req.worktrees[0].attributable_bytes, 2, "upserted");
        }

        // Empty chunk (a final chunk can have no remainder) is a no-op.
        merge_chunk_into_cell(&cell, &[], Uuid::nil(), None);
        assert_eq!(
            cell.read().unwrap().as_ref().unwrap().req.worktrees.len(),
            2
        );

        // …then the COMPLETED walk replaces the snapshot wholesale: path b
        // vanished from disk mid-walk and is dropped by the replace (chunk
        // merges alone could never remove it).
        publish_census_to_cell(
            &cell,
            WorktreeCensusReq {
                device_id: Uuid::nil(),
                tenant_id: None,
                volumes: Vec::new(),
                worktrees: vec![row("qontinui-runner", "D:/x/a", 5)],
                cargo_locks: None,
                temp_volumes: None,
                walk_complete: None,
            },
            777,
        );
        let g = cell.read().unwrap();
        let snap = g.as_ref().unwrap();
        assert_eq!(snap.req.worktrees.len(), 1, "vanished path b dropped");
        assert_eq!(snap.req.worktrees[0].path, "D:/x/a");
        assert_eq!(snap.build_ms, 777, "replace records the walk duration");
    }

    #[test]
    fn attributable_bytes_sums_nm_and_target() {
        let _amb = crate::test_env::isolated_ambient();
        let dir = tempfile::tempdir().unwrap();
        let nm = dir.path().join("node_modules");
        std::fs::create_dir(&nm).unwrap();
        std::fs::write(nm.join("x"), vec![0u8; 10]).unwrap();
        let target = dir.path().join("target");
        std::fs::create_dir(&target).unwrap();
        std::fs::write(target.join("y"), vec![0u8; 20]).unwrap();
        let row = capture_worktree("qontinui-coord", dir.path());
        assert_eq!(row.nm_bytes, 10);
        assert_eq!(row.target_bytes, 20);
        assert_eq!(row.attributable_bytes, 30);
    }

    /// An own `node_modules` holding a file hardlinked from outside it (a pnpm
    /// tree imported from the store): the file counts in `nm_bytes`, the
    /// apparent size, and not in `attributable_bytes`, since removing the
    /// worktree frees none of it. Plan
    /// `2026-11-22-worktree-census-counts-hardlinked-pnpm-store-bytes-as-reclaimable`.
    #[cfg(unix)]
    #[test]
    fn attributable_bytes_exclude_a_store_hardlinked_node_modules_file() {
        let _amb = crate::test_env::isolated_ambient();
        let store = tempfile::tempdir().unwrap();
        let dir = tempfile::tempdir().unwrap();
        let nm = dir.path().join("node_modules");
        std::fs::create_dir(&nm).unwrap();
        let stored = store.path().join("pkg.js");
        std::fs::write(&stored, vec![0u8; 5000]).unwrap();
        std::fs::hard_link(&stored, nm.join("pkg.js")).unwrap();
        std::fs::write(nm.join("own.json"), vec![0u8; 12]).unwrap();
        let row = capture_worktree("qontinui-web", dir.path());
        assert_eq!(row.nm_bytes, 5012, "apparent size counts the store file");
        assert_eq!(row.nm_exclusive_bytes, Some(12));
        assert_eq!(
            row.attributable_bytes, 12,
            "only the unshared bytes are reclaimable"
        );
    }

    /// The same property, entered the way the census population is: the
    /// workspace walk (`enumerate_worktrees_with`) that `spawn_census`'s feed
    /// runs, over a canonical `qontinui-*` checkout whose own `node_modules`
    /// is hardlinked to a store outside it.
    #[cfg(unix)]
    #[test]
    fn the_census_walk_reports_store_hardlinked_node_modules_as_unreclaimable() {
        let _amb = crate::test_env::isolated_ambient();
        let store = tempfile::tempdir().unwrap();
        let root = tempfile::tempdir().unwrap();
        let repo = root.path().join("qontinui-web");
        std::fs::create_dir(&repo).unwrap();
        // A real (empty) repo, so git's discovery stops here instead of
        // walking up into whatever repo TMPDIR may sit inside.
        let init = Command::new("git")
            .args(["init", "-q"])
            .current_dir(&repo)
            .status()
            .expect("git runs");
        assert!(init.success(), "git init succeeds");
        let nm = repo.join("node_modules");
        std::fs::create_dir(&nm).unwrap();
        let stored = store.path().join("pkg.js");
        std::fs::write(&stored, vec![0u8; 5000]).unwrap();
        std::fs::hard_link(&stored, nm.join("pkg.js")).unwrap();
        std::fs::write(nm.join("own.json"), vec![0u8; 12]).unwrap();

        let mut rows = Vec::new();
        enumerate_worktrees_with(root.path(), &mut |row| rows.push(row));
        let row = rows
            .iter()
            .find(|r| std::fs::canonicalize(&r.path).ok() == std::fs::canonicalize(&repo).ok())
            .expect("the canonical checkout is reported");
        assert_eq!(row.nm_bytes, 5012, "apparent size counts the store file");
        assert_eq!(
            row.attributable_bytes, 12,
            "the walk reports only the unshared bytes as reclaimable"
        );
    }

    #[test]
    fn reclaimable_footprint_falls_back_to_apparent_where_exclusivity_is_unknown() {
        assert_eq!(reclaimable_footprint(10, None, 20, None), 30);
        assert_eq!(reclaimable_footprint(10, Some(1), 20, None), 21);
        assert_eq!(reclaimable_footprint(10, Some(1), 20, Some(2)), 3);
    }

    // ── CRITICAL-2 regression: a wedged git must not publish "clean" ────────
    //
    // `is_dirty` is what coord's inviolable G1 gate keys on: `false` means
    // "safe to issue a Remove". Before this fix a killed, timed-out
    // `git status` folded into the same `None` as any other failure and
    // `unwrap_or(false)` published a confident "no uncommitted work".

    /// A worktree whose `git status` cannot answer publishes `is_dirty = true`
    /// — the value coord reads as `DeferReason::Dirty` (never act).
    ///
    /// The `.git` file points at an admin dir that does not exist, so real git
    /// fails: the same `Degraded` arm a killed, over-budget child takes.
    /// Against the pre-review `unwrap_or(false)` this assertion fails.
    #[test]
    fn an_unreadable_worktree_is_published_as_dirty() {
        let _amb = crate::test_env::isolated_ambient();
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join(".git"),
            "gitdir: /nonexistent/admin/dir/for/this/test\n",
        )
        .unwrap();

        let row = capture_worktree("qontinui-runner", dir.path());
        assert!(
            row.is_dirty,
            "a census row for a tree we could not read must publish is_dirty=true; \
             `false` is coord's green light to issue a Remove"
        );
    }

    /// The wire type is deliberately NOT widened: coord's ingest DTO declares
    /// `#[serde(default)] pub is_dirty: bool`, and `serde(default)` does not
    /// accept an explicit `null` — so the field must stay a bare boolean on the
    /// wire. This pins that (a future `Option<bool>` fails the assertion,
    /// forcing the coord-side change to be made first).
    #[test]
    fn is_dirty_stays_a_bare_bool_on_the_wire() {
        let mut r = row("qontinui-runner", "D:/x/a", 1);
        r.is_dirty = true;
        let v = serde_json::to_value(&r).expect("serialize census row");
        assert_eq!(
            v.get("is_dirty"),
            Some(&serde_json::Value::Bool(true)),
            "coord deserializes is_dirty as a plain bool; null would fail the \
             whole census body"
        );
    }
}
