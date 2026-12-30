//! Runtime-independent diagnostic capture for a wedged runner.
//!
//! Plan `2026-08-30-runner-blocking-pool-exhaustion-and-wedge-diagnostics`,
//! Phase 4.
//!
//! **What this is for.** When the runner wedges, the process is alive, the HTTP
//! surface is dead, the thread count is climbing and there is no panic. The
//! 2026-08-30 incident was root-caused only by a multi-agent live-forensics
//! session that ran a manual thread census (`Get-CimInstance`) against a
//! process that was minutes from being restarted out from under the
//! investigation. This module automates that census so the *next* incident
//! arrives with its own evidence already on disk.
//!
//! **Three rules, all load-bearing, all inherited from
//! [`crate::health_monitor`]'s watchdog** (the module doc there explains why):
//!
//! 1. **Never `tracing`.** The tracing subscriber is a shared-fate path — a
//!    writer behind a lock, a bounded channel, a file handle, any of which can
//!    be held by a task the starved runtime will never schedule again. Every
//!    failure here is swallowed. There is not one `tracing` call in this file
//!    and there must never be one.
//! 2. **Never the async runtime.** The capture is driven from the
//!    `WedgeDetector`'s own dedicated OS thread. A `tokio` task would be parked
//!    by exactly the condition being reported.
//! 3. **Never WMI / `Get-CimInstance` / PowerShell.** WMI degradation is part
//!    of the failure being diagnosed; a diagnostic that depends on the broken
//!    subsystem is worthless precisely when it is needed. The thread census is
//!    a native kernel enumeration (`NtQuerySystemInformation` on Windows,
//!    `/proc/self/task` on Linux) and the child census is `sysinfo`, which is
//!    itself native on every platform.
//!
//! **And one more that is easy to get wrong: the capture must be BOUNDED.** It
//! runs on the one thread whose entire job is to keep ticking through a fully
//! parked runtime. A native enumeration with no timeout would risk wedging the
//! detector itself. [`crate::off_runtime::deadline`] is an *async* future and
//! is therefore unusable here, so this module implements the synchronous
//! equivalent: each capture step runs on a long-lived worker thread and is
//! awaited with `recv_timeout`. On expiry the field records `"timed_out"` and
//! the caller continues.
//!
//! Note the thread-leak trap [`crate::health_monitor`] documents for
//! `LivezProber` and which [`BoundedCapturer`] copies verbatim: **one** worker
//! thread for the process, never one per capture. A capture every ~5 minutes
//! through a multi-hour wedge would otherwise leave a pile of stuck threads
//! behind — a thread leak triggered by the very condition being reported.

use serde::Serialize;
use std::cell::Cell;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, AtomicUsize, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError, SyncSender, TryRecvError};
use std::sync::{Mutex, OnceLock};
use std::time::Duration;

// ─────────────────────────────────────────────────────────────────────────────
// Tracked blocking-body counter
// ─────────────────────────────────────────────────────────────────────────────

/// Distinct spawning-thread names given their own counter, plus one overflow
/// lane. Small on purpose: the lanes are a fixed array of atomics read by the
/// watchdog thread without a lock, and this process has a handful of runtimes,
/// not a handful of hundreds.
pub const MAX_BLOCKING_LANES: usize = 24;

/// Index of the catch-all lane. Everything past [`MAX_BLOCKING_LANES`] distinct
/// thread names lands here rather than being dropped, so the total stays honest
/// even when the breakdown cannot.
const OVERFLOW_LANE: usize = MAX_BLOCKING_LANES;

const TOTAL_LANES: usize = MAX_BLOCKING_LANES + 1;

/// Key reported for the overflow lane.
pub const OVERFLOW_LANE_NAME: &str = "<other-threads>";

/// Key reported for a thread with no name.
pub const UNNAMED_LANE_NAME: &str = "<unnamed-thread>";

/// The lane counters, the lane names and the allocation lock, as ONE addressable
/// thing.
///
/// **Why this is a struct and not three bare statics.** A lane is a fixed,
/// first-come, and *never released* resource (the names are `OnceLock`s), so any
/// assertion on a lane NAME is really an assertion that a lane was still free
/// when it ran — a property of the whole binary's population, not of the code
/// under test. Under `cargo test` the names that register lanes are the TEST
/// names, so merely ADDING a test anywhere in this binary could exhaust the
/// [`MAX_BLOCKING_LANES`] lanes and turn the lane tests below red with everything
/// charged to `<other-threads>` — on threading the new test never touched. That
/// is not hypothetical: it reddened qontinui/qontinui-runner#1447, whose only
/// relevant act was adding tests to `plan_workunit_adapter/trigger.rs`, and held
/// #1448 and #1475 behind it.
///
/// Giving the table an identity lets a test own a PRIVATE one, which no test
/// population can saturate. Production is unchanged: it charges every body to the
/// single [`LANES`] instance, through the same code paths as before.
struct LaneTable {
    /// In-flight tracked bodies, **one counter per spawning-thread name**.
    ///
    /// A single process-global counter would be a category error, and the record
    /// it fed was one: this process runs several INDEPENDENT tokio runtimes, each
    /// with its own blocking pool and its own `max_blocking_threads` ceiling.
    /// Verified in this crate, not assumed — the app's Tauri runtime (which
    /// `main.rs` `install_app_runtime` now BUILDS and installs through
    /// `tauri::async_runtime::set`, pinned and named `app-rt`; before that
    /// change nothing called `set` and Tauri built its own, unnamed and one
    /// worker per CPU), the dedicated multi-thread `fleet-pub-rt` built in
    /// `main.rs` for the tree publisher / census / reclaim callers, the
    /// dedicated multi-thread `djwt-rt` the device-JWT refresher runs on
    /// (`mcp::device_jwt_refresher::spawn_on_isolated_runtime`), the
    /// `fleet-hb-rt` current-thread runtime, and a further set of short-lived
    /// `new_current_thread` runtimes — `cognito-rt`, `pg-boot-rt`,
    /// `pg-stop-rt`, `online-learn-rt`, `envagent-rt`, `pair-rt`,
    /// `agentcmd-rt`, `skillfetch-rt`, `aisess-stop-rt`, `aisess-dereg-rt`,
    /// the CLI binaries. **Every one of those names is now set explicitly**,
    /// which is what makes the keys below discriminating: a lane still keyed
    /// on tokio's default means a runtime this repo did not build.
    ///
    /// That last sentence is a COMPLETENESS claim, so it is only as true as
    /// the enumeration above — and the enumeration is maintained by hand. The
    /// first draft of this doc made the claim while three shipped runtimes
    /// (`agent_skills::fetch_skills_blocking` and two in `mcp::ai_session`)
    /// were still unnamed, which would have had an operator confidently
    /// attributing first-party blocking bodies to a dependency. Re-derive it
    /// rather than trusting it:
    /// `grep -rn 'runtime::Builder::new_\(current_thread\|multi_thread\)' src-tauri/src`
    /// and check each shipped hit sets `.thread_name`.
    /// Summing their in-flight bodies into one number and printing it over ONE
    /// runtime's 512-slot ceiling produces readings that are not merely coarse
    /// but false in both directions: a genuinely saturated Tauri pool reads as
    /// `472/512` ("fine") once 40 bodies are charged to `fleet-pub-rt`, and two
    /// healthy pools at 300 and 250 read as `550/512`, an over-saturation that
    /// cannot happen.
    counts: [AtomicUsize; TOTAL_LANES],

    /// Lane name for each occupied index, published once and never changed.
    ///
    /// `OnceLock` so the READ side — which runs on the watchdog thread during a
    /// wedge — takes no lock at all. Registration is the only writer and happens
    /// at most once per thread.
    names: [OnceLock<String>; TOTAL_LANES],

    /// Serialises lane ALLOCATION only. Never taken on the read path, and never
    /// taken twice by the same thread — a thread resolves its lane once and
    /// caches the index.
    registration: Mutex<()>,
}

impl LaneTable {
    const fn new() -> Self {
        Self {
            counts: [const { AtomicUsize::new(0) }; TOTAL_LANES],
            names: [const { OnceLock::new() }; TOTAL_LANES],
            registration: Mutex::new(()),
        }
    }

    /// Find (or claim) the lane for `name`.
    ///
    /// Cold path: at most once per thread. The unlocked scan is the common case
    /// once the lanes have filled; the lock covers the claim so two threads
    /// racing on the same new name cannot take two lanes for it.
    fn register_lane(&self, name: &str) -> usize {
        for (i, slot) in self.names.iter().enumerate().take(MAX_BLOCKING_LANES) {
            match slot.get() {
                Some(n) if n == name => return i,
                Some(_) => continue,
                // Lanes fill in order under the lock, so the first empty one
                // means "not registered yet" — fall through to claim it.
                None => break,
            }
        }
        let _guard = self
            .registration
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        for (i, slot) in self.names.iter().enumerate().take(MAX_BLOCKING_LANES) {
            match slot.get() {
                Some(n) if n == name => return i,
                Some(_) => continue,
                None => {
                    let _ = slot.set(name.to_string());
                    return i;
                }
            }
        }
        OVERFLOW_LANE
    }

    /// The lane for an **explicitly passed** thread.
    ///
    /// The thread is a parameter rather than an ambient `thread::current()` read
    /// so a caller can say which identity it means instead of inheriting
    /// whatever the surrounding harness happened to name the running thread.
    fn lane_for_thread(&self, thread: &std::thread::Thread) -> usize {
        match thread.name() {
            Some(n) => self.register_lane(n),
            None => self.register_lane(UNNAMED_LANE_NAME),
        }
    }

    /// Tracked bodies executing right now, summed across every lane.
    fn in_flight(&self) -> usize {
        self.counts.iter().map(|c| c.load(Ordering::SeqCst)).sum()
    }

    /// Tracked bodies executing right now on every lane EXCEPT those named in
    /// `others` — the lanes known to belong to a different runtime's pool.
    ///
    /// Everything else is counted STRICT, the overflow lane and a lane whose
    /// name is not published yet included. A lane is the SPAWNING thread's name,
    /// so a body that a plain OS thread puts on the application runtime (through
    /// `block_on`, or an entered handle) is charged to that OS thread's name; it
    /// still occupies an application pool thread, and a reader subtracting this
    /// number from that pool would otherwise call the busy thread idle — served
    /// policy `verification-and-evidence` `unknown-must-not-render-as-a-default`.
    fn in_flight_excluding(&self, others: &[&str]) -> usize {
        let mut total = 0usize;
        for (i, slot) in self.names.iter().enumerate().take(MAX_BLOCKING_LANES) {
            let n = self.counts[i].load(Ordering::SeqCst);
            if n == 0 {
                continue;
            }
            match slot.get() {
                Some(name) if others.contains(&name.as_str()) => {}
                _ => total = total.saturating_add(n),
            }
        }
        total.saturating_add(self.counts[OVERFLOW_LANE].load(Ordering::SeqCst))
    }

    /// Tracked bodies executing right now, keyed by the thread that charged
    /// them. Empty lanes are omitted: a zero carries no information and every
    /// byte on this line is a byte a human reads during an incident.
    fn by_thread(&self) -> BTreeMap<String, usize> {
        let mut out = BTreeMap::new();
        for (i, slot) in self.names.iter().enumerate().take(MAX_BLOCKING_LANES) {
            let n = self.counts[i].load(Ordering::SeqCst);
            if n == 0 {
                continue;
            }
            match slot.get() {
                Some(name) => {
                    out.insert(name.clone(), n);
                }
                None => {
                    // A lane counted before its name was published cannot happen
                    // (registration sets the name before the index is returned),
                    // but losing the count would be worse than naming it vaguely.
                    *out.entry(OVERFLOW_LANE_NAME.to_string()).or_insert(0) += n;
                }
            }
        }
        let overflow = self.counts[OVERFLOW_LANE].load(Ordering::SeqCst);
        if overflow > 0 {
            *out.entry(OVERFLOW_LANE_NAME.to_string()).or_insert(0) += overflow;
        }
        out
    }

    /// Every lane name registered so far, in lane order.
    ///
    /// Test-only, and it exists for one job: the canary in
    /// `the_lane_assertions_run_against_the_table_they_are_given`. The only way
    /// to prove a fixture asserted against the table it was HANDED is to show
    /// that table recorded the fixture's own names.
    #[cfg(test)]
    fn registered_names(&self) -> Vec<String> {
        self.names
            .iter()
            .take(MAX_BLOCKING_LANES)
            .filter_map(|slot| slot.get().cloned())
            .collect()
    }
}

/// The process-global lane table — the one every production body is charged to.
static LANES: LaneTable = LaneTable::new();

thread_local! {
    /// This thread's lane index in [`LANES`], resolved on first use.
    ///
    /// The memo is deliberately global-only: it caches an answer *about one
    /// table*, so a call against any other table must resolve afresh rather than
    /// read a lane index that means nothing there.
    static MY_LANE: Cell<Option<usize>> = const { Cell::new(None) };
}

/// The calling thread's lane in [`LANES`], cached in a thread-local after the
/// first call.
///
/// Falls back to the overflow lane rather than panicking when the thread-local
/// is already destroyed (a body charged during thread teardown), because nothing
/// on this path may ever make a sick process sicker.
fn current_thread_lane() -> usize {
    MY_LANE
        .try_with(|cell| match cell.get() {
            Some(i) => i,
            None => {
                let i = LANES.lane_for_thread(&std::thread::current());
                cell.set(Some(i));
                i
            }
        })
        .unwrap_or(OVERFLOW_LANE)
}

/// Tokio's **documented default** `max_blocking_threads`, **per runtime**.
///
/// This is the default, NOT a measured value, and it is a PER-RUNTIME ceiling —
/// every runtime in the process gets its own pool of this size. Nothing in this
/// crate builds a *production* runtime with an explicit `max_blocking_threads`;
/// the only call sites are deliberately-tiny test fixtures, which is a claim
/// worth re-checking rather than trusting, and the way to re-check it is
/// `rg 'max_blocking_threads' src/` — never a count written down here, because a
/// count in a comment goes stale silently and an enumeration invites a reader to
/// trust it. If one is ever added to a runtime the app actually runs on, this
/// constant must be read from the same place instead of restated here.
pub const BLOCKING_POOL_DEFAULT_CAPACITY: usize = 512;

/// RAII counter for one in-flight tracked blocking body.
///
/// A guard rather than a manual decrement so a body that panics still gives its
/// slot back during unwind — a leaked count would make the figure climb
/// monotonically and report a wedge that is not there.
///
/// The failure mode is a call site that *takes* a slot and drops it on the same
/// line, counting nothing: the body then runs untracked and is invisible to
/// `tracked_blocking_bodies`, which is the gauge a wedge is diagnosed from.
///
/// `#[must_use]` is a PARTIAL defence against that, and the distinction matters:
///
/// - it fires on a bare discard (`BlockingSlot::enter();`) — which nobody
///   writes;
/// - it does **not** fire on `let _ = BlockingSlot::enter();`, because binding
///   to `_` is rustc's documented way to *silence* `unused_must_use`. That
///   spelling compiles with zero warnings and is exactly the shape a future
///   `spawn_blocking` body is most likely to reach for.
///
/// `clippy::let_underscore_must_use` would catch the second one, but it is a
/// `restriction`-group lint and the workspace `[workspace.lints.clippy]` policy keeps
/// `restriction` off; switching it on crate-wide would fire on the hundreds of
/// deliberate `let _ = tx.send(..)` / `let _ = f.write_all(..)` discards that
/// have nothing to do with this guard. So the real enforcement is the source
/// pin `no_call_site_discards_a_blocking_slot` in this module's tests, which
/// scans the whole `src/` tree for the discarding spellings. The attribute
/// stays for its documentation value and for the bare-discard case.
#[must_use = "a BlockingSlot counts its body only while it is HELD — bind it \
              (`let _slot = ...`), never `let _ = ...`, which drops it at once \
              and counts nothing"]
pub struct BlockingSlot {
    /// The table this slot was charged to, so `Drop` gives the count back to the
    /// same place it took it from.
    table: &'static LaneTable,
    lane: usize,
}

impl BlockingSlot {
    /// Take a slot, charged to the CALLING thread's lane. Held until dropped.
    ///
    /// Called directly (rather than through [`spawn_blocking_tracked`]) from
    /// bodies already inside a `tokio::task::spawn_blocking` closure. There the
    /// calling thread is a blocking-pool thread, which tokio names from the
    /// owning runtime's `thread_name` — so the lane still identifies the right
    /// runtime.
    pub fn enter() -> Self {
        Self::enter_lane(current_thread_lane())
    }

    /// Take a slot charged to an explicit lane of the global [`LANES`] table.
    ///
    /// [`spawn_blocking_tracked`] resolves the lane on the SPAWNING thread and
    /// carries it into the body: that thread is the one whose runtime's pool the
    /// body was handed to, and for a `new_current_thread` runtime (whose pool
    /// threads carry tokio's default name) it is the only place that identity is
    /// still visible.
    fn enter_lane(lane: usize) -> Self {
        Self::enter_lane_in(&LANES, lane)
    }

    /// Take a slot charged to an explicit lane of an explicit table.
    ///
    /// The table is a parameter for the reason [`LaneTable`]'s own doc gives: a
    /// test that asserts on lane names must be able to use a table the rest of
    /// the process cannot saturate.
    fn enter_lane_in(table: &'static LaneTable, lane: usize) -> Self {
        table.counts[lane].fetch_add(1, Ordering::SeqCst);
        Self { table, lane }
    }
}

impl Drop for BlockingSlot {
    fn drop(&mut self) {
        // `fetch_update` rather than `fetch_sub`: a saturating floor at 0 means
        // a hypothetical unbalanced drop can never wrap to `usize::MAX` and
        // publish a nonsense 18446744073709551615.
        let _ =
            self.table.counts[self.lane].fetch_update(Ordering::SeqCst, Ordering::SeqCst, |n| {
                Some(n.saturating_sub(1))
            });
    }
}

/// Drop-in replacement for [`tokio::task::spawn_blocking`] that counts the
/// body while it runs, charged to the spawning thread's lane.
///
/// Tokio exposes blocking-pool depth only through `RuntimeMetrics`, which needs
/// the `tokio_unstable` cfg — not enabled here, and (per the plan's Phase 5
/// non-goal for the shipped build) not something to enable for a metric. This
/// wrapper is the lightweight substitute. What it is NOT is a measurement of
/// pool occupancy: see [`TrackedBlockingBodies`] for exactly what the number it
/// feeds does and does not mean.
///
/// `#[track_caller]`, matching `tokio::task::spawn_blocking`'s own attribute.
/// Without it every one of this crate's several hundred call sites reports THIS
/// file's line in the "there is no reactor running" panic, erasing the single
/// datum that identifies the real site.
#[track_caller]
pub fn spawn_blocking_tracked<F, R>(f: F) -> tokio::task::JoinHandle<R>
where
    F: FnOnce() -> R + Send + 'static,
    R: Send + 'static,
{
    // A PURE DELEGATION, and that is load-bearing rather than tidiness. Every
    // line of logic lives in `spawn_blocking_tracked_in`, which the lane tests
    // exercise against a private table — so the code the runner actually calls is
    // the code those tests cover. While this wrapper carried its own
    // `tokio::task::spawn_blocking` body, that body was covered by NOTHING: an
    // independent review proved it by mutation, re-introducing the original
    // defect here and watching the whole module stay green.
    // `the_public_spawn_wrapper_only_delegates` pins the shape so it cannot drift
    // back, and it pins it population-independently, which no runtime assertion
    // against the global table can do.
    spawn_blocking_tracked_in(&LANES, f)
}

/// [`spawn_blocking_tracked`] against an explicit table: resolve the lane on the
/// SPAWNING thread, then charge the body to it.
///
/// Module-private on purpose — this crate's several hundred call sites must not
/// be able to choose a table. The parameter exists so the lane tests can cover
/// THIS function, the one that does the work, against a table the rest of the
/// test binary cannot saturate. See [`LaneTable`].
///
/// `#[track_caller]` on every frame between the public wrapper and tokio's own
/// `#[track_caller]` spawn, or the "there is no reactor running" panic is blamed
/// on this file instead of the real call site — which is the single datum that
/// identifies it. The `spawn_blocking_tracked_blames_its_caller_not_this_module`
/// test below is what proves the chain actually holds.
#[track_caller]
fn spawn_blocking_tracked_in<F, R>(table: &'static LaneTable, f: F) -> tokio::task::JoinHandle<R>
where
    F: FnOnce() -> R + Send + 'static,
    R: Send + 'static,
{
    // Resolved HERE, on the caller's thread — not inside the closure, which runs
    // on a pool thread whose name is tokio's default for every
    // `new_current_thread` runtime in the process and would merge them all into
    // one indistinguishable bucket.
    let lane = lane_for_current_thread_in(table);
    tokio::task::spawn_blocking(move || {
        let _slot = BlockingSlot::enter_lane_in(table, lane);
        f()
    })
}

/// Drop-in replacement for [`tokio::task::block_in_place`] that counts the
/// blocked worker while it blocks, charged to the calling thread's lane.
///
/// `block_in_place` parks the calling runtime worker inside a blocking call and
/// hands its core to a replacement thread drawn from the blocking pool, so every
/// concurrent call adds one runtime-named thread that is doing blocking work.
/// Untracked, that thread is indistinguishable from an idle pool thread to
/// `resource_guard::graded_thread_reading`, which would grade it out as idle.
/// Holding a [`BlockingSlot`] for the duration keeps it counted. Plan
/// `2026-09-22-runner-untracked-blocking-bodies-are-invisible-to-the-idle-pool-
/// grading`, Phase 2.
///
/// A caller already inside a tracked body holds two slots for one thread while
/// this runs. That only over-counts load, which is the strict direction.
///
/// Same panics as `block_in_place` (a `current_thread` runtime, or no runtime),
/// and `#[track_caller]` for the same reason as [`spawn_blocking_tracked`].
#[track_caller]
pub fn block_in_place_tracked<F, R>(f: F) -> R
where
    F: FnOnce() -> R,
{
    let _slot = BlockingSlot::enter();
    tokio::task::block_in_place(f)
}

/// The calling thread's lane in `table`.
///
/// [`current_thread_lane`]'s memo caches an answer about ONE table, so it may be
/// used only for the global one; identity decides that, not equality — `ptr::eq`
/// on a `&'static`. Keeping the memo matters: dropping it would trade one `Cell`
/// read for up to [`MAX_BLOCKING_LANES`] string comparisons on every one of this
/// crate's several hundred call sites, in a process that by the time anyone reads
/// these counters is often already sick. The memo is also what supplies the
/// thread-teardown fallback to the overflow lane instead of a panic.
fn lane_for_current_thread_in(table: &'static LaneTable) -> usize {
    if std::ptr::eq(table, &LANES) {
        current_thread_lane()
    } else {
        table.lane_for_thread(&std::thread::current())
    }
}

/// Tracked bodies executing right now, summed across every lane. Never blocks;
/// a handful of atomic loads.
///
/// A **lower bound** on blocking-pool pressure, not a measurement of it — see
/// [`TrackedBlockingBodies`].
pub fn tracked_blocking_in_flight() -> usize {
    LANES.in_flight()
}

/// Tracked bodies executing right now, keyed by the thread that charged them.
///
/// Empty lanes are omitted: a zero carries no information and every byte on this
/// line is a byte a human reads during an incident.
pub fn tracked_blocking_by_thread() -> BTreeMap<String, usize> {
    LANES.by_thread()
}

/// The thread names of every runtime this process builds that is NOT the
/// application runtime. A body charged to one of these lanes was spawned from
/// that runtime's own thread and runs on that runtime's own pool.
///
/// Held to the names the tree builds runtimes with by
/// `the_other_runtime_lanes_are_the_named_runtimes_minus_the_app_runtime`. A
/// name missing here errs strict: its bodies count as application load.
pub const OTHER_RUNTIME_LANES: &[&str] = &[
    "agentcmd-rt",
    "aisess-dereg-rt",
    "aisess-stop-rt",
    "cognito-rt",
    "djwt-rt",
    "envagent-rt",
    "fleet-hb-rt",
    "fleet-pub-rt",
    "mcp-api-rt",
    "online-learn-rt",
    "pair-rt",
    "pg-boot-rt",
    "pg-stop-rt",
    "skillfetch-rt",
];

/// Tracked bodies executing right now that may occupy the APPLICATION runtime's
/// blocking pool: every lane except [`OTHER_RUNTIME_LANES`].
///
/// This is the in-flight figure a reader must use when it subtracts from the
/// application runtime's thread census: [`tracked_blocking_in_flight`] sums
/// every lane, so a body tracked on `mcp-api-rt` would otherwise make an idle
/// `app-rt` thread read as load. Plan `2026-09-22-runner-untracked-blocking-
/// bodies-are-invisible-to-the-idle-pool-grading`, Phase 2.
pub fn tracked_blocking_in_flight_for_app_runtime() -> usize {
    LANES.in_flight_excluding(OTHER_RUNTIME_LANES)
}

/// The PER-RUNTIME blocking-pool slot ceiling. See
/// [`BLOCKING_POOL_DEFAULT_CAPACITY`] — and note that it is not a ceiling on
/// [`tracked_blocking_in_flight`], which sums across runtimes.
pub fn per_runtime_blocking_pool_capacity() -> usize {
    BLOCKING_POOL_DEFAULT_CAPACITY
}

// ─────────────────────────────────────────────────────────────────────────────
// The sampled record — a pure data structure, serialized by a pure function
// ─────────────────────────────────────────────────────────────────────────────

/// A field that may not have been obtainable.
///
/// Serialized untagged, so a successful capture is the value itself and a
/// failed one is a bare string (`"timed_out"`, `"unsupported_platform"`,
/// `"enumeration_failed"`, `"capture_thread_unavailable"`). One field shape,
/// two readings, and a reader can never mistake "we could not look" for "there
/// was nothing there" — the same absence-is-not-zero discipline the rest of the
/// fleet's evidence surfaces follow.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(untagged)]
pub enum Captured<T> {
    Value(T),
    Unavailable(&'static str),
}

impl<T> Captured<T> {
    /// The reason string, or `None` when the field actually holds a value.
    pub fn unavailable_reason(&self) -> Option<&'static str> {
        match self {
            Captured::Value(_) => None,
            Captured::Unavailable(r) => Some(r),
        }
    }
}

/// Per-thread wait-reason tally for THIS process.
///
/// `by_wait_reason` keys are the kernel's own `KWAIT_REASON` names on Windows
/// (`UserRequest`, `Executive`, `WrQueue`, …) and the `/proc` state letters
/// rendered long-hand on Linux (`Running`, `Sleeping`, `UninterruptibleDisk`,
/// …). Both come from a native enumeration, never WMI.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ThreadCensus {
    /// Plain total thread count, emitted alongside the tally so the headline
    /// number does not have to be summed out of the histogram.
    pub total: usize,
    pub by_wait_reason: BTreeMap<String, usize>,
}

/// OS thread id of the thread that owns the runner's main window — the native
/// UI thread. `0` = not identified yet (before the window exists, server mode,
/// a headless build, or a non-Windows platform).
///
/// Plan `2026-11-04-runner-wedge-detector-reads-a-boot-as-a-wedge-and-never-bound-is-silent`,
/// Phase 1. The anonymous [`ThreadCensus`] histogram cannot say what THE UI
/// thread is waiting on — the one diagnostics record of a `ui_thread_wedged`
/// escalation on file held only the histogram, with nothing to pick the main
/// thread out of it. Published by the bin's `ui_thread_probe` whenever it
/// caches the main window's handle; read by the [`CaptureStep::UiThread`] step.
static UI_THREAD_OS_ID: AtomicU32 = AtomicU32::new(0);

/// Record the native UI thread's OS thread id. `0` is ignored — it is the
/// "not identified" sentinel, and a failed lookup must not erase a good id.
pub fn set_ui_thread_os_id(tid: u32) {
    if tid != 0 {
        UI_THREAD_OS_ID.store(tid, Ordering::SeqCst);
    }
}

/// The native UI thread's OS thread id, or `None` when it is not identified.
pub fn ui_thread_os_id() -> Option<u32> {
    match UI_THREAD_OS_ID.load(Ordering::SeqCst) {
        0 => None,
        tid => Some(tid),
    }
}

/// The native UI thread's kernel scheduling state, read from the same native
/// enumeration as [`ThreadCensus`] but for ONE identified thread.
///
/// **What a `ui_thread_wedged` reader does with it.** `state` says whether the
/// thread is blocked (`Waiting`) or busy (`Running` / `Ready`); `wait_reason`
/// says on what kind of wait (`UserRequest` is an ordinary wait on a handle,
/// `WrLpcReply` / `WrAlertByThreadId` a synchronous call into another process
/// or thread). The CPU times and `context_switches` are cumulative, so two
/// records of one incident (escalate, re-escalate) tell a thread that is
/// spinning (times climb) from one parked on a single wait (nothing moves).
///
/// **No stack, deliberately.** A user-mode stack of another thread needs
/// `SuspendThread` on the UI thread plus `StackWalk64` and symbol loading.
/// Suspending the thread the detector is reporting on, from the detector, is
/// exactly the shared-fate move this module's rules forbid, and symbol loading
/// is neither bounded nor cheap. A live dump of a reproduced freeze is the tool
/// for the stack; this record says when and where to take it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct UiThreadState {
    pub os_thread_id: u32,
    /// `KTHREAD_STATE` name — see [`thread_state_name`].
    pub state: &'static str,
    /// `KWAIT_REASON` name — see [`wait_reason_name`]. Meaningful only when
    /// `state` is `Waiting`.
    pub wait_reason: &'static str,
    /// Cumulative user-mode CPU time, milliseconds.
    pub user_time_ms: u64,
    /// Cumulative kernel-mode CPU time, milliseconds.
    pub kernel_time_ms: u64,
    /// Cumulative context switches.
    pub context_switches: u32,
}

/// Per-thread NAME tally for THIS process — the sibling of [`ThreadCensus`]
/// that answers "what are these threads?" rather than "what are they waiting
/// on?" (plan `2026-09-21-runner-blocking-pool-ratchets-to-peak-because-
/// transcript-tails-rotate-every-idle-thread`, Phase 0).
///
/// The names are the OS-level thread descriptions (`GetThreadDescription` on
/// Windows, `/proc/self/task/*/comm` on Linux), which is where `std::thread::
/// Builder::name` and tokio's `thread_name` both land. tokio's default worker
/// name `tokio-rt-worker` is what the Tauri application runtime's scheduler
/// workers AND its blocking pool carry until they are renamed, so a row for it
/// counts both — the consumer subtracts the scheduler width itself.
///
/// `by_name` is PREFIX-COLLAPSED and capped at [`MAX_THREAD_NAME_ROWS`] rows
/// (see [`collapse_thread_names`]): a per-terminal `terminal-reader-3f2a` is one
/// row, `terminal-reader-*`, and never one row per session.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ThreadNameCensus {
    /// Every thread the enumeration saw, named or not, before the cap.
    pub total: usize,
    /// Top rows by count, then by name — capped, so the sum is ≤ `total`.
    pub by_name: Vec<ThreadNameCount>,
    /// Threads belonging to a PER-SESSION family ([`SESSION_THREAD_FAMILIES`]),
    /// tallied over the RAW names before any collapsing or truncation.
    ///
    /// **Read this, never `by_name`, to attribute threads to sessions.**
    /// `by_name` is a human-facing projection: capped at
    /// [`MAX_THREAD_NAME_ROWS`] rows and prefix-collapsed, so a family can fall
    /// off it entirely, and before the UUID-suffix rule in
    /// [`collapse_thread_name`] every Windows terminal thread was its own row
    /// and did exactly that. A count derived from a truncated projection is a
    /// count of whatever happened to survive the cut. This field is the
    /// uncapped tally `resource_guard` subtracts from the graded reading to
    /// estimate the runner's at-rest thread floor (plan
    /// `2026-10-01-runner-thread-ceilings-ignore-the-machine-and-the-guard-
    /// dialog-says-low-memory`, Phase 1).
    ///
    /// A `0` here is a READING of this walk, not a verdict about the sessions:
    /// whether zero session threads alongside N live terminals is plausible is
    /// the consumer's question, because only the consumer holds the session
    /// count (`resource_guard::session_thread_attribution` treats that shape as
    /// a mis-read, i.e. UNKNOWN).
    pub session_threads: usize,
    /// The subset of [`Self::session_threads`] in a holder-backed pane's
    /// families ([`HOLDER_SESSION_THREAD_FAMILIES`]) — two per holder-backed
    /// terminal. Kept apart so `resource_guard` can size the per-session
    /// multiplier from the HOLDER count alone: a leak in the in-process
    /// `terminal-*` families then cannot loosen that multiplier at all.
    pub holder_session_threads: usize,
    /// When the walk ran. Wall-clock, because the consumer is a `/health`
    /// reader comparing it against its own clock.
    pub sampled_at: std::time::SystemTime,
}

/// One row of [`ThreadNameCensus::by_name`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ThreadNameCount {
    pub name: String,
    pub count: usize,
}

/// How many rows [`ThreadNameCensus::by_name`] keeps. Twelve covers every
/// named family measured on the operator box (`tokio-rt-worker`, `notify-rs
/// windows loop`, the two terminal families, the per-runtime singletons) with
/// room to spare, and a `/health` object is read by humans.
pub const MAX_THREAD_NAME_ROWS: usize = 12;

/// The bucket a thread with no description lands in.
pub const UNNAMED_THREAD: &str = "<unnamed>";

/// The thread-name prefixes of the PER-SESSION families every live terminal
/// holds for its whole life, whatever its pane I/O: `terminal/session.rs` names
/// them `terminal-reader-<id>` and `terminal-waiter-<id>`, the id a
/// `uuid::Uuid::new_v4()` from `terminal/manager.rs`.
pub const IN_PROCESS_SESSION_THREAD_FAMILIES: &[&str] = &["terminal-reader", "terminal-waiter"];

/// The thread-name prefixes of the per-session families a HOLDER-BACKED pane
/// adds in the runner process: `terminal/daemon_pane_io.rs` spawns
/// `pty-holder-ctl-<key>` and `pty-holder-pump-<key>` for every pane whose PTY
/// lives in a `pty-holder` process. They live for as long as the pane is
/// attached, so a holder-backed terminal holds FOUR runner threads, not two.
///
/// Leaving them out made them look like non-session load: measured
/// 2026-11-04 on nawa (128 cores, 503 GiB), 234 holder panes put 468 of these
/// threads into the at-rest baseline (622, capped to 512). The pool arm then
/// had 105 threads of headroom over a floor that grew 2 threads with every new
/// session, and every gate continuation deferred at
/// `thread_pressure:warn:1099_over_1085` while the kernel, cgroup and memory
/// were nowhere near a limit. The holder server's OWN threads (`pty-holder-pump`
/// in `crates/pty-holder/src/server.rs` and the rest) run in the holder
/// process and never appear in this census.
pub const HOLDER_SESSION_THREAD_FAMILIES: &[&str] = &["pty-holder-ctl", "pty-holder-pump"];

/// Every PER-SESSION family: [`IN_PROCESS_SESSION_THREAD_FAMILIES`] followed by
/// [`HOLDER_SESSION_THREAD_FAMILIES`]. A test pins that this list is exactly
/// that union.
///
/// These and nothing else, deliberately. `pipe-drain` is one
/// TRANSIENT thread per piped child process and `transcript-scan` is a
/// dispatcher singleton — neither scales with the number of terminals.
/// Counting them as session load would inflate the measured threads-per-session
/// and the live session-thread tally, and both of those RAISE
/// `resource_guard`'s scaled ceiling: misattribution here loosens the guard.
/// They stay in the non-session remainder, which `resource_guard`'s
/// blocking-pool headroom arm covers.
///
/// Matched with `starts_with` over the raw names, which holds on both
/// platforms: on Linux `comm`'s 15-byte truncation yields exactly
/// `terminal-reader` / `terminal-waiter` / `pty-holder-ctl-` / `pty-holder-pump`,
/// and on Windows the full `terminal-reader-<uuid>` description survives.
pub const SESSION_THREAD_FAMILIES: &[&str] = &[
    "terminal-reader",
    "terminal-waiter",
    "pty-holder-ctl",
    "pty-holder-pump",
];

/// One direct child process.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ChildProcess {
    pub pid: u32,
    pub name: String,
    /// Seconds since the child started.
    pub elapsed_secs: u64,
    /// Percent of ONE core, measured over
    /// [`CPU_SAMPLE_INTERVAL`] — so >100 is possible for a multi-threaded child.
    ///
    /// This is a real sample, not a single-refresh artefact. `sysinfo`'s
    /// `cpu_usage()` is a time DIFF and needs the process refreshed twice: on
    /// Linux one refresh returns exactly `0.0` for every process
    /// (`unix/linux/process.rs` short-circuits while `old_utime == old_stime ==
    /// 0`), and on Windows it diffs against zeroed counters and yields
    /// process-lifetime CPU over system-uptime CPU — a child pinning a core for
    /// ten seconds on a box up for five days reads as ~0.0. Both are the same
    /// defect: the field could not distinguish a spinning child from an idle
    /// one, which is the ONLY question a wedge record wants it for.
    /// `collect_children` therefore refreshes each child's CPU twice.
    ///
    /// The exceptions are a child that is gone by the second refresh and one
    /// that started after the first: neither has two readings to compare. The
    /// first is still counted, at `0.0` on Linux and at the first refresh's
    /// lifetime-over-uptime ratio on Windows. The second is counted at `0.0` on
    /// Linux and is missing on Windows, so a brand-new child's `0.0` does not
    /// mean idle.
    pub cpu_percent: f32,
}

/// Census of the process's DIRECT children.
///
/// Capped on purpose. 324 direct children were observed live during the
/// 2026-08-30 incident; a record that inlined all of them would be a single
/// unreadable line, so the full population survives as `total` plus a
/// name-frequency tally, and only the oldest few are listed individually.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ChildCensus {
    pub total: usize,
    /// Name → count, truncated to [`MAX_CHILD_NAMES`] most frequent.
    pub by_name: BTreeMap<String, usize>,
    /// The [`MAX_CHILDREN_LISTED`] longest-lived children. Oldest first —
    /// a leaked child is old, and age is what distinguishes it from the churn.
    pub oldest: Vec<ChildProcess>,
}

/// The prose the record carries about its own headline number.
///
/// On the wire, in the record, on every line — not only in this source file.
/// The file is an append-only evidence sink read during an incident, often by
/// someone who has never opened this module; the one thing it must not do is let
/// a low number be read as "the pool is healthy".
pub const TRACKED_BLOCKING_WHAT: &str = "lower bound. Counts only bodies routed \
    through spawn_blocking_tracked/BlockingSlot, summed across EVERY tokio runtime \
    in this process (each has its own pool and its own capacity, so the total is \
    NOT comparable to any single capacity). Untracked consumers take real slots \
    and are invisible here, so a low number is never evidence of a healthy pool.";

/// Blocking-pool consumers this counter cannot see, named on the wire.
///
/// Not decoration. `tokio::fs::*` has 85 call sites across 15 files in this
/// crate and every one of them occupies a real blocking-pool slot; so does
/// `tokio::process`'s stdio and child reaping. A pool exhausted by `tokio::fs`
/// against a hung network drive would report a LOW tracked figure — the failure
/// direction that hides the wedge. The reader is told this in the record rather
/// than being left to infer it.
pub const UNTRACKED_POOL_CONSUMERS: &[&str] = &[
    "tokio::fs::*",
    "tokio::process (stdio + child reaping)",
    "any spawn_blocking not routed through this module",
];

/// Tracked blocking bodies in flight at the moment of the escalation.
///
/// **What this is.** A lower bound on how many blocking-pool slots this process
/// is holding, broken down by the thread that charged each body.
///
/// **What it is emphatically not.** It is not blocking-pool occupancy, for two
/// independent reasons, and the field names say so because the previous shape —
/// `{"in_flight": N, "capacity": 512}` — said the opposite:
///
/// 1. **It spans runtimes.** The process runs several independent tokio
///    runtimes; `512` is ONE runtime's ceiling. Summing across pools and
///    printing the sum over one ceiling yields readings that are false in both
///    directions (see [`LaneTable`]). Hence `by_spawning_thread`, and a
///    capacity field named for what it actually is.
/// 2. **It is a lower bound.** Only bodies routed through this module are
///    counted; see [`UNTRACKED_POOL_CONSUMERS`].
///
/// So the record can prove PRESSURE (a lane at or near 512 is real saturation)
/// and can never prove HEALTH. That asymmetry is the whole point, and it is
/// stated on the wire in [`TRACKED_BLOCKING_WHAT`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct TrackedBlockingBodies {
    /// [`TRACKED_BLOCKING_WHAT`] — the record explaining itself.
    pub what: &'static str,
    /// Sum of every lane. Explicitly named `all_runtimes` so it cannot be read
    /// as one pool's occupancy.
    pub tracked_in_flight_all_runtimes: usize,
    /// Tracked bodies keyed by the name of the thread that charged them — the
    /// closest available proxy for "which runtime's pool this went to", since
    /// tokio publishes no stable runtime identity without `tokio_unstable`.
    /// Tokio names a runtime's worker AND blocking threads from the same
    /// `thread_name`, so `fleet-pub-rt` is the dedicated publisher runtime and
    /// `tokio-rt-worker` — tokio 1.50's default, NOT the `tokio-runtime-worker`
    /// this doc named before it was measured — is a runtime that did not set
    /// one. Since every runtime this crate builds now sets a name, a
    /// `tokio-rt-worker` lane is a DEPENDENCY's runtime — as strong as the
    /// hand-maintained enumeration on [`LaneTable`], which says how to
    /// re-derive it rather than asking to be believed. Threads with
    /// no name appear as `<unnamed-thread>`; past [`MAX_BLOCKING_LANES`]
    /// distinct names the rest aggregate into `<other-threads>` rather than
    /// being lost.
    pub by_spawning_thread: BTreeMap<String, usize>,
    /// Tokio's default `max_blocking_threads` — **per runtime**. Each lane above
    /// is compared against THIS; the total is not.
    pub per_runtime_pool_capacity_default: usize,
    /// [`UNTRACKED_POOL_CONSUMERS`].
    pub untracked_pool_consumers: &'static [&'static str],
}

impl TrackedBlockingBodies {
    /// Read the live counters. A handful of atomic loads and one small map
    /// build — cannot block, so it needs no deadline of its own.
    pub fn sample() -> Self {
        let by_spawning_thread = tracked_blocking_by_thread();
        Self {
            what: TRACKED_BLOCKING_WHAT,
            // Summed from the same lanes the breakdown was built from, so the
            // total and the map can never disagree with each other.
            tracked_in_flight_all_runtimes: by_spawning_thread.values().sum(),
            by_spawning_thread,
            per_runtime_pool_capacity_default: per_runtime_blocking_pool_capacity(),
            untracked_pool_consumers: UNTRACKED_POOL_CONSUMERS,
        }
    }
}

/// One line of `wedge-diagnostics.jsonl`.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct WedgeDiagnosticRecord {
    /// RFC3339, wall clock. For a human reading the file next to other logs —
    /// never for elapsed arithmetic (see `unresponsive_for_secs`).
    pub ts: String,
    pub pid: u32,
    /// `"escalate"`, `"re-escalate"`, or `"never-answered"` (the backend
    /// rung's one-shot report of a `/livez` that has not answered since process
    /// start) — the escalation that triggered this capture.
    pub event: &'static str,
    pub consecutive_failures: u32,
    /// Phase 3's REAL elapsed since the first failed probe of this incident,
    /// measured on a monotonic clock. Not `failures × nominal interval`.
    pub unresponsive_for_secs: u64,
    pub unresponsive_for_ms: u64,
    pub tracked_blocking_bodies: TrackedBlockingBodies,
    pub threads: Captured<ThreadCensus>,
    /// The native UI thread, named separately from the anonymous `threads`
    /// histogram. `"ui_thread_not_identified"` when no main window has been
    /// cached (server mode, before the window exists), `"ui_thread_not_found"`
    /// when the identified thread is not among this process's threads.
    pub ui_thread: Captured<UiThreadState>,
    pub children: Captured<ChildCensus>,
    /// `<collapsed thread name>[ [worker]]` × wait reason, written only by the
    /// runtime-lag probe's `runtime_starved` capture (plan
    /// `2026-10-19-runner-ui-wedge-signal-fires-when-the-app-runtime-is-starved-by-process-spawns`,
    /// Phase 0 item 2): "`app-rt [worker]`: 16 in `WrPushLock`" names a
    /// convoy without WPR. Absent from every other record, and absent (not
    /// empty) when the per-thread walk could not be made.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub threads_by_name_and_wait: Option<BTreeMap<String, BTreeMap<String, usize>>>,
    /// The runtime whose starvation episode triggered a `runtime_starved`
    /// capture (e.g. `"app-rt"`). Written only by that capture; absent from
    /// every other record.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub runtime: Option<&'static str>,
    /// The Tauri command that was running (`command_lane`). Absent when none
    /// was.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub running_command: Option<crate::command_lane::RunningCommand>,
    /// Which detector asked for this record: the token it writes into
    /// `wedge-incidents.log`, or `"runtime_lag"`. Several can be at work at
    /// once, and only records of one of them describe one incident.
    pub detector: &'static str,
}

/// Serialize one record as a single JSONL line (trailing `\n` included).
///
/// Pure: a function of the record alone, no clock and no threads, which is what
/// makes the wire shape testable. Cannot fail — a serialization error (there is
/// no reachable one, but the process is by assumption sick) degrades to a
/// minimal hand-built line rather than losing the record or panicking.
pub fn render_record(record: &WedgeDiagnosticRecord) -> String {
    match serde_json::to_string(record) {
        Ok(s) => {
            let mut s = s;
            s.push('\n');
            s
        }
        Err(_) => format!(
            "{{\"ts\":\"{}\",\"pid\":{},\"event\":\"{}\",\"consecutive_failures\":{},\
             \"unresponsive_for_secs\":{},\"render\":\"serialization_failed\"}}\n",
            record.ts.replace('"', "'"),
            record.pid,
            record.event,
            record.consecutive_failures,
            record.unresponsive_for_secs
        ),
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// File naming, rolling and retention — pure policy, testable off a fake listing
// ─────────────────────────────────────────────────────────────────────────────

/// Basename prefix of the diagnostics sink.
///
/// Daily-rolled as `wedge-diagnostics.jsonl.<YYYY-MM-DD>`, deliberately the
/// same shape as the runner's own `qontinui-runner.log.<date>` sink so
/// `crate::paths::resolve_newest_rolling_file` and every existing log consumer
/// can find it without a second convention.
pub const DIAGNOSTICS_PREFIX: &str = "wedge-diagnostics.jsonl";

/// Daily files retained, matching `logging.rs`'s `max_log_files(14)` — a
/// fortnight of history, which covers any post-mortem, and a hard cap on disk.
pub const DIAGNOSTICS_MAX_FILES: usize = 14;

/// Individually-listed children per record.
pub const MAX_CHILDREN_LISTED: usize = 10;

/// Distinct child names kept in the frequency tally per record.
pub const MAX_CHILD_NAMES: usize = 12;

/// Gap between the two `sysinfo` refreshes the child census needs to produce a
/// CPU figure at all.
///
/// `sysinfo::MINIMUM_CPU_UPDATE_INTERVAL` is the crate's own documented floor —
/// sampling faster than it returns a meaningless diff — so it is read from
/// `sysinfo` rather than guessed at here. It is a fraction of the
/// [`CAPTURE_STEP_DEADLINE_SECS`] budget the child step runs under.
pub const CPU_SAMPLE_INTERVAL: Duration = sysinfo::MINIMUM_CPU_UPDATE_INTERVAL;

/// Is `name` one of our rolled diagnostics files?
///
/// Matches `prefix` exactly and the `prefix.<date>` rotation form (`prefix.`
/// followed by a digit) — never arbitrary siblings like `prefix.bak`, so
/// retention can't delete something it did not write. Same predicate as
/// `crate::paths::resolve_newest_rolling_file`.
pub fn is_diagnostics_file(name: &str) -> bool {
    if name == DIAGNOSTICS_PREFIX {
        return true;
    }
    name.strip_prefix(&format!("{DIAGNOSTICS_PREFIX}."))
        .and_then(|suffix| suffix.chars().next())
        .is_some_and(|c| c.is_ascii_digit())
}

/// The diagnostics file for one UTC day.
pub fn diagnostics_file_name(day: &str) -> String {
    format!("{DIAGNOSTICS_PREFIX}.{day}")
}

/// Full path of the diagnostics file for one UTC day.
pub fn diagnostics_path(dir: &Path, day: &str) -> PathBuf {
    dir.join(diagnostics_file_name(day))
}

/// Retention policy, as a pure function of a directory listing.
///
/// Returns the names to delete: everything matching the sink prefix beyond the
/// newest `keep`. `YYYY-MM-DD` sorts lexicographically as it sorts
/// chronologically, so the newest-`keep` set needs no `stat` — which matters,
/// because the caller runs on the watchdog thread and every avoidable syscall
/// there is a syscall that cannot stall.
pub fn files_to_prune(names: &[String], keep: usize) -> Vec<String> {
    let mut ours: Vec<&String> = names
        .iter()
        .filter(|n| is_diagnostics_file(n.as_str()))
        .collect();
    ours.sort();
    if ours.len() <= keep {
        return Vec::new();
    }
    let cut = ours.len() - keep;
    ours[..cut].iter().map(|n| (*n).clone()).collect()
}

/// Keep only the `keep` most frequent entries of a tally (ties broken by name,
/// so the output is deterministic and diffable across records).
pub fn cap_tally(tally: BTreeMap<String, usize>, keep: usize) -> BTreeMap<String, usize> {
    if tally.len() <= keep {
        return tally;
    }
    let mut v: Vec<(String, usize)> = tally.into_iter().collect();
    v.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    v.truncate(keep);
    v.into_iter().collect()
}

// ─────────────────────────────────────────────────────────────────────────────
// Wait-reason naming — platform-independent, so it compiles and is tested
// everywhere even though only Windows produces these codes
// ─────────────────────────────────────────────────────────────────────────────

/// Name of a kernel `KTHREAD_STATE` value
/// (`SYSTEM_THREAD_INFORMATION.ThreadState`).
pub fn thread_state_name(code: u32) -> &'static str {
    match code {
        0 => "Initialized",
        1 => "Ready",
        2 => "Running",
        3 => "Standby",
        4 => "Terminated",
        5 => "Waiting",
        6 => "Transition",
        7 => "DeferredReady",
        8 => "GateWaitObsolete",
        9 => "WaitingForProcessInSwap",
        _ => "UnknownThreadState",
    }
}

/// Render a Windows `KWAIT_REASON` code as its kernel name.
///
/// These are the kernel's own names, not WMI's `Win32_Thread.ThreadWaitReason`
/// spellings — the two differ (WMI says `EventPairLow`, the kernel says
/// `WrEventPair`), and this module reads the kernel directly on purpose.
pub fn wait_reason_name(code: u32) -> &'static str {
    match code {
        0 => "Executive",
        1 => "FreePage",
        2 => "PageIn",
        3 => "PoolAllocation",
        4 => "DelayExecution",
        5 => "Suspended",
        6 => "UserRequest",
        7 => "WrExecutive",
        8 => "WrFreePage",
        9 => "WrPageIn",
        10 => "WrPoolAllocation",
        11 => "WrDelayExecution",
        12 => "WrSuspended",
        13 => "WrUserRequest",
        14 => "WrEventPair",
        15 => "WrQueue",
        16 => "WrLpcReceive",
        17 => "WrLpcReply",
        18 => "WrVirtualMemory",
        19 => "WrPageOut",
        20 => "WrRendezvous",
        21 => "WrKeyedEvent",
        22 => "WrTerminated",
        23 => "WrProcessInSwap",
        24 => "WrCpuRateControl",
        25 => "WrCalloutStack",
        26 => "WrKernel",
        27 => "WrResource",
        28 => "WrPushLock",
        29 => "WrMutex",
        30 => "WrQuantumEnd",
        31 => "WrDispatchInt",
        32 => "WrPreempted",
        33 => "WrYieldExecution",
        34 => "WrFastMutex",
        35 => "WrGuardedMutex",
        36 => "WrRundown",
        37 => "WrAlertByThreadId",
        38 => "WrDeferredPreempt",
        39 => "WrPhysicalFault",
        40 => "WrIoRing",
        41 => "WrMdlCache",
        42 => "WrRcu",
        43 => "MaximumWaitReason",
        _ => "UnknownWaitReason",
    }
}

/// Render a Linux `/proc/<pid>/stat` state letter long-hand.
///
/// The Linux analogue of a Windows wait reason: it is what a per-thread census
/// can actually say on this platform, and it is what makes the capture path
/// exercised and testable off Windows instead of dead code.
pub fn linux_state_name(state: char) -> &'static str {
    match state {
        'R' => "Running",
        'S' => "Sleeping",
        'D' => "UninterruptibleDisk",
        'Z' => "Zombie",
        'T' => "Stopped",
        't' => "TracingStop",
        'W' => "Paging",
        'X' | 'x' => "Dead",
        'K' => "WakeKill",
        'P' => "Parked",
        'I' => "Idle",
        _ => "UnknownState",
    }
}

/// Extract the state letter (field 3) from a `/proc/<pid>/stat` line.
///
/// Field 2 is `comm`, which is parenthesised and may itself contain spaces and
/// parentheses (`(tokio (weird) name)`), so the only correct parse splits at
/// the LAST `)` rather than tokenising from the left. Pure, and tested against
/// exactly that hostile case.
#[expect(
    clippy::string_slice,
    reason = "legacy str byte slice — migrate to str::get / char_indices / str_utils::truncate_str; plan 2026-09-14-runner-str-byte-slice-class-has-no-lint-gate"
)]
pub fn parse_proc_stat_state(stat: &str) -> Option<char> {
    let after_comm = &stat[stat.rfind(')')? + 1..];
    after_comm.split_whitespace().next()?.chars().next()
}

/// Extract the parent pid (field 4) from a `/proc/<pid>/stat` line.
#[expect(
    clippy::string_slice,
    reason = "legacy str byte slice — migrate to str::get / char_indices / str_utils::truncate_str; plan 2026-09-14-runner-str-byte-slice-class-has-no-lint-gate"
)]
pub fn parse_proc_stat_ppid(stat: &str) -> Option<u32> {
    let after_comm = &stat[stat.rfind(')')? + 1..];
    after_comm.split_whitespace().nth(1)?.parse().ok()
}

// ─────────────────────────────────────────────────────────────────────────────
// The native capture steps
// ─────────────────────────────────────────────────────────────────────────────

/// Which capture to run. One step per deadline.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CaptureStep {
    Threads,
    /// The identified native UI thread ([`ui_thread_os_id`]).
    UiThread,
    Children,
}

/// A capture step's answer. `None` means the platform (or the kernel call)
/// could not produce one — reported as `"unsupported_platform"` /
/// `"enumeration_failed"`, never as an empty census.
#[derive(Debug, Clone, PartialEq)]
pub enum StepOutput {
    Threads(Option<ThreadCensus>),
    /// `Err` carries the reason string for the record.
    UiThread(Result<UiThreadState, &'static str>),
    Children(Option<ChildCensus>),
}

impl StepOutput {
    fn matches(&self, step: CaptureStep) -> bool {
        matches!(
            (self, step),
            (StepOutput::Threads(_), CaptureStep::Threads)
                | (StepOutput::UiThread(_), CaptureStep::UiThread)
                | (StepOutput::Children(_), CaptureStep::Children)
        )
    }
}

/// Run one capture step natively. Called ONLY on the capture worker thread —
/// never inline on the watchdog thread, because neither enumeration is bounded
/// on its own.
pub fn run_capture_step(step: CaptureStep) -> StepOutput {
    match step {
        CaptureStep::Threads => StepOutput::Threads(capture_thread_census()),
        CaptureStep::UiThread => StepOutput::UiThread(capture_ui_thread_state()),
        CaptureStep::Children => StepOutput::Children(capture_child_census()),
    }
}

/// Per-thread wait-reason census for this process.
#[cfg(target_os = "linux")]
pub fn capture_thread_census() -> Option<ThreadCensus> {
    let entries = std::fs::read_dir("/proc/self/task").ok()?;
    let mut total = 0usize;
    let mut by_wait_reason: BTreeMap<String, usize> = BTreeMap::new();
    for entry in entries.flatten() {
        total += 1;
        let name = std::fs::read_to_string(entry.path().join("stat"))
            .ok()
            .and_then(|s| parse_proc_stat_state(&s))
            .map(linux_state_name)
            .unwrap_or("UnknownState");
        *by_wait_reason.entry(name.to_string()).or_insert(0) += 1;
    }
    if total == 0 {
        return None;
    }
    Some(ThreadCensus {
        total,
        by_wait_reason,
    })
}

#[cfg(target_os = "windows")]
pub fn capture_thread_census() -> Option<ThreadCensus> {
    windows_thread_census::census()
}

/// The identified native UI thread's scheduling state — see [`UiThreadState`].
#[cfg(target_os = "windows")]
pub fn capture_ui_thread_state() -> Result<UiThreadState, &'static str> {
    let tid = ui_thread_os_id().ok_or("ui_thread_not_identified")?;
    windows_thread_census::thread_state(tid)
}

/// No native UI thread is identified off Windows: the main-window handle the
/// id is derived from is a Win32 concept (`ui_thread_probe`).
#[cfg(not(target_os = "windows"))]
pub fn capture_ui_thread_state() -> Result<UiThreadState, &'static str> {
    Err("unsupported_platform")
}

#[cfg(not(any(target_os = "linux", target_os = "windows")))]
pub fn capture_thread_census() -> Option<ThreadCensus> {
    // macOS has no per-thread enumeration through `sysinfo` and no `/proc`.
    // Reporting `unsupported_platform` is the honest answer; inventing an empty
    // census would read as "no threads", which is the one thing it cannot mean.
    None
}

/// Per-thread NAME census for this process — see [`ThreadNameCensus`].
///
/// Same three arms as [`capture_thread_census`], same doctrine: UNKNOWN is
/// `None`, never an empty list. Cost on the operator box is a few
/// milliseconds for ~450 threads (one `OpenThread` + `GetThreadDescription`
/// pair per thread), so callers memoise it — `health_monitor::
/// thread_name_census_memoized` holds it for 30 s.
#[cfg(target_os = "linux")]
pub fn capture_thread_name_census() -> Option<ThreadNameCensus> {
    let entries = std::fs::read_dir("/proc/self/task").ok()?;
    let mut names: Vec<String> = Vec::new();
    for entry in entries.flatten() {
        // `comm` is the kernel's 15-byte thread name with a trailing newline;
        // an unreadable one (the thread exited mid-walk) is still a thread that
        // was counted, so it lands in the unnamed bucket rather than vanishing.
        let name = std::fs::read_to_string(entry.path().join("comm"))
            .map(|s| s.trim_end_matches('\n').to_string())
            .unwrap_or_default();
        names.push(name);
    }
    finish_thread_name_census(names)
}

#[cfg(target_os = "windows")]
pub fn capture_thread_name_census() -> Option<ThreadNameCensus> {
    finish_thread_name_census(windows_thread_census::names()?)
}

#[cfg(not(any(target_os = "linux", target_os = "windows")))]
pub fn capture_thread_name_census() -> Option<ThreadNameCensus> {
    None
}

/// The platform-independent tail of [`capture_thread_name_census`]: an empty
/// walk is a failed enumeration (a live process has at least the calling
/// thread), everything else is tallied, collapsed and stamped. PURE apart from
/// the timestamp.
///
/// The per-session tally is taken over the RAW names before
/// [`collapse_thread_names`] caps and folds them — see
/// [`ThreadNameCensus::session_threads`] for why the order matters. Public so
/// a consumer's tests can build a census from the exact name shapes each
/// platform produces (`terminal-reader` on Linux, `terminal-reader-<uuid>` on
/// Windows) rather than from a hand-written projection that could not catch a
/// collapsing bug.
pub fn finish_thread_name_census(names: Vec<String>) -> Option<ThreadNameCensus> {
    if names.is_empty() {
        return None;
    }
    let session_threads = names.iter().filter(|name| is_session_thread(name)).count();
    let holder_session_threads = names
        .iter()
        .filter(|name| in_families(name, HOLDER_SESSION_THREAD_FAMILIES))
        .count();
    Some(ThreadNameCensus {
        total: names.len(),
        by_name: collapse_thread_names(names.iter().map(String::as_str)),
        session_threads,
        holder_session_threads,
        sampled_at: std::time::SystemTime::now(),
    })
}

/// `true` when a raw thread name belongs to one of the
/// [`SESSION_THREAD_FAMILIES`].
fn is_session_thread(name: &str) -> bool {
    in_families(name, SESSION_THREAD_FAMILIES)
}

/// `true` when a raw thread name starts with one of `families`.
fn in_families(name: &str, families: &[&str]) -> bool {
    let name = name.trim();
    families.iter().any(|family| name.starts_with(family))
}

/// One thread of THIS process: OS thread id, its name, and its kernel wait
/// reason (Windows `KWAIT_REASON` name, Linux `/proc` state long form). The
/// input of [`tally_by_name_and_wait`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ThreadRow {
    pub tid: u64,
    pub name: String,
    pub wait: &'static str,
}

/// Every thread of this process with its name and wait reason. `None` = could
/// not enumerate (UNKNOWN), never an empty list.
#[cfg(target_os = "windows")]
pub fn capture_thread_rows() -> Option<Vec<ThreadRow>> {
    windows_thread_census::rows().filter(|rows| !rows.is_empty())
}

#[cfg(target_os = "linux")]
pub fn capture_thread_rows() -> Option<Vec<ThreadRow>> {
    let entries = std::fs::read_dir("/proc/self/task").ok()?;
    let mut rows = Vec::new();
    for entry in entries.flatten() {
        let Some(tid) = entry
            .file_name()
            .to_str()
            .and_then(|s| s.parse::<u64>().ok())
        else {
            continue;
        };
        let name = std::fs::read_to_string(entry.path().join("comm"))
            .map(|s| s.trim_end_matches('\n').to_string())
            .unwrap_or_default();
        let wait = std::fs::read_to_string(entry.path().join("stat"))
            .ok()
            .and_then(|s| parse_proc_stat_state(&s))
            .map(linux_state_name)
            .unwrap_or("UnknownState");
        rows.push(ThreadRow { tid, name, wait });
    }
    (!rows.is_empty()).then_some(rows)
}

#[cfg(not(any(target_os = "linux", target_os = "windows")))]
pub fn capture_thread_rows() -> Option<Vec<ThreadRow>> {
    None
}

/// Tally `rows` by `<collapsed name>[ [worker]]` × wait reason. A thread whose
/// id is in `worker_tids` is a tokio SCHEDULER worker (tokio fires
/// `on_thread_park` only from workers); every other thread sharing the name is
/// that runtime's blocking pool or an unrelated thread. Pure. Capped at
/// [`MAX_THREAD_NAME_ROWS`] names, keeping the largest.
///
/// The `[worker]` split is APPROXIMATE: `tokio::task::block_in_place` hands
/// the calling worker's core to a blocking-pool thread, which then runs as a
/// scheduler worker (and is noted on its first park) while the original
/// thread, still in the set, runs the blocking closure. A thread is removed
/// from the set only when it exits (`runtime_lag::forget_worker_thread`).
pub fn tally_by_name_and_wait(
    rows: &[ThreadRow],
    worker_tids: &std::collections::HashSet<u64>,
) -> BTreeMap<String, BTreeMap<String, usize>> {
    let mut out: BTreeMap<String, BTreeMap<String, usize>> = BTreeMap::new();
    for r in rows {
        let base = collapse_thread_name(&r.name);
        let key = if worker_tids.contains(&r.tid) {
            format!("{base} [worker]")
        } else {
            base
        };
        *out.entry(key)
            .or_default()
            .entry(r.wait.to_string())
            .or_insert(0) += 1;
    }
    if out.len() > MAX_THREAD_NAME_ROWS {
        let mut by_size: Vec<(String, usize)> = out
            .iter()
            .map(|(k, v)| (k.clone(), v.values().sum()))
            .collect();
        by_size.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(&b.0)));
        let keep: std::collections::HashSet<String> = by_size
            .into_iter()
            .take(MAX_THREAD_NAME_ROWS)
            .map(|(k, _)| k)
            .collect();
        out.retain(|k, _| keep.contains(k));
    }
    out
}

/// Collapse a list of thread names into the top [`MAX_THREAD_NAME_ROWS`] rows.
/// PURE.
///
/// A name whose LAST `-`-separated segment is an id — hex or decimal digits,
/// with at least one decimal digit so that `app-rt`, `mcp-api-rt` and a
/// hypothetical `foo-cafe` stay whole — is folded onto `<prefix>-*`:
/// `terminal-reader-3f2a` → `terminal-reader-*`, `terminal-waiter-17` →
/// `terminal-waiter-*`. `tokio-rt-worker`, `app-rt`, `mcp-api-rt` and
/// `notify-rs windows loop` are unchanged. An empty name is the
/// [`UNNAMED_THREAD`] bucket.
///
/// Rows are ordered by count descending, then name ascending, so the output is
/// deterministic for a given multiset of names.
pub fn collapse_thread_names<'a>(names: impl Iterator<Item = &'a str>) -> Vec<ThreadNameCount> {
    let mut tally: BTreeMap<String, usize> = BTreeMap::new();
    for name in names {
        *tally.entry(collapse_thread_name(name)).or_insert(0) += 1;
    }
    let mut rows: Vec<ThreadNameCount> = tally
        .into_iter()
        .map(|(name, count)| ThreadNameCount { name, count })
        .collect();
    rows.sort_by(|a, b| b.count.cmp(&a.count).then_with(|| a.name.cmp(&b.name)));
    rows.truncate(MAX_THREAD_NAME_ROWS);
    rows
}

/// One name's collapsed form — the per-element rule of [`collapse_thread_names`].
///
/// A trailing hyphenated UUID (`terminal-reader-3f2a1b4c-9d8e-4f00-a1b2-
/// 0123456789ab`) is folded onto `<prefix>-*` FIRST, before the single-segment
/// id rule. Without it the last-`-` split saw only the UUID's final group, kept
/// the other four in the "prefix", and so left every Windows terminal thread as
/// a row of its own — 164 terminals were 328 one-count rows, all of which then
/// fell off the [`MAX_THREAD_NAME_ROWS`] cap, and `/health`'s `byName` stopped
/// showing the families that were most of the process. (Linux never hit this
/// only because `comm` truncates the name to 15 bytes, which happens to cut
/// exactly at `terminal-reader`.)
fn collapse_thread_name(name: &str) -> String {
    let name = name.trim();
    if name.is_empty() {
        return UNNAMED_THREAD.to_string();
    }
    if let Some(prefix) = strip_uuid_suffix(name) {
        return format!("{prefix}-*");
    }
    match name.rsplit_once('-') {
        Some((prefix, suffix)) if !prefix.is_empty() && looks_like_thread_id(suffix) => {
            format!("{prefix}-*")
        }
        _ => name.to_string(),
    }
}

/// The prefix before a trailing `-<hyphenated uuid>`, or `None` when the name
/// does not end in one. The UUID must be the canonical 8-4-4-4-12 hex form
/// (the `uuid::Uuid` `Display` shape `terminal/manager.rs` produces) and the
/// prefix must be non-empty, so a bare UUID stays whole.
fn strip_uuid_suffix(name: &str) -> Option<&str> {
    const UUID_LEN: usize = 36;
    // `prefix` + `-` + uuid; byte-indexed, so bail on anything non-ASCII at
    // the cut rather than slicing through a code point.
    let cut = name.len().checked_sub(UUID_LEN + 1)?;
    if cut == 0 || !name.is_char_boundary(cut) {
        return None;
    }
    let (prefix, rest) = name.split_at(cut);
    let uuid = rest.strip_prefix('-')?;
    let groups: Vec<&str> = uuid.split('-').collect();
    let canonical = groups.len() == 5
        && groups
            .iter()
            .zip([8usize, 4, 4, 4, 12])
            .all(|(g, len)| g.len() == len && g.chars().all(|c| c.is_ascii_hexdigit()));
    canonical.then_some(prefix)
}

/// `3f2a`, `17`, `0` — yes. `rt`, `worker`, `cafe`, `` — no.
fn looks_like_thread_id(segment: &str) -> bool {
    !segment.is_empty()
        && segment.chars().all(|c| c.is_ascii_hexdigit())
        && segment.chars().any(|c| c.is_ascii_digit())
}

/// Direct-children census, via `sysinfo`'s native enumeration.
///
/// `sysinfo` is used rather than a second hand-rolled `CreateToolhelp32Snapshot`
/// walk because it is already a dependency, is native (Toolhelp /
/// `NtQuerySystemInformation` on Windows, `/proc` on Linux — never WMI), and
/// gives name, start time and CPU on every platform. The Windows thread census
/// below cannot use it only because `sysinfo` has no per-thread API at all.
///
/// **Two CPU refreshes, deliberately.** See [`ChildProcess::cpu_percent`]: one
/// refresh cannot produce a CPU figure at all. The pause between them is
/// `sysinfo`'s own documented minimum, [`CPU_SAMPLE_INTERVAL`], and it is paid
/// on the capture WORKER thread, never on the watchdog thread.
///
/// **And no wider than the question.** The CPU read is the expensive part on
/// Windows, where it is made once per refreshed process. Two default refreshes
/// of every process took 29 to 36 s on a saturated box with about 2400
/// processes, against this step's [`CAPTURE_STEP_DEADLINE_SECS`], so the census
/// timed out on exactly the box a wedge record is for. Listing every process
/// without CPU took under 0.1 s there, so Windows lists them all once and reads
/// CPU for our own children only.
pub fn capture_child_census() -> Option<ChildCensus> {
    let mut kids = collect_children();

    let total = kids.len();
    let mut by_name: BTreeMap<String, usize> = BTreeMap::new();
    for k in &kids {
        *by_name.entry(k.name.clone()).or_insert(0) += 1;
    }
    // Oldest first: a leaked child is an old child, and age is what separates
    // it from ordinary spawn churn.
    kids.sort_by(|a, b| {
        b.elapsed_secs
            .cmp(&a.elapsed_secs)
            .then_with(|| a.pid.cmp(&b.pid))
    });
    kids.truncate(MAX_CHILDREN_LISTED);

    Some(ChildCensus {
        total,
        by_name: cap_tally(by_name, MAX_CHILD_NAMES),
        oldest: kids,
    })
}

/// Enumerate this process's direct children, **uncapped and unsorted**.
///
/// Split out from [`capture_child_census`] so a test can assert on the CPU
/// sampling itself rather than on the capped `oldest` projection. That
/// distinction is not academic: `oldest` keeps only the
/// [`MAX_CHILDREN_LISTED`] oldest children, so a freshly-spawned child is the
/// FIRST thing the cap discards — a test that spawns one and then looks for it
/// in `oldest` passes when the process happens to have few children and fails
/// under a full test run, which is the worst kind of flake.
fn collect_children() -> Vec<ChildProcess> {
    use sysinfo::{ProcessRefreshKind, ProcessesToUpdate, System};

    let me = sysinfo::Pid::from_u32(std::process::id());
    let with_cpu = ProcessRefreshKind::new().with_cpu();
    let mut sys = System::new();

    // The first CPU refresh only sets the baseline counters: read alone, every
    // `cpu_usage()` would be 0.0 (Linux) or a lifetime-over-uptime ratio
    // (Windows). After the second it is a real diff over the interval. The
    // second keeps dead processes, so a child that exits meanwhile is counted.
    if cfg!(windows) {
        sys.refresh_processes_specifics(ProcessesToUpdate::All, true, ProcessRefreshKind::new());
        let kids: Vec<sysinfo::Pid> = sys
            .processes()
            .values()
            .filter(|p| p.parent() == Some(me))
            .map(|p| p.pid())
            .collect();
        if kids.is_empty() {
            return Vec::new();
        }
        sys.refresh_processes_specifics(ProcessesToUpdate::Some(&kids), false, with_cpu);
        std::thread::sleep(CPU_SAMPLE_INTERVAL);
        sys.refresh_processes_specifics(ProcessesToUpdate::Some(&kids), false, with_cpu);
    } else {
        // Not the narrowed form above: on Linux `sysinfo` computes CPU in
        // `update_procs_cpu`, which it calls for `ProcessesToUpdate::All` only,
        // so `Some` would leave every child at 0.0.
        sys.refresh_processes_specifics(ProcessesToUpdate::All, true, with_cpu);
        std::thread::sleep(CPU_SAMPLE_INTERVAL);
        sys.refresh_processes_specifics(ProcessesToUpdate::All, false, with_cpu);
    }

    sys.processes()
        .values()
        // `thread_kind`: on Linux our own threads are listed too, as processes
        // whose parent is us.
        .filter(|p| p.parent() == Some(me) && p.thread_kind().is_none())
        .map(|p| ChildProcess {
            pid: p.pid().as_u32(),
            name: p.name().to_string_lossy().to_string(),
            elapsed_secs: p.run_time(),
            cpu_percent: p.cpu_usage(),
        })
        .collect()
}

/// Native Windows per-thread wait-reason enumeration.
///
/// **Why hand-declared FFI.** The API that carries `WaitReason` is
/// `NtQuerySystemInformation(SystemProcessInformation)`, which `windows-sys`
/// exposes under `Wdk_System_SystemInformation` — a feature this crate does not
/// enable, and `Cargo.toml` is out of bounds for this change. Toolhelp's
/// `TH32CS_SNAPTHREAD` (already used by `health_monitor::get_thread_count`)
/// yields a count but no wait reason, and `sysinfo` has no per-thread API on
/// any platform. `ntdll` is always linkable, so the signature is declared here
/// instead. The layouts are the documented x64 ones and are pinned by a
/// compile-time size assertion, which is the cheapest guard against a
/// mis-transcribed field.
#[cfg(target_os = "windows")]
#[allow(dead_code, non_snake_case)]
mod windows_thread_census {
    use super::{thread_state_name, wait_reason_name, ThreadCensus, ThreadRow, UiThreadState};
    use std::collections::BTreeMap;

    const SYSTEM_PROCESS_INFORMATION: u32 = 5;
    const STATUS_INFO_LENGTH_MISMATCH: i32 = 0xC000_0004u32 as i32;

    /// Upper bound on the grow-and-retry loop. The process table can grow
    /// between the sizing call and the read; six doublings from 1 MB is far
    /// past any real machine, and a bounded loop is what keeps a hostile or
    /// pathological table from spinning the capture thread.
    const MAX_ATTEMPTS: usize = 6;

    /// Sanity ceiling on the process-list walk, so a corrupt `NextEntryOffset`
    /// cannot loop forever inside the capture thread.
    const MAX_PROCESSES_WALKED: usize = 100_000;

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct UnicodeString {
        length: u16,
        maximum_length: u16,
        buffer: *mut u16,
    }

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct ClientId {
        unique_process: isize,
        unique_thread: isize,
    }

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct SystemThreadInformation {
        kernel_time: i64,
        user_time: i64,
        create_time: i64,
        wait_time: u32,
        start_address: *mut core::ffi::c_void,
        client_id: ClientId,
        priority: i32,
        base_priority: i32,
        context_switches: u32,
        thread_state: u32,
        wait_reason: u32,
    }

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct SystemProcessInformation {
        next_entry_offset: u32,
        number_of_threads: u32,
        working_set_private_size: i64,
        hard_fault_count: u32,
        number_of_threads_high_watermark: u32,
        cycle_time: u64,
        create_time: i64,
        user_time: i64,
        kernel_time: i64,
        image_name: UnicodeString,
        base_priority: i32,
        unique_process_id: isize,
        inherited_from_unique_process_id: isize,
        handle_count: u32,
        session_id: u32,
        unique_process_key: usize,
        peak_virtual_size: usize,
        virtual_size: usize,
        page_fault_count: u32,
        peak_working_set_size: usize,
        working_set_size: usize,
        quota_peak_paged_pool_usage: usize,
        quota_paged_pool_usage: usize,
        quota_peak_non_paged_pool_usage: usize,
        quota_non_paged_pool_usage: usize,
        pagefile_usage: usize,
        peak_pagefile_usage: usize,
        private_page_count: usize,
        read_operation_count: i64,
        write_operation_count: i64,
        other_operation_count: i64,
        read_transfer_count: i64,
        write_transfer_count: i64,
        other_transfer_count: i64,
    }

    // The documented x64 layouts. If a field is ever mis-transcribed, the walk
    // would silently read garbage wait reasons; these turn that into a build
    // failure instead.
    #[cfg(target_pointer_width = "64")]
    const _: () = assert!(core::mem::size_of::<SystemProcessInformation>() == 0x100);
    #[cfg(target_pointer_width = "64")]
    const _: () = assert!(core::mem::size_of::<SystemThreadInformation>() == 0x50);

    #[link(name = "ntdll")]
    extern "system" {
        fn NtQuerySystemInformation(
            system_information_class: u32,
            system_information: *mut core::ffi::c_void,
            system_information_length: u32,
            return_length: *mut u32,
        ) -> i32;
    }

    /// One completed `NtQuerySystemInformation(SystemProcessInformation)`
    /// read: the 8-aligned buffer and the number of valid bytes in it.
    ///
    /// Shared by [`census`] and [`names`] so the grow-and-retry loop and the
    /// find-own-process walk exist once.
    struct ProcessTable {
        words: Vec<u64>,
        bytes: usize,
    }

    impl ProcessTable {
        fn read() -> Option<ProcessTable> {
            // `Vec<u64>`, not `Vec<u8>`: the buffer is reinterpreted as a
            // `SYSTEM_PROCESS_INFORMATION` chain, which needs 8-byte alignment. A
            // `Vec<u8>` is 1-byte aligned and the cast would be UB.
            let mut words: usize = 128 * 1024; // 1 MiB
            for _ in 0..MAX_ATTEMPTS {
                let mut buf: Vec<u64> = vec![0u64; words];
                let bytes = words * 8;
                let mut needed: u32 = 0;
                let status = unsafe {
                    NtQuerySystemInformation(
                        SYSTEM_PROCESS_INFORMATION,
                        buf.as_mut_ptr().cast(),
                        bytes as u32,
                        &mut needed,
                    )
                };
                if status == STATUS_INFO_LENGTH_MISMATCH {
                    let want = (needed as usize).div_ceil(8) + 8192;
                    words = want.max(words * 2);
                    continue;
                }
                if status < 0 {
                    return None;
                }
                return Some(ProcessTable { words: buf, bytes });
            }
            None
        }

        /// Walk the process chain, find our own entry, and hand its thread
        /// records to `visit`. `None` when the walk fails or never finds us.
        fn with_own_threads<T>(
            &self,
            visit: impl FnOnce(&[SystemThreadInformation]) -> T,
        ) -> Option<T> {
            let me = unsafe { windows_sys::Win32::System::Threading::GetCurrentProcessId() }
                as usize as isize;
            unsafe { own_threads(self.words.as_ptr().cast::<u8>(), self.bytes, me) }.map(
                |(ptr, count)| {
                    // SAFETY: `own_threads` bounds-checked `count` records at
                    // `ptr` against the buffer, and the buffer outlives the
                    // slice (it is borrowed from `self`).
                    let threads = unsafe { core::slice::from_raw_parts(ptr, count) };
                    visit(threads)
                },
            )
        }
    }

    /// Per-thread wait-reason tally — [`super::capture_thread_census`]'s arm.
    pub(super) fn census() -> Option<ThreadCensus> {
        ProcessTable::read()?.with_own_threads(|threads| {
            let mut by_wait_reason: BTreeMap<String, usize> = BTreeMap::new();
            for t in threads {
                *by_wait_reason
                    .entry(wait_reason_name(t.wait_reason).to_string())
                    .or_insert(0) += 1;
            }
            ThreadCensus {
                total: threads.len(),
                by_wait_reason,
            }
        })
    }

    /// One identified thread's scheduling state —
    /// [`super::capture_ui_thread_state`]'s arm. `Err` names why there is no
    /// value.
    pub(super) fn thread_state(tid: u32) -> Result<UiThreadState, &'static str> {
        let table = ProcessTable::read().ok_or("enumeration_failed")?;
        table
            .with_own_threads(|threads| {
                threads
                    .iter()
                    .find(|t| t.client_id.unique_thread as usize as u32 == tid)
                    .map(|t| UiThreadState {
                        os_thread_id: tid,
                        state: thread_state_name(t.thread_state),
                        wait_reason: wait_reason_name(t.wait_reason),
                        // The kernel reports both times in 100 ns units.
                        user_time_ms: (t.user_time.max(0) as u64) / 10_000,
                        kernel_time_ms: (t.kernel_time.max(0) as u64) / 10_000,
                        context_switches: t.context_switches,
                    })
            })
            .ok_or("enumeration_failed")?
            .ok_or("ui_thread_not_found")
    }

    /// Every thread's description — [`super::capture_thread_name_census`]'s
    /// arm. One entry per thread the snapshot saw; a thread that has since
    /// exited, or that carries no description, yields an empty string, which
    /// the collapse renders as the unnamed bucket.
    pub(super) fn names() -> Option<Vec<String>> {
        ProcessTable::read()?.with_own_threads(|threads| {
            threads
                .iter()
                .map(|t| thread_description(t.client_id.unique_thread as usize as u32))
                .collect()
        })
    }

    /// Every thread's id, description and wait reason —
    /// [`super::capture_thread_rows`]'s arm, the join of [`census`] and
    /// [`names`] on thread id.
    pub(super) fn rows() -> Option<Vec<ThreadRow>> {
        ProcessTable::read()?.with_own_threads(|threads| {
            threads
                .iter()
                .map(|t| {
                    let tid = t.client_id.unique_thread as usize as u32;
                    ThreadRow {
                        tid: u64::from(tid),
                        name: thread_description(tid),
                        wait: wait_reason_name(t.wait_reason),
                    }
                })
                .collect()
        })
    }

    /// `GetThreadDescription` for one thread id, `""` when it cannot be read.
    ///
    /// `THREAD_QUERY_LIMITED_INFORMATION` is the least access that lets the
    /// description be read and needs no privilege for a thread of our own
    /// process. The returned buffer is allocated by the kernel32 side and is
    /// ours to `LocalFree`.
    fn thread_description(tid: u32) -> String {
        use windows_sys::Win32::Foundation::{CloseHandle, LocalFree};
        use windows_sys::Win32::System::Threading::{
            GetThreadDescription, OpenThread, THREAD_QUERY_LIMITED_INFORMATION,
        };

        // SAFETY: plain FFI over a thread id; a stale id fails the open.
        let handle = unsafe { OpenThread(THREAD_QUERY_LIMITED_INFORMATION, 0, tid) };
        if handle.is_null() {
            return String::new();
        }
        let mut description: windows_sys::core::PWSTR = core::ptr::null_mut();
        // SAFETY: `handle` is open with query access; `description` receives a
        // buffer we free below, or stays null on failure.
        let hr = unsafe { GetThreadDescription(handle, &mut description) };
        let name = if hr >= 0 && !description.is_null() {
            // SAFETY: a successful call hands back a NUL-terminated UTF-16
            // string; we walk to the terminator and no further.
            let text = unsafe {
                let mut len = 0usize;
                while *description.add(len) != 0 {
                    len += 1;
                }
                String::from_utf16_lossy(core::slice::from_raw_parts(description, len))
            };
            // SAFETY: the buffer came from this call and is freed exactly once.
            unsafe { LocalFree(description.cast()) };
            text
        } else {
            String::new()
        };
        // SAFETY: closing the handle this function opened.
        unsafe { CloseHandle(handle) };
        name
    }

    /// Walk the process chain and locate our own thread records.
    ///
    /// # Safety
    /// `base` must point at `len` readable bytes holding the chain returned by
    /// `NtQuerySystemInformation(SystemProcessInformation)`.
    unsafe fn own_threads(
        base: *const u8,
        len: usize,
        me: isize,
    ) -> Option<(*const SystemThreadInformation, usize)> {
        let proc_size = core::mem::size_of::<SystemProcessInformation>();
        let thread_size = core::mem::size_of::<SystemThreadInformation>();
        let mut offset: usize = 0;

        for _ in 0..MAX_PROCESSES_WALKED {
            if offset.checked_add(proc_size)? > len {
                return None;
            }
            // The reference below requires 8-byte alignment (`base` is a
            // `Vec<u64>` cast down, so `offset` alone decides). The kernel always
            // 8-aligns `NextEntryOffset`, so this is not reachable today — but
            // "not reachable" here is INHERITED from the kernel, and a corrupt
            // offset would create a misaligned reference, which is UB rather
            // than a wrong answer. One check makes the guarantee local.
            if !offset.is_multiple_of(core::mem::align_of::<SystemProcessInformation>()) {
                return None;
            }
            let spi = &*(base.add(offset) as *const SystemProcessInformation);

            if spi.unique_process_id == me {
                let count = spi.number_of_threads as usize;
                let threads_at = offset.checked_add(proc_size)?;
                let span = count.checked_mul(thread_size)?;
                if threads_at.checked_add(span)? > len {
                    return None;
                }
                if !threads_at.is_multiple_of(core::mem::align_of::<SystemThreadInformation>()) {
                    return None;
                }
                return Some((
                    base.add(threads_at) as *const SystemThreadInformation,
                    count,
                ));
            }

            let next = spi.next_entry_offset as usize;
            if next == 0 {
                // Walked the whole table without finding ourselves. That is a
                // failed enumeration, not an empty process.
                return None;
            }
            offset = offset.checked_add(next)?;
        }
        None
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// Bounded capture: one long-lived worker thread, one deadline per step
// ─────────────────────────────────────────────────────────────────────────────

/// Default per-step budget. Short enough that all three steps together (the
/// child census, the thread census and the UI-thread read, so at most 9s)
/// stay far inside `health_monitor`'s 180s monitor-stall window (so a slow capture can
/// never present as a dead detector), long enough that a healthy enumeration of
/// a few hundred processes finishes comfortably.
pub const CAPTURE_STEP_DEADLINE_SECS: u64 = 3;

/// Runs capture steps on ONE long-lived worker thread and never waits longer
/// than its deadline for an answer.
///
/// This is [`crate::health_monitor`]'s `LivezProber` shape, copied deliberately
/// rather than re-derived, including the part that is easy to miss: once a step
/// overruns, the worker still owes an answer, so the capturer stops queueing
/// work onto it and reports `"timed_out"` immediately on every later call until
/// the late answer is collected and discarded. Without that, each escalation
/// would pay the full deadline again, and each would leave another abandoned
/// thread behind if the worker were per-capture.
pub struct BoundedCapturer {
    req_tx: SyncSender<CaptureStep>,
    res_rx: Receiver<StepOutput>,
    /// True while the worker still owes an answer we already gave up on.
    outstanding: bool,
    alive: bool,
    deadline: Duration,
}

impl BoundedCapturer {
    /// Production capturer: native steps, default deadline.
    pub fn new() -> Self {
        Self::with_runner(
            Duration::from_secs(CAPTURE_STEP_DEADLINE_SECS),
            run_capture_step,
        )
    }

    /// The seam the tests drive: any step implementation, any deadline.
    pub fn with_runner<F>(deadline: Duration, runner: F) -> Self
    where
        F: Fn(CaptureStep) -> StepOutput + Send + 'static,
    {
        let (req_tx, req_rx) = std::sync::mpsc::sync_channel::<CaptureStep>(1);
        let (res_tx, res_rx) = std::sync::mpsc::channel::<StepOutput>();
        let alive = std::thread::Builder::new()
            .name("wedge-capture".to_string())
            .spawn(move || {
                while let Ok(step) = req_rx.recv() {
                    if res_tx.send(runner(step)).is_err() {
                        break;
                    }
                }
            })
            .is_ok();
        Self {
            req_tx,
            res_rx,
            outstanding: false,
            alive,
            deadline,
        }
    }

    /// Run one step under its own deadline.
    ///
    /// `Err` carries the reason string that lands in the record.
    pub fn capture(&mut self, step: CaptureStep) -> Result<StepOutput, &'static str> {
        if !self.alive {
            return Err("capture_thread_unavailable");
        }

        if self.outstanding {
            match self.res_rx.try_recv() {
                // A late answer to a capture we already reported on. Discard it
                // and reuse the thread from here on.
                Ok(_late) => self.outstanding = false,
                Err(TryRecvError::Empty) => return Err("timed_out"),
                Err(TryRecvError::Disconnected) => {
                    self.alive = false;
                    return Err("capture_thread_unavailable");
                }
            }
        }

        if self.req_tx.try_send(step).is_err() {
            return Err("timed_out");
        }
        match self.res_rx.recv_timeout(self.deadline) {
            Ok(out) if out.matches(step) => Ok(out),
            // A stale answer from a previous step arriving in this step's
            // window. Not this step's evidence, so it is not reported as it.
            Ok(_mismatched) => Err("timed_out"),
            Err(RecvTimeoutError::Timeout) => {
                self.outstanding = true;
                Err("timed_out")
            }
            Err(RecvTimeoutError::Disconnected) => {
                self.alive = false;
                Err("capture_thread_unavailable")
            }
        }
    }
}

impl Default for BoundedCapturer {
    fn default() -> Self {
        Self::new()
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// The rig the watchdog thread owns
// ─────────────────────────────────────────────────────────────────────────────

/// Captures a diagnostic record on escalation and appends it to the rolled
/// JSONL sink.
///
/// Owned by the `WedgeDetector`, driven from its dedicated OS thread. Every
/// method is best-effort and infallible by contract: the process is already
/// sick, so a failure to capture must never make it worse and must never panic.
pub struct WedgeDiagnostics {
    dir: PathBuf,
    /// [`WedgeDiagnosticRecord::detector`].
    detector: &'static str,
    capturer: BoundedCapturer,
    /// UTC day of the last retention sweep, so the sweep costs one `read_dir`
    /// per day rather than one per escalation.
    last_prune_day: Option<String>,
}

impl WedgeDiagnostics {
    /// Resolve the sink directory ONCE, on whatever thread constructs this —
    /// never inside the capture path, where a stall in path resolution would
    /// silence the whole record.
    pub fn new(dir: PathBuf, detector: &'static str) -> Self {
        Self::with_capturer(dir, detector, BoundedCapturer::new())
    }

    /// Test seam: an injected capturer.
    pub fn with_capturer(dir: PathBuf, detector: &'static str, capturer: BoundedCapturer) -> Self {
        Self {
            dir,
            detector,
            capturer,
            last_prune_day: None,
        }
    }

    /// Build one record. Bounded: each census step gets its own deadline and a
    /// `"timed_out"` field on expiry.
    pub fn sample(
        &mut self,
        event: &'static str,
        consecutive_failures: u32,
        unresponsive_for: Duration,
    ) -> WedgeDiagnosticRecord {
        // Read the lane counters FIRST. Atomic loads that cannot block, so the
        // figure describes the moment of the escalation rather than the moment
        // the last enumeration happened to finish.
        let tracked_blocking_bodies = TrackedBlockingBodies::sample();
        let running_command = crate::command_lane::started().and_then(|lane| lane.running());

        let threads = match self.capturer.capture(CaptureStep::Threads) {
            Ok(StepOutput::Threads(Some(c))) => Captured::Value(c),
            Ok(StepOutput::Threads(None)) => Captured::Unavailable(unsupported_or_failed()),
            Ok(_) => Captured::Unavailable("timed_out"),
            Err(reason) => Captured::Unavailable(reason),
        };
        let ui_thread = match self.capturer.capture(CaptureStep::UiThread) {
            Ok(StepOutput::UiThread(Ok(state))) => Captured::Value(state),
            Ok(StepOutput::UiThread(Err(reason))) => Captured::Unavailable(reason),
            Ok(_) => Captured::Unavailable("timed_out"),
            Err(reason) => Captured::Unavailable(reason),
        };
        let children = match self.capturer.capture(CaptureStep::Children) {
            Ok(StepOutput::Children(Some(c))) => Captured::Value(c),
            Ok(StepOutput::Children(None)) => Captured::Unavailable("enumeration_failed"),
            Ok(_) => Captured::Unavailable("timed_out"),
            Err(reason) => Captured::Unavailable(reason),
        };

        WedgeDiagnosticRecord {
            ts: chrono::Utc::now().to_rfc3339(),
            pid: std::process::id(),
            event,
            consecutive_failures,
            unresponsive_for_secs: unresponsive_for.as_secs(),
            unresponsive_for_ms: unresponsive_for.as_millis().min(u64::MAX as u128) as u64,
            tracked_blocking_bodies,
            threads,
            ui_thread,
            children,
            threads_by_name_and_wait: None,
            runtime: None,
            running_command,
            detector: self.detector,
        }
    }

    /// Append one rendered line to today's file, rolling and pruning as needed.
    ///
    /// Raw blocking `std::fs`, exactly like
    /// `health_monitor::append_wedge_incident` and for the same reason: the
    /// durable record must not sit behind the tracing subscriber, which shares
    /// fate with the subsystem being reported.
    pub fn append(&mut self, day: &str, line: &str) {
        use std::io::Write;
        let path = diagnostics_path(&self.dir, day);
        if let Ok(mut f) = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&path)
        {
            let _ = f.write_all(line.as_bytes());
            let _ = f.flush();
        }
        // Retention runs on a day change only. It is a `read_dir` plus a few
        // unlinks on the same thread that must keep ticking through a wedge, so
        // it is paid once per rolled file rather than once per escalation.
        if self.last_prune_day.as_deref() != Some(day) {
            self.last_prune_day = Some(day.to_string());
            self.prune();
        }
    }

    /// Apply [`files_to_prune`] to the live directory. Best-effort throughout.
    fn prune(&self) {
        let Ok(entries) = std::fs::read_dir(&self.dir) else {
            return;
        };
        let names: Vec<String> = entries
            .flatten()
            .filter_map(|e| e.file_name().to_str().map(|s| s.to_string()))
            .collect();
        for name in files_to_prune(&names, DIAGNOSTICS_MAX_FILES) {
            let _ = std::fs::remove_file(self.dir.join(name));
        }
    }

    /// Capture and write one record. The single entry point the detector calls.
    pub fn capture_and_append(
        &mut self,
        event: &'static str,
        consecutive_failures: u32,
        unresponsive_for: Duration,
    ) {
        let record = self.sample(event, consecutive_failures, unresponsive_for);
        // The UTC day comes from the record's own timestamp, so the line and
        // the file it lands in can never disagree about which day it is.
        let day = record.ts.get(..10).unwrap_or("unknown").to_string();
        let line = render_record(&record);
        self.append(&day, &line);
    }

    /// The runtime-lag probe's capture: the ordinary record plus the joint
    /// name × wait-reason tally, with `worker_tids` (the OS ids
    /// `runtime_lag::note_worker_thread` recorded) marking scheduler workers.
    ///
    /// The per-thread walk runs INLINE on the caller — the dedicated
    /// `runtime-lag-capture` OS thread `runtime_lag::install_attribution`
    /// starts at boot, at most once per `runtime_lag::CAPTURE_MIN_INTERVAL` per runtime
    /// (never the `runtime-lag-watch` thread, which only hands it a request
    /// and never waits) — not through the bounded capturer, whose step
    /// protocol carries the two fixed censuses only. It is the same `NtQuerySystemInformation` read plus one
    /// `GetThreadDescription` per thread that `capture_thread_name_census`
    /// already pays on `/health`.
    pub fn capture_and_append_with_tally(
        &mut self,
        event: &'static str,
        runtime: &'static str,
        unresponsive_for: Duration,
        worker_tids: &std::collections::HashSet<u64>,
    ) {
        let mut record = self.sample(event, 0, unresponsive_for);
        record.threads_by_name_and_wait =
            capture_thread_rows().map(|rows| tally_by_name_and_wait(&rows, worker_tids));
        record.runtime = Some(runtime);
        let day = record.ts.get(..10).unwrap_or("unknown").to_string();
        let line = render_record(&record);
        self.append(&day, &line);
    }
}

/// Why a `None` thread census happened, as far as this build can tell.
fn unsupported_or_failed() -> &'static str {
    if cfg!(any(target_os = "linux", target_os = "windows")) {
        "enumeration_failed"
    } else {
        "unsupported_platform"
    }
}

/// The build script, compiled into the LIBRARY's test binary.
///
/// `cargo test` never compiles a build script in test mode — Cargo builds it as
/// its own crate, runs it, and throws the binary away — so a `#[cfg(test)] mod
/// tests` inside `build.rs` is text no CI run ever executes. Pulling the file in
/// here with `#[path]` is what makes `guard_tokio_console_cfg`'s flag parsing
/// actually tested: the guard's entire value is that it fires on exactly the
/// wrong invocations and on no correct one, and it shipped rejecting
/// `--cfg=tokio_unstable`, a spelling rustc accepts.
///
/// `build.rs`'s `main` is `#[cfg(not(test))]` for this reason: it is the one item
/// that reaches for `tauri_build`, which is a build-dependency the library cannot
/// resolve. Everything else in the file is plain `std`.
#[cfg(test)]
#[path = "../build.rs"]
#[allow(dead_code)]
mod build_script;

#[cfg(test)]
mod tests {
    use super::*;

    // ---- the guard cannot be silently discarded ----

    /// The production half of a source file, with its test module cut off.
    ///
    /// Same rule, and same reason, as `fleet.rs`'s writer pin: a pin must never
    /// scan `#[cfg(test)]` code, or a negative assertion matches its OWN string
    /// literals — which is exactly how the first version of this pin failed,
    /// reporting two offenders that were both this test's search patterns.
    fn prod_part(src: &str) -> &str {
        src.split_once("\n#[cfg(test)]\nmod ")
            .map_or(src, |(before, _)| before)
    }

    /// Strip whole-line comments, then all whitespace.
    ///
    /// Comments are dropped FIRST and deliberately: `BlockingSlot`'s own doc
    /// names the forbidden spelling in prose (it has to — that is the thing a
    /// reader must be warned about), and a pin that could not tell a warning
    /// apart from a call site would fail on the very documentation that
    /// explains it. Whitespace then goes so the pin matches regardless of how
    /// `rustfmt` wrapped the line — same technique as `fleet.rs`'s writer pin.
    fn squeezed_code(src: &str) -> String {
        src.lines()
            .filter(|l| !l.trim_start().starts_with("//"))
            .flat_map(|l| l.chars())
            .filter(|c| !c.is_whitespace())
            .collect()
    }

    /// Every `.rs` file under `src/`, lib and bin trees alike.
    fn all_sources() -> Vec<(std::path::PathBuf, String)> {
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
        let mut out = Vec::new();
        for entry in walkdir::WalkDir::new(&root).into_iter().flatten() {
            let path = entry.path();
            if path.extension().and_then(|e| e.to_str()) == Some("rs") {
                if let Ok(text) = std::fs::read_to_string(path) {
                    out.push((path.to_path_buf(), text));
                }
            }
        }
        assert!(
            out.len() > 50,
            "the pin found only {} source files — it is scanning the wrong tree \
             and would pass vacuously",
            out.len()
        );
        out
    }

    /// **The `#[must_use]` gap, pinned.**
    ///
    /// `#[must_use]` on [`BlockingSlot`] does NOT catch
    /// `let _ = BlockingSlot::enter();` — binding to `_` is rustc's documented
    /// way to silence `unused_must_use`, so that spelling compiles with zero
    /// warnings while counting nothing, leaving the body permanently invisible
    /// to `tracked_blocking_bodies`. The lint that would catch it,
    /// `clippy::let_underscore_must_use`, is `restriction`-group and this
    /// crate's lint policy leaves `restriction` off (turning it on would fire
    /// on every deliberate `let _ = tx.send(..)` in the tree).
    ///
    /// So the enforcement is here, at the source level: no call site anywhere
    /// under `src/` may take a slot and discard it in the same expression.
    #[test]
    #[expect(
        clippy::string_slice,
        reason = "legacy str byte slice — migrate to str::get / char_indices / str_utils::truncate_str; plan 2026-09-14-runner-str-byte-slice-class-has-no-lint-gate"
    )]
    fn no_call_site_discards_a_blocking_slot() {
        let mut offenders = Vec::new();
        let mut bindings = 0usize;
        for (path, text) in all_sources() {
            let code = squeezed_code(prod_part(&text));
            // A bare `…enter();` statement, and `let _ = …enter();`. The
            // fully-qualified paths end in the same suffix, so matching on the
            // suffix covers `qontinui_runner_lib::wedge_diagnostics::` too.
            for (idx, _) in code.match_indices("BlockingSlot::enter") {
                let before = &code[..idx];
                let after = &code[idx..];
                let discarded_by_underscore = before.ends_with("let_=")
                    || before.ends_with("let_=crate::wedge_diagnostics::")
                    || before.ends_with("let_=qontinui_runner_lib::wedge_diagnostics::")
                    || (before.ends_with("::") && {
                        // `let _ = <any path>::BlockingSlot::enter…`
                        let head = before.trim_end_matches(|c: char| {
                            c.is_alphanumeric() || c == '_' || c == ':'
                        });
                        head.ends_with("let_=")
                    });
                // A bare-statement discard: `BlockingSlot::enter();` with
                // nothing binding it.
                let bare = (before.is_empty()
                    || before.ends_with(';')
                    || before.ends_with('{')
                    || before.ends_with('}'))
                    && (after.starts_with("BlockingSlot::enter();")
                        || after.starts_with("BlockingSlot::enter_lane(")
                        // `enter_lane_in` takes the table explicitly; a bare
                        // discard of it counts exactly as little as the others.
                        || after.starts_with("BlockingSlot::enter_lane_in("));
                if discarded_by_underscore || bare {
                    offenders.push(format!("{}", path.display()));
                } else if before.ends_with("let_slot=")
                    || before.ends_with("let_slot=crate::wedge_diagnostics::")
                    || before.ends_with("let_slot=qontinui_runner_lib::wedge_diagnostics::")
                    || before
                        .trim_end_matches(|c: char| c.is_alphanumeric() || c == '_' || c == ':')
                        .ends_with("let_slot=")
                {
                    bindings += 1;
                }
            }
        }

        assert!(
            offenders.is_empty(),
            "a BlockingSlot is taken and dropped immediately in: {offenders:?}. \
             That body runs UNTRACKED and is invisible to tracked_blocking_bodies. \
             Bind it (`let _slot = BlockingSlot::enter();`) so it is held for the \
             duration of the body. `#[must_use]` cannot catch this spelling — see \
             BlockingSlot's doc."
        );
        // Guards the pin against itself: if the guard is ever renamed, the
        // negative assertion above would pass vacuously.
        assert!(
            bindings >= 8,
            "the pin found only {bindings} correctly-bound BlockingSlot call sites; \
             it has probably stopped matching the real spelling and is now vacuous"
        );
    }

    /// **`spawn_blocking_tracked` must stay a PURE DELEGATION.**
    ///
    /// The lane tests cover `spawn_blocking_tracked_in` against a private table.
    /// That only covers what the runner actually calls while the public wrapper
    /// does nothing but delegate to it — the moment the wrapper grows a
    /// `tokio::task::spawn_blocking` body of its own, that body is covered by
    /// nothing, which is not hypothetical: an independent review re-introduced the
    /// original defect in exactly that position and the whole module stayed green.
    ///
    /// A SOURCE pin rather than a behavioural test, deliberately. The behavioural
    /// version would have to observe the global lane table, and on a saturated
    /// table (which a suite this size plausibly always produces in CI) the
    /// spawning thread and the pool thread collapse to the same overflow lane and
    /// the observation proves nothing. This check is population-independent. Note
    /// what it cannot do: if lane resolution ever moves INSIDE the closure within
    /// `spawn_blocking_tracked_in`, the shape here is still correct and only the
    /// behavioural test catches it — so that test stays primary, not this one.
    ///
    /// `include_str!` rather than a directory walk: the compiler resolves it, so
    /// this pin cannot end up scanning the wrong tree and passing vacuously.
    #[test]
    #[expect(
        clippy::string_slice,
        reason = "legacy str byte slice — migrate to str::get / char_indices / str_utils::truncate_str; plan 2026-09-14-runner-str-byte-slice-class-has-no-lint-gate"
    )]
    fn the_public_spawn_wrapper_only_delegates() {
        const SRC: &str = include_str!("wedge_diagnostics.rs");
        const SIGNATURE: &str = "pub fn spawn_blocking_tracked<F, R>(f: F)";

        // Search the PRODUCTION half only, via the same `prod_part` helper the
        // sibling pin uses. `SIGNATURE` also occurs in this test's own `const`
        // above, so a raw `SRC.find` would match THAT the moment the real wrapper
        // is renamed: the "could not find" panic below could then never fire, the
        // slice would run to the end of the test module, and the delegation
        // assertion would pass off this very failure message's text. Measured by
        // the reviewer who caught it — a 22,879-char pseudo-body that reddened
        // only by accident and reported a false cause.
        let src = prod_part(SRC);

        // The POSITIVE half first. A pin that only asserts an absence passes the
        // day the function is renamed — the same vacuity the `bindings` floor
        // above exists to prevent.
        let start = src.find(SIGNATURE).unwrap_or_else(|| {
            panic!(
                "this pin could not find `{SIGNATURE}` in the production half of this \
                 module. If the wrapper was renamed or its signature reformatted, \
                 update this pin in the same change — otherwise it silently stops \
                 guarding anything."
            )
        });
        let body_start = start
            + src[start..]
                .find('{')
                .expect("the wrapper must have a body");
        let body_end = body_start
            + src[body_start..]
                .find("\n}\n")
                .expect("the wrapper's body must be closed at column 0");
        let raw_body = &src[body_start..body_end];

        // Comments are stripped BEFORE matching, for the same reason
        // `no_call_site_discards_a_blocking_slot` does it: this wrapper's own body
        // comment has to NAME the forbidden spelling in order to explain it, and a
        // pin that cannot tell an explanation from a call site fails on the very
        // documentation that justifies it. (It did: the first version of this pin
        // reddened the clean tree, which is also why a pin must be proven to pass
        // before its mutation verdict means anything.)
        let body = squeezed_code(raw_body);

        // BOTH bounds, because the two mis-parses are opposite and each one makes
        // this pin useless in its own way: a collapsed slice asserts nothing, and a
        // runaway slice swallowing the rest of the file is what let the positive
        // half go unfireable. The real squeezed body is ~36 characters.
        assert!(
            (20..200).contains(&body.len()),
            "the pin sliced a {}-char body out of the wrapper — it is mis-parsing, \
             and in one direction or the other that leaves it vacuous. Raw \
             slice:\n{raw_body}",
            body.len()
        );

        assert!(
            body.contains("spawn_blocking_tracked_in(&LANES,f)"),
            "the public wrapper no longer delegates to \
             `spawn_blocking_tracked_in(&LANES, f)`. If this is a deliberate \
             signature change and the wrapper is STILL a pure delegation, update \
             this pin's expected spelling in the same change. Body is \
             now:\n{raw_body}"
        );
        assert!(
            !body.contains("tokio::task::spawn_blocking("),
            "the public wrapper has grown its own `tokio::task::spawn_blocking` \
             body. Nothing covers that body: the lane tests exercise \
             `spawn_blocking_tracked_in` against a private table, and a \
             behavioural test against the global table cannot tell the spawning \
             thread's lane from the pool thread's once the table is saturated. \
             Keep the wrapper a delegation and put the logic where it is tested. \
             Body:\n{raw_body}"
        );
    }

    /// **The untracked-blocking RATCHET — may only shrink.**
    ///
    /// Every entry is `(path relative to src/, spelling, count)` of production
    /// call sites that enter a blocking pool WITHOUT a [`BlockingSlot`]. Such a
    /// body is invisible to `resource_guard::graded_thread_reading`, which
    /// grades a pool thread inside it out as IDLE — so 512 threads stuck in
    /// untracked calls read as a quiet process (plan `2026-09-22-runner-
    /// untracked-blocking-bodies-are-invisible-to-the-idle-pool-grading`).
    ///
    /// Empty is the end state, and the constant stays as the ratchet: a new
    /// untracked site fails [`no_untracked_blocking_site_outside_the_allowlist`]
    /// naming its file. An entry may be removed or its count lowered; adding
    /// one, or raising a count, is re-opening the blind spot and needs the
    /// argument made in review.
    ///
    /// Keyed by a PER-FILE COUNT, not a line number, deliberately: a line key
    /// churns on every unrelated edit above the site and trains people to
    /// regenerate the list blindly, while a per-file count still fails on any
    /// new site in that file.
    const UNTRACKED_BLOCKING_ALLOWLIST: &[(&str, &str, usize)] = &[];

    /// The spellings that enter a blocking pool (or, for `block_in_place`,
    /// turn the calling worker into a blocking thread) and so must hold a slot.
    ///
    /// Matched as a SUFFIX of the squeezed code, whatever precedes it, so every
    /// spelling is caught: `tokio::task::spawn_blocking(`, a bare
    /// `spawn_blocking(` after a `use`, `tauri::async_runtime::spawn_blocking(`,
    /// the method forms `handle.spawn_blocking(` / `set.spawn_blocking(`, and
    /// `block_in_place(` however it is qualified. The tracked wrappers do not
    /// match: `spawn_blocking_tracked(` does not contain `spawn_blocking(`.
    const BLOCKING_ENTRY_SPELLINGS: &[&str] = &["spawn_blocking(", "block_in_place("];

    /// `code` (already squeezed by `squeezed_code`) with every
    /// `#[cfg(test)] mod NAME { … }` span removed, plus the NAMES of the
    /// out-of-line `#[cfg(test)] mod NAME;` declarations it found, each with the
    /// `#[path = "…"]` it carried when it carried one.
    ///
    /// This is NOT `prod_part`, which cuts at the FIRST test module and drops
    /// everything after it — production code included. A file with a test
    /// module near its top (`mcp_api.rs` has one at line ~430, ahead of
    /// ~22 000 production lines) would then scan almost nothing, and that is
    /// exactly how five raw production sites survived the first version of
    /// this ratchet. Only the test-module SPANS go.
    ///
    /// A span whose braces never balance (a brace inside a string literal —
    /// the squeezed scan has no tokenizer) is KEPT rather than dropped to EOF:
    /// over-scanning test code can only add a false offender, while dropping
    /// to EOF would hide production code, which is the failure this replaces.
    fn without_test_modules(code: &str) -> (String, Vec<(String, Option<String>)>) {
        const CFG: &str = "#[cfg(test)]";
        let mut out = String::with_capacity(code.len());
        let mut decls = Vec::new();
        let mut rest = code;
        while let Some(i) = rest.find(CFG) {
            out.push_str(rest.get(..i).unwrap_or(""));
            // Where scanning resumes when this turns out NOT to be a test
            // module: right after `#[cfg(test)]`, so the attributes and the
            // item that follow are scanned like any other code, never dropped.
            let after_cfg = rest.get(i + CFG.len()..).unwrap_or("");
            let mut after = after_cfg;
            // Further attributes between `#[cfg(test)]` and the item.
            let mut path_attr = None;
            while after.starts_with("#[") {
                let Some(end) = after.find(']') else { break };
                let attr = after.get(2..end).unwrap_or("");
                if let Some(v) = attr.strip_prefix("path=") {
                    path_attr = Some(v.trim_matches('"').to_string());
                }
                after = after.get(end + 1..).unwrap_or("");
            }
            let item = after
                .strip_prefix("pub(crate)")
                .or_else(|| after.strip_prefix("pub"))
                .unwrap_or(after);
            let Some(m) = item.strip_prefix("mod") else {
                // Not a module (a `#[cfg(test)]` fn or use): keep it scanned.
                out.push_str(CFG);
                rest = after_cfg;
                continue;
            };
            let name_len = m
                .find(|c: char| !(c.is_alphanumeric() || c == '_'))
                .unwrap_or(m.len());
            let name = m.get(..name_len).unwrap_or("");
            let tail = m.get(name_len..).unwrap_or("");
            if let Some(after_decl) = tail.strip_prefix(';') {
                decls.push((name.to_string(), path_attr));
                rest = after_decl;
                continue;
            }
            if let Some(body) = tail.strip_prefix('{') {
                let mut depth = 1usize;
                let mut close = None;
                for (j, c) in body.char_indices() {
                    match c {
                        '{' => depth += 1,
                        '}' => {
                            depth -= 1;
                            if depth == 0 {
                                close = Some(j);
                                break;
                            }
                        }
                        _ => {}
                    }
                }
                if let Some(j) = close {
                    rest = body.get(j + 1..).unwrap_or("");
                    continue;
                }
            }
            // Unbalanced, or a shape this scan does not know: keep scanning it.
            out.push_str(CFG);
            rest = after_cfg;
        }
        out.push_str(rest);
        (out, decls)
    }

    /// The files an out-of-line `#[cfg(test)] mod NAME;` in `path` resolves
    /// to — `NAME.rs` and `NAME/mod.rs` in the declaring module's directory,
    /// or the `#[path]` it named. Those files are test code in their entirety.
    fn test_module_files(
        path: &std::path::Path,
        decls: &[(String, Option<String>)],
    ) -> Vec<std::path::PathBuf> {
        let Some(parent) = path.parent() else {
            return Vec::new();
        };
        let file = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
        let module_dir = if matches!(file, "mod.rs" | "lib.rs" | "main.rs") {
            parent.to_path_buf()
        } else {
            parent.join(path.file_stem().unwrap_or_default())
        };
        let mut out = Vec::new();
        for (name, path_attr) in decls {
            match path_attr {
                Some(p) => out.push(parent.join(p)),
                None => {
                    out.push(module_dir.join(format!("{name}.rs")));
                    out.push(module_dir.join(name).join("mod.rs"));
                }
            }
        }
        out
    }

    /// The paren-balanced argument of a call whose `(` ends at `open_end`, or
    /// the rest of `code` when it never balances — which cannot happen in a
    /// file that compiles, short of a paren inside a string literal. Parens in
    /// literals are not special-cased: the squeezed scan has no tokenizer, and
    /// no call site of these spellings carries one today.
    fn balanced_argument(code: &str, open_end: usize) -> &str {
        let mut depth = 1usize;
        for (i, c) in code.get(open_end..).unwrap_or("").char_indices() {
            match c {
                '(' => depth += 1,
                ')' => {
                    depth -= 1;
                    if depth == 0 {
                        return code.get(open_end..open_end + i).unwrap_or("");
                    }
                }
                _ => {}
            }
        }
        code.get(open_end..).unwrap_or("")
    }

    /// **No blocking body may run untracked outside the ratchet above.**
    ///
    /// Scans every source file except this one — which holds the wrappers
    /// themselves — and except the files only a `#[cfg(test)] mod x;` reaches,
    /// with comments and whitespace squeezed out (`squeezed_code`) and every
    /// test-module span removed (`without_test_modules`), for the
    /// [`BLOCKING_ENTRY_SPELLINGS`]. A
    /// site is TRACKED when `BlockingSlot::enter` occurs inside its
    /// paren-balanced argument (the `let _slot = BlockingSlot::enter();` first
    /// statement of the closure). The untracked remainder, per file and
    /// spelling, must EQUAL [`UNTRACKED_BLOCKING_ALLOWLIST`].
    #[test]
    fn no_untracked_blocking_site_outside_the_allowlist() {
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
        let mut found: BTreeMap<(String, String), usize> = BTreeMap::new();
        let mut tracked_wrapper_calls = 0usize;
        let mut block_in_place_wrapper_calls = 0usize;
        let sources: Vec<_> = all_sources()
            .into_iter()
            .map(|(path, text)| {
                let (code, decls) = without_test_modules(&squeezed_code(&text));
                (path, code, decls)
            })
            .collect();
        let test_only: std::collections::BTreeSet<std::path::PathBuf> = sources
            .iter()
            .flat_map(|(path, _, decls)| test_module_files(path, decls))
            .collect();
        for (path, code, _) in &sources {
            if path.file_name().and_then(|n| n.to_str()) == Some("wedge_diagnostics.rs")
                || test_only.contains(path)
            {
                continue;
            }
            let rel = path
                .strip_prefix(&root)
                .unwrap_or(path)
                .to_string_lossy()
                .replace('\\', "/");
            tracked_wrapper_calls += code.matches("spawn_blocking_tracked(").count();
            block_in_place_wrapper_calls += code.matches("block_in_place_tracked(").count();
            for spelling in BLOCKING_ENTRY_SPELLINGS {
                for (idx, _) in code.match_indices(spelling) {
                    let arg = balanced_argument(code, idx + spelling.len());
                    if !arg.contains("BlockingSlot::enter") {
                        *found
                            .entry((rel.clone(), (*spelling).to_string()))
                            .or_insert(0) += 1;
                    }
                }
            }
        }
        assert!(
            !test_only.is_empty(),
            "no out-of-line `#[cfg(test)] mod x;` file was resolved — the test-file \
             exclusion has stopped matching the tree and would now scan test files"
        );

        let allowed: BTreeMap<(String, String), usize> = UNTRACKED_BLOCKING_ALLOWLIST
            .iter()
            .map(|(p, s, n)| (((*p).to_string(), (*s).to_string()), *n))
            .collect();
        let mismatches: Vec<String> = found
            .keys()
            .chain(allowed.keys())
            .collect::<std::collections::BTreeSet<_>>()
            .into_iter()
            .filter_map(|key| {
                let got = found.get(key).copied().unwrap_or(0);
                let want = allowed.get(key).copied().unwrap_or(0);
                (got != want)
                    .then(|| format!("{} `{}`: found {got}, allowlist {want}", key.0, key.1))
            })
            .collect();
        assert!(
            mismatches.is_empty(),
            "untracked blocking call sites disagree with UNTRACKED_BLOCKING_ALLOWLIST:\n  {}\n\
             A body entered this way holds no BlockingSlot, so a pool thread inside it \
             reads as IDLE to resource_guard's graded thread reading. Fix the site: use \
             `crate::wedge_diagnostics::spawn_blocking_tracked` / `block_in_place_tracked` \
             (bin-crate files: `qontinui_runner_lib::wedge_diagnostics::…`), or bind \
             `let _slot = BlockingSlot::enter();` as the first statement inside the \
             closure. If a count went DOWN, shrink the allowlist to match — it is a \
             ratchet and may only shrink.",
            mismatches.join("\n  ")
        );
        // Positive floors, so a renamed wrapper or a scan of the wrong tree
        // cannot make the negative assertion above pass vacuously.
        assert!(
            tracked_wrapper_calls >= 300,
            "the scan found only {tracked_wrapper_calls} `spawn_blocking_tracked(` call \
             sites (≈389 when this floor was set); it has stopped seeing the real tree"
        );
        assert!(
            block_in_place_wrapper_calls >= 100,
            "the scan found only {block_in_place_wrapper_calls} `block_in_place_tracked(` \
             call sites (≈160 when this floor was set); it has stopped seeing the real tree"
        );
    }

    /// The scan's own classifier, on fixtures: a slot bound inside the argument
    /// is tracked, one bound OUTSIDE it (after the call) is not, and nested
    /// parens inside the argument do not end it early.
    #[test]
    fn the_balanced_argument_scan_classifies_tracked_and_untracked_sites() {
        let spelling = "tokio::task::spawn_blocking(";
        let tracked = squeezed_code(
            "tokio::task::spawn_blocking(move || { let _slot = BlockingSlot::enter(); f(g(1)) });",
        );
        let untracked = squeezed_code(
            "tokio::task::spawn_blocking(move || f(g(1))); let _slot = BlockingSlot::enter();",
        );
        let arg = |code: &str| {
            let idx = code.find(spelling).expect("fixture holds the spelling");
            balanced_argument(code, idx + spelling.len()).to_string()
        };
        assert!(arg(&tracked).contains("BlockingSlot::enter"));
        assert_eq!(arg(&untracked), "move||f(g(1))");
    }

    /// The test-module stripper removes test SPANS only: a production site
    /// placed AFTER an inline test module, and one after an out-of-line
    /// `mod tests;`, both stay in the scanned code — the shape `prod_part`'s
    /// cut-at-first-module hid in `mcp_api.rs`, `coord_mcp.rs`,
    /// `peer_user_guard/mod.rs` and `task_run_workflow_state.rs`.
    #[test]
    fn the_test_module_stripper_keeps_production_after_a_test_module() {
        let src = "fn a() {}\n\
                   #[cfg(test)]\nmod tests;\n\
                   #[cfg(test)]\nmod inline_tests {\n    fn t() { tokio::task::spawn_blocking(|| {}); }\n}\n\
                   #[cfg(test)]\n#[path = \"x_tests.rs\"]\nmod pathed;\n\
                   fn prod() { tokio::task::spawn_blocking(|| { g({1}) }); }\n";
        let (code, decls) = without_test_modules(&squeezed_code(src));
        assert_eq!(
            code.matches("spawn_blocking(").count(),
            1,
            "exactly the production site after the test modules survives: {code}"
        );
        assert!(code.contains("fnprod()"), "{code}");
        let (kept, _) = without_test_modules(&squeezed_code(
            "#[cfg(test)]\n#[derive(Default)]\nstruct S;\n#[cfg(test)]\nmod open {\n",
        ));
        assert!(
            kept.contains("#[derive(Default)]structS;"),
            "a non-module test item keeps its attributes: {kept}"
        );
        assert!(
            kept.contains("modopen{"),
            "an unbalanced test module is KEPT, never dropped to EOF: {kept}"
        );
        assert!(!code.contains("inline_tests"), "{code}");
        assert_eq!(
            decls,
            vec![
                ("tests".to_string(), None),
                ("pathed".to_string(), Some("x_tests.rs".to_string())),
            ]
        );
        let files = test_module_files(std::path::Path::new("/s/peer/mod.rs"), &decls);
        assert!(files.contains(&std::path::PathBuf::from("/s/peer/tests.rs")));
        assert!(files.contains(&std::path::PathBuf::from("/s/peer/x_tests.rs")));
        let files = test_module_files(std::path::Path::new("/s/foo.rs"), &decls[..1]);
        assert!(files.contains(&std::path::PathBuf::from("/s/foo/tests.rs")));
    }

    /// Every name a runtime in this crate is built with, read outside inline
    /// test modules: the `.thread_name("…")` literals, plus the literal of each
    /// `…_RUNTIME_THREAD: &str` constant. A `.thread_name(…)` that takes neither
    /// is allowed only in the files listed here, so a runtime whose name this
    /// scan cannot read fails instead of going missing.
    fn named_runtimes() -> std::collections::BTreeSet<String> {
        const CALL: &str = ".thread_name(";
        let mut names = std::collections::BTreeSet::new();
        let mut unread = std::collections::BTreeSet::new();
        for (path, text) in all_sources() {
            // This file builds no runtime; it only spells the markers.
            if path.file_name().and_then(|n| n.to_str()) == Some("wedge_diagnostics.rs") {
                continue;
            }
            let (code, _) = without_test_modules(&squeezed_code(&text));
            for marker in [CALL, "_RUNTIME_THREAD:&str="] {
                for (idx, _) in code.match_indices(marker) {
                    let rest = code.get(idx + marker.len()..).unwrap_or("");
                    match rest.strip_prefix('"').and_then(|r| r.split('"').next()) {
                        Some(name) => {
                            names.insert(name.to_string());
                        }
                        None => {
                            let file = path.file_name().unwrap_or_default();
                            unread.insert(file.to_string_lossy().into_owned());
                        }
                    }
                }
            }
        }
        // The refresher passes its `REFRESHER_RUNTIME_THREAD` in as a parameter;
        // the other two only build runtimes for their tests.
        let known = [
            "connection_driver_runtime_tests.rs",
            "device_jwt_refresher.rs",
            "ui_ping.rs",
        ];
        assert_eq!(
            unread.iter().map(String::as_str).collect::<Vec<_>>(),
            known,
            "a runtime is named by an expression this scan cannot read; name it with a \
             literal or a `…_RUNTIME_THREAD` constant"
        );
        names
    }

    /// [`OTHER_RUNTIME_LANES`] is EXCLUDED from the application runtime's
    /// in-flight figure, so a wrong name in it hides real load and a missing one
    /// makes an idle thread read as load. Hold it to the tree both ways.
    #[test]
    fn the_other_runtime_lanes_are_the_named_runtimes_minus_the_app_runtime() {
        let expected: std::collections::BTreeSet<String> = named_runtimes()
            .into_iter()
            .filter(|n| n != "app-rt" && n != "lag-test-rt" && !n.starts_with("qontinui-test-"))
            .collect();
        let listed: std::collections::BTreeSet<String> =
            OTHER_RUNTIME_LANES.iter().map(|n| n.to_string()).collect();
        assert_eq!(
            listed, expected,
            "OTHER_RUNTIME_LANES must name exactly the non-application runtimes"
        );
        assert!(
            !listed.contains("tokio-rt-worker"),
            "tokio's default name may be the application runtime's; it must count"
        );
    }

    /// The lane table has [`MAX_BLOCKING_LANES`] named lanes, and a lane is a
    /// spawning thread's NAME. The named-runtime count is a PROXY for the lane
    /// population, not a measurement of it: a `new_current_thread` runtime
    /// driven by `block_on` on a std thread charges that std thread's name
    /// (e.g. `agent-commands-fetch`, not `agentcmd-rt`), so the real
    /// population can exceed what this counts. It still catches the common
    /// way the table fills — another named runtime. A runtime
    /// past the cap shares the overflow lane, which the graded thread reading
    /// counts as APPLICATION-runtime load (strict, because its runtime is
    /// unknown), so a runtime past the cap would silently re-introduce the
    /// cross-runtime over-count [`OTHER_RUNTIME_LANES`] removed. Raise
    /// the cap with the runtime count; this pin is what says so.
    #[test]
    fn every_named_runtime_fits_the_lane_table() {
        let names = named_runtimes();
        assert!(
            names.len() >= 5,
            "found only {} `.thread_name(\"…\")` runtimes; the scan stopped seeing the tree",
            names.len()
        );
        // +1 for `tokio-rt-worker`, the default name of every unnamed runtime.
        assert!(
            names.len() + 1 <= MAX_BLOCKING_LANES,
            "{} named runtimes ({names:?}) plus `tokio-rt-worker` exceed \
             MAX_BLOCKING_LANES ({MAX_BLOCKING_LANES}); raise the cap",
            names.len()
        );
    }

    /// `block_in_place_tracked` must HOLD a slot across the
    /// `tokio::task::block_in_place` call — bound, and bound before it. Same
    /// `include_str!` technique as `the_public_spawn_wrapper_only_delegates`, so
    /// the compiler resolves the file and the pin cannot scan the wrong tree.
    #[test]
    fn block_in_place_tracked_holds_a_slot_across_the_block() {
        const SRC: &str = include_str!("wedge_diagnostics.rs");
        const SIGNATURE: &str = "pub fn block_in_place_tracked<F, R>(f: F) -> R";
        let src = prod_part(SRC);
        let start = src.find(SIGNATURE).unwrap_or_else(|| {
            panic!(
                "this pin could not find `{SIGNATURE}` in the production half of this \
                 module; if the wrapper was renamed, update this pin in the same change"
            )
        });
        let rest = src.get(start..).unwrap_or("");
        let body_end = rest
            .find("\n}\n")
            .expect("the wrapper's body must be closed at column 0");
        let body = squeezed_code(rest.get(..body_end).unwrap_or(""));
        assert!(
            (20..300).contains(&body.len()),
            "mis-parsed a {}-char wrapper: {body}",
            body.len()
        );
        let slot = body
            .find("let_slot=BlockingSlot::enter();")
            .unwrap_or_else(|| panic!("block_in_place_tracked binds no slot: {body}"));
        let call = body
            .find("tokio::task::block_in_place(f)")
            .unwrap_or_else(|| panic!("block_in_place_tracked no longer blocks in place: {body}"));
        assert!(
            slot < call,
            "the slot must be taken BEFORE the block, or the blocked worker runs \
             untracked: {body}"
        );
    }

    // ---- blocking-pool counter ----

    /// [`LANES`] is a PROCESS-GLOBAL static, so two of these tests running in
    /// parallel observe each other's slots and the before/after assertions race.
    /// Same discipline (and same reason) as `health_monitor`'s `SERIAL` guard
    /// around its global atomics.
    /// Poison-recovering, so a panicking test — and one of these panics ON
    /// PURPOSE — cannot cascade-fail the rest.
    static POOL_SERIAL: std::sync::Mutex<()> = std::sync::Mutex::new(());

    #[test]
    fn a_tracked_blocking_body_increments_and_decrements() {
        let _g = POOL_SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        let before = tracked_blocking_in_flight();
        {
            let _slot = BlockingSlot::enter();
            assert_eq!(tracked_blocking_in_flight(), before + 1);
        }
        assert_eq!(
            tracked_blocking_in_flight(),
            before,
            "the slot was not returned on drop"
        );
    }

    /// A panicking body must still give its slot back. Without the RAII guard
    /// the count would climb monotonically and eventually report a saturated
    /// pool that is not saturated — a false diagnosis of the exact condition
    /// this counter exists to report.
    #[test]
    fn a_panicking_blocking_body_still_returns_its_slot() {
        let _g = POOL_SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        let before = tracked_blocking_in_flight();
        let r = std::panic::catch_unwind(|| {
            let _slot = BlockingSlot::enter();
            panic!("boom");
        });
        assert!(r.is_err(), "the fixture must actually panic");
        assert_eq!(
            tracked_blocking_in_flight(),
            before,
            "a panicking body leaked its blocking-pool slot"
        );
    }

    // ---- lane accounting ----
    //
    // READ THIS BEFORE CHANGING THE ASSERTIONS BELOW.
    //
    // These use a PRIVATE `LaneTable`, never the process-global `LANES`, and that
    // is the whole point. Lanes are a fixed, first-come, never-released resource,
    // and under `cargo test` the names that claim them are the TEST names — so an
    // assertion against the global table is really an assertion about how many
    // other tests share this binary. Both tests here used to do exactly that, and
    // adding tests to an unrelated module reddened them with everything charged
    // to `<other-threads>`, blaming a PR that never touched threading
    // (qontinui/qontinui-runner#1447, which held #1448 and #1475 behind it).
    // `the_lane_assertions_run_against_the_table_they_are_given` is the guard
    // that keeps them honest.

    /// A lane table nothing else in this process shares, so its lanes are free no
    /// matter what the rest of the binary has registered.
    fn fresh_lane_table() -> &'static LaneTable {
        Box::leak(Box::new(LaneTable::new()))
    }

    /// Take a slot on `table`, charged to the calling thread's lane there.
    ///
    /// Must be held: [`BlockingSlot`] is itself `#[must_use]`, because a slot
    /// that is not HELD counts nothing, and a function returning it inherits
    /// that.
    fn enter_in(table: &'static LaneTable) -> BlockingSlot {
        BlockingSlot::enter_lane_in(table, table.lane_for_thread(&std::thread::current()))
    }

    /// A tracked body is charged to the lane of the thread that SPAWNED it, not
    /// the pool thread that ran it.
    ///
    /// That is the whole point of resolving the lane before the closure: a
    /// `new_current_thread` runtime's pool threads all carry tokio's default
    /// name, so charging at execution time would merge every such runtime into
    /// one indistinguishable bucket.
    ///
    /// The spawn runs on a thread this fixture NAMES, so the expected key is a
    /// constant of the fixture rather than whatever the harness happened to call
    /// the running thread.
    ///
    /// Neuter check: move `spawn_blocking_in_lane`'s `BlockingSlot::enter_lane_in`
    /// so the lane is resolved INSIDE the closure, and this fails with the body
    /// charged to `tokio-rt-worker` — tokio 1.50's default thread name, the one
    /// this module's [`TrackedBlockingBodies`] doc names. (The `by_spawning_thread`
    /// fixtures below still spell the older `tokio-runtime-worker`; they are
    /// arbitrary map KEYS chosen to exercise the serializer, not readings, so
    /// they are left alone rather than churned.)
    fn assert_a_body_is_charged_to_its_spawner(table: &'static LaneTable) {
        const SPAWNER: &str = "lane-fixture-spawner";
        let observed = std::thread::Builder::new()
            .name(SPAWNER.to_string())
            .spawn(move || {
                let rt = tokio::runtime::Builder::new_multi_thread()
                    .worker_threads(1)
                    .enable_all()
                    .build()
                    .expect("runtime");
                let before = table.in_flight();
                let (entered_tx, entered_rx) = std::sync::mpsc::channel::<usize>();
                let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
                // `rt.enter()` rather than `block_on(async { .. })`: an async
                // block whose value is itself a `JoinHandle` is the
                // `async_yields_async` lint, and the handle here is deliberately
                // NOT awaited yet — the point is to observe the counter while the
                // body is still running.
                let handle = {
                    let _guard = rt.enter();
                    spawn_blocking_tracked_in(table, move || {
                        let _ = entered_tx.send(table.in_flight());
                        let _ = release_rx.recv();
                    })
                };
                let seen = entered_rx
                    .recv_timeout(Duration::from_secs(10))
                    .expect("the body must run");
                let during = table.by_thread();
                let _ = release_tx.send(());
                rt.block_on(handle).expect("join");
                (before, seen, during, table.in_flight(), table.by_thread())
            })
            .expect("spawn the named fixture thread")
            .join()
            .expect("fixture thread");
        let (before, seen, during, after_total, after) = observed;

        assert_eq!(
            seen,
            before + 1,
            "the body did not hold a slot while it was executing"
        );
        assert_eq!(
            during.get(SPAWNER).copied(),
            Some(1),
            "the body was not charged to the thread that spawned it; lanes: {during:?}"
        );
        // Stronger than the assertion this replaces, which never checked that the
        // POOL thread's lane was empty. The table is private to this fixture, so
        // the only way another key appears is the defect the test exists to
        // catch: charging at execution time, on tokio's pool thread.
        assert!(
            during.keys().all(|k| k.as_str() == SPAWNER),
            "a lane other than the spawner's was charged; lanes: {during:?}"
        );
        assert_eq!(after_total, before);
        assert!(
            !after.contains_key(SPAWNER),
            "a finished body left its lane occupied; lanes: {after:?}"
        );
    }

    /// Two threads, two lanes. The defect this replaces was a single global
    /// counter summed across every runtime in the process and printed over ONE
    /// runtime's 512-slot ceiling — a reading that is false in both directions.
    fn assert_two_threads_land_in_two_lanes(table: &'static LaneTable) {
        let (entered_tx, entered_rx) = std::sync::mpsc::channel::<()>();
        let mut joins = Vec::new();
        let mut releases = Vec::new();
        for name in ["lane-fixture-alpha", "lane-fixture-beta"] {
            let entered = entered_tx.clone();
            // One release channel per fixture: an `mpsc::Receiver` is not
            // cloneable, and a shared one would let either thread take the other
            // thread's wake-up.
            let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
            releases.push(release_tx);
            joins.push(
                std::thread::Builder::new()
                    .name(name.to_string())
                    .spawn(move || {
                        let _slot = enter_in(table);
                        let _ = entered.send(());
                        let _ = release_rx.recv();
                    })
                    .expect("spawn a named fixture thread"),
            );
        }
        for _ in 0..2 {
            entered_rx
                .recv_timeout(Duration::from_secs(10))
                .expect("both fixture bodies must start");
        }

        let lanes = table.by_thread();
        assert_eq!(
            lanes.get("lane-fixture-alpha").copied(),
            Some(1),
            "lanes: {lanes:?}"
        );
        assert_eq!(
            lanes.get("lane-fixture-beta").copied(),
            Some(1),
            "lanes: {lanes:?}"
        );

        for r in &releases {
            let _ = r.send(());
        }
        for j in joins {
            j.join().expect("fixture thread");
        }
        let lanes = table.by_thread();
        assert!(
            !lanes.contains_key("lane-fixture-alpha"),
            "lanes: {lanes:?}"
        );
        assert!(!lanes.contains_key("lane-fixture-beta"), "lanes: {lanes:?}");
    }

    /// `POOL_SERIAL` here is NOT about the lanes — the table is private, so no
    /// other test can perturb it, and that independence is the point of the fix.
    /// It serialises against
    /// `spawn_blocking_tracked_blames_its_caller_not_this_module`, which swaps
    /// the PROCESS-GLOBAL panic hook: a fixture assertion firing while that hook
    /// is installed would be recorded as THAT test's observation, turning one
    /// failure into two misleading ones.
    #[test]
    fn spawn_blocking_tracked_counts_the_running_body() {
        let _g = POOL_SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        assert_a_body_is_charged_to_its_spawner(fresh_lane_table());
    }

    #[test]
    fn bodies_from_different_threads_land_in_different_lanes() {
        let _g = POOL_SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        assert_two_threads_land_in_two_lanes(fresh_lane_table());
    }

    /// The `ptr::eq` ROUTING in `lane_for_current_thread_in`: a private table is
    /// resolved against ITSELF, never against the global memo.
    ///
    /// **This is the third attempt at covering the memo arm, and the two it
    /// replaces are worth recording, because both READ as proof and were not.**
    ///
    /// The first asserted that the production wrapper charged the spawning
    /// thread's global lane, comparing lane INDEXES to stay immune to lane
    /// exhaustion. Withdrawn: on a saturated table the spawning thread and the
    /// pool thread both resolve to `OVERFLOW_LANE`, so it passes WITH the defect
    /// present — and with [`MAX_BLOCKING_LANES`] lanes and a suite this size, CI
    /// is plausibly always in that case. Illusory coverage exactly where it
    /// counted.
    ///
    /// The second asserted only that a thread's lane index was STABLE across
    /// repeated calls. Withdrawn as near-vacuous: idempotency follows from
    /// `register_lane` being deterministic per thread name plus `MY_LANE` being
    /// thread-local, and both hold with the memo DELETED outright — so it would
    /// have stayed green against the very thing it named. It also never checked
    /// WHICH index, so a memo storing a wrong-but-stable answer passed too.
    ///
    /// What this one pins is the single decision unique to the routing: resolving
    /// against an empty private table must register IN that table.
    ///
    /// **Which assertion is load-bearing, said plainly, because a future reader
    /// might otherwise "simplify" away the half doing the work — the same shape of
    /// mistake both withdrawn tests made.** `registered_names().len() == 1` is the
    /// guard: a leaked global memo registers NOTHING in the handed table, so that
    /// assertion fails deterministically whenever the routing is broken. The
    /// `lane == 0` check is a corroborating detail and is order-dependent in
    /// principle — an inverted `ptr::eq` could leak a global index that happens to
    /// BE 0 if this test's thread were the first to register in [`LANES`], and
    /// priming the memo first does not guarantee otherwise. So the deterministic
    /// assertion is made FIRST, and reports first.
    ///
    /// **No `POOL_SERIAL` here, unlike the other lane tests, and one consequence
    /// is worth naming rather than leaving as an apparent violation of this
    /// module's own warning.** It asserts on a private table plus its own thread's
    /// memo, so it races nothing on its own data. It does permanently consume one
    /// global lane for its own test-thread name, which is unavoidable for anything
    /// exercising the memo and is harmless precisely because — after this change —
    /// nothing asserts on a global lane NAME any more. The residual: it can run
    /// while `spawn_blocking_tracked_blames_its_caller_not_this_module` has the
    /// process-global panic hook installed, so a failure here could be recorded as
    /// that test's observation and redden two tests from one cause.
    ///
    /// Not covered, stated rather than implied: the memo's thread-TEARDOWN
    /// fallback — `current_thread_lane()` answering `OVERFLOW_LANE` instead of
    /// panicking once `MY_LANE` is already destroyed — is the one behaviour
    /// genuinely unique to the memo path, and it needs a TLS-destructor fixture
    /// that does not exist here.
    #[test]
    fn lane_resolution_routes_to_the_table_it_was_handed() {
        // Prime the GLOBAL memo for this thread FIRST, so a leaked memo would hand
        // back a global lane index instead of the private table's.
        let global_lane = current_thread_lane();
        let table = fresh_lane_table();
        let lane = lane_for_current_thread_in(table);

        // THE GUARD, asserted first: a leaked global memo registers nothing here.
        let names = table.registered_names();
        assert_eq!(
            names.len(),
            1,
            "resolution registered {names:?} in the table it was handed; a leaked \
             global memo registers NOTHING there, which is the defect this pins"
        );
        // Corroborating, and order-dependent in principle — see this test's doc.
        assert_eq!(
            lane, 0,
            "the first name resolved against an EMPTY private table must take lane \
             0, not {lane} (this thread's GLOBAL lane is {global_lane}) — the \
             routing has leaked the global memo across tables"
        );
    }

    /// `in_flight_excluding` drops the OTHER runtimes' lanes and nothing else: a
    /// body on `mcp-api-rt` must not make an idle `app-rt` thread read as load
    /// in `resource_guard`'s grading, while a body charged to a plain OS thread
    /// (which can only have gone to a pool it does not name) and an overflowed
    /// one are counted strict. Private table, named threads, so no other test's
    /// population can move the answer.
    #[test]
    fn in_flight_excluding_drops_only_the_other_runtimes_lanes() {
        let table = fresh_lane_table();
        let hold_on = |name: &str| {
            let (tx, rx) = std::sync::mpsc::channel::<()>();
            let (ready_tx, ready_rx) = std::sync::mpsc::channel::<()>();
            let handle = std::thread::Builder::new()
                .name(name.to_string())
                .spawn(move || {
                    let _slot = enter_in(table);
                    ready_tx.send(()).expect("test harness alive");
                    let _ = rx.recv();
                })
                .expect("spawn fixture thread");
            ready_rx.recv().expect("fixture took its slot");
            (tx, handle)
        };
        let app = hold_on("app-rt");
        let mcp = hold_on("mcp-api-rt");
        let os_thread = hold_on("policy-tenant-refresh");
        let _overflow = BlockingSlot::enter_lane_in(table, OVERFLOW_LANE);

        assert_eq!(table.in_flight(), 4, "all four bodies are in flight");
        assert_eq!(
            table.in_flight_excluding(OTHER_RUNTIME_LANES),
            3,
            "app-rt, the OS thread and overflow count; mcp-api-rt does not. lanes: {:?}",
            table.by_thread()
        );
        assert_eq!(
            table.in_flight_excluding(&[]),
            4,
            "nothing excluded is the all-lanes sum"
        );

        for (tx, handle) in [app, mcp, os_thread] {
            tx.send(()).expect("fixture alive");
            handle.join().expect("fixture thread");
        }
        assert_eq!(
            table.in_flight_excluding(OTHER_RUNTIME_LANES),
            1,
            "only the overflow slot remains"
        );
    }

    /// The MECHANISM behind the trap, pinned so the next reader does not have to
    /// re-derive it from a reddened PR: past [`MAX_BLOCKING_LANES`] distinct
    /// names, a further name gets no lane of its own and is reported under
    /// `<other-threads>`. This is the intended degradation — the total stays
    /// honest — and it is exactly why the assertions above must not read a table
    /// the rest of the binary can fill.
    #[test]
    fn a_saturated_lane_table_degrades_to_the_overflow_bucket() {
        let table = fresh_lane_table();
        for i in 0..MAX_BLOCKING_LANES {
            assert_eq!(
                table.register_lane(&format!("filler-{i}")),
                i,
                "each of the first {MAX_BLOCKING_LANES} distinct names must get its own lane"
            );
        }
        let late = table.register_lane("one-name-too-many");
        assert_eq!(
            late, OVERFLOW_LANE,
            "a name arriving past the lane count must land in the overflow lane"
        );
        let _slot = BlockingSlot::enter_lane_in(table, late);
        let lanes = table.by_thread();
        assert_eq!(
            lanes.get(OVERFLOW_LANE_NAME).copied(),
            Some(1),
            "lanes: {lanes:?}"
        );
        assert!(
            !lanes.contains_key("one-name-too-many"),
            "a name with no lane of its own must not appear as a key; lanes: {lanes:?}"
        );
    }

    /// **REGRESSION GUARD — adding an unrelated test must not redden this lane.**
    ///
    /// The trap was that these assertions read PROCESS-GLOBAL state, so the rest
    /// of the binary's test population decided their verdict. The structural fix
    /// is that each assertion runs against a table it is HANDED; this is the
    /// canary that the fix stays in place. It proves each fixture actually used
    /// the table it was given, so if anyone re-points them at [`LANES`] — or back
    /// at `std::thread::current().name()` — the handed table stays pristine and
    /// THIS test goes red while the two tests above still pass.
    ///
    /// Deliberately NOT written by saturating the real global table. That would
    /// be a more literal simulation of "a PR added tests", but the saturation is
    /// PERMANENT (the names are `OnceLock`s, never released) and this suite runs
    /// multi-threaded, so it would leave a process-global side effect for every
    /// later test in the binary and rest on a hand audit that none of them reads
    /// a global lane name — a fresh instance of the very class of defect this
    /// change exists to remove. The canary below proves the same property and
    /// touches no shared state. The empirical form of the demonstration (add
    /// throwaway tests to this binary, watch the lane stay green) belongs in the
    /// change's verification record, not in a permanent test.
    #[test]
    fn the_lane_assertions_run_against_the_table_they_are_given() {
        let _g = POOL_SERIAL.lock().unwrap_or_else(|e| e.into_inner());

        let spawner_table = fresh_lane_table();
        assert_a_body_is_charged_to_its_spawner(spawner_table);
        assert!(
            spawner_table
                .registered_names()
                .iter()
                .any(|n| n == "lane-fixture-spawner"),
            "the spawner fixture registered nothing of its own in the table it was \
             handed (names: {:?}) — so it is asserting against some OTHER table, \
             which is exactly the trap this module exists to keep closed",
            spawner_table.registered_names()
        );

        let pair_table = fresh_lane_table();
        assert_two_threads_land_in_two_lanes(pair_table);
        let names = pair_table.registered_names();
        assert!(
            names.iter().any(|n| n == "lane-fixture-alpha")
                && names.iter().any(|n| n == "lane-fixture-beta"),
            "the two-thread fixture registered {names:?} in the table it was handed, \
             not its own lane names — so it is asserting against some OTHER table"
        );
    }

    /// `#[track_caller]` must actually PROPAGATE, not merely be written down.
    ///
    /// `tokio::task::spawn_blocking` carries the attribute, so without it on the
    /// wrapper every one of this crate's several hundred call sites reports this
    /// file's line in the "there is no reactor running" panic — losing the one
    /// datum that identifies the real site. Asserting on the recorded panic
    /// LOCATION is the only way to prove the chain holds; a source-level check
    /// that the attribute is present would pass even if tokio dropped its own.
    ///
    /// Neuter check: delete `#[track_caller]` from `spawn_blocking_tracked` and
    /// this fails with the wrapper's own line number.
    #[test]
    fn spawn_blocking_tracked_blames_its_caller_not_this_module() {
        let _g = POOL_SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        let seen: std::sync::Arc<std::sync::Mutex<Option<(String, u32)>>> =
            std::sync::Arc::new(std::sync::Mutex::new(None));
        let sink = seen.clone();
        let previous = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| {
            if let Some(loc) = info.location() {
                // Only OUR panic: another test panicking on purpose in a
                // different file must not overwrite the observation.
                if loc.file().ends_with("wedge_diagnostics.rs") {
                    *sink.lock().unwrap_or_else(|e| e.into_inner()) =
                        Some((loc.file().to_string(), loc.line()));
                }
            }
        }));

        // No runtime is entered here, so `spawn_blocking` panics with
        // "there is no reactor running".
        let call_line = line!() + 2;
        let caught = std::panic::catch_unwind(|| {
            spawn_blocking_tracked(|| ());
        });
        std::panic::set_hook(previous);

        assert!(caught.is_err(), "the fixture must actually panic");
        let (file, line) = seen
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
            .expect("the panic hook recorded no location");
        assert!(
            file.ends_with("wedge_diagnostics.rs"),
            "unexpected panic file {file}"
        );
        assert_eq!(
            line, call_line,
            "the panic was blamed on line {line} instead of the CALL SITE at line \
             {call_line} — #[track_caller] is not propagating, so all of this crate's \
             spawn_blocking_tracked call sites would report this module's line instead \
             of their own"
        );
    }

    #[test]
    fn the_per_runtime_capacity_is_tokios_documented_default() {
        assert_eq!(per_runtime_blocking_pool_capacity(), 512);
    }

    /// Past [`MAX_BLOCKING_LANES`] distinct names the breakdown degrades into an
    /// explicit `<other-threads>` bucket — it never silently drops a body, which
    /// would understate exactly the pressure the record exists to show.
    #[test]
    fn the_overflow_lane_keeps_the_total_honest() {
        let _g = POOL_SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        let before = tracked_blocking_in_flight();
        let slots: Vec<BlockingSlot> = (0..3)
            .map(|_| BlockingSlot::enter_lane(OVERFLOW_LANE))
            .collect();
        assert_eq!(tracked_blocking_in_flight(), before + 3);
        let lanes = tracked_blocking_by_thread();
        assert!(
            lanes.get(OVERFLOW_LANE_NAME).copied().unwrap_or(0) >= 3,
            "the overflow bucket did not report its bodies: {lanes:?}"
        );
        drop(slots);
        assert_eq!(tracked_blocking_in_flight(), before);
    }

    // ---- the record's wire shape (pure: no threads, no clock) ----

    fn fixture_record() -> WedgeDiagnosticRecord {
        WedgeDiagnosticRecord {
            ts: "2026-08-30T12:00:00+00:00".to_string(),
            pid: 4242,
            event: "escalate",
            consecutive_failures: 3,
            unresponsive_for_secs: 4093,
            unresponsive_for_ms: 4_093_500,
            // Deliberately the incident's own shape: a saturated Tauri pool
            // AND a second runtime holding bodies of its own. Under the old
            // single-counter/single-ceiling schema this rendered as
            // `{"in_flight":512,"capacity":512}` — a number that is simply not
            // true of either pool.
            tracked_blocking_bodies: TrackedBlockingBodies {
                what: TRACKED_BLOCKING_WHAT,
                tracked_in_flight_all_runtimes: 552,
                by_spawning_thread: BTreeMap::from([
                    ("fleet-pub-rt".to_string(), 40),
                    ("tokio-runtime-worker".to_string(), 512),
                ]),
                per_runtime_pool_capacity_default: 512,
                untracked_pool_consumers: UNTRACKED_POOL_CONSUMERS,
            },
            threads: Captured::Value(ThreadCensus {
                total: 540,
                by_wait_reason: BTreeMap::from([
                    ("Executive".to_string(), 12),
                    ("UserRequest".to_string(), 528),
                ]),
            }),
            ui_thread: Captured::Value(UiThreadState {
                os_thread_id: 7104,
                state: "Waiting",
                wait_reason: "WrUserRequest",
                user_time_ms: 1234,
                kernel_time_ms: 56,
                context_switches: 789,
            }),
            children: Captured::Value(ChildCensus {
                total: 324,
                by_name: BTreeMap::from([("git.exe".to_string(), 324)]),
                oldest: vec![ChildProcess {
                    pid: 9001,
                    name: "git.exe".to_string(),
                    elapsed_secs: 4000,
                    cpu_percent: 0.0,
                }],
            }),
            threads_by_name_and_wait: None,
            runtime: None,
            running_command: None,
            detector: "backend_wedged",
        }
    }

    #[test]
    fn the_joint_tally_separates_workers_from_the_blocking_pool_of_one_name() {
        let row = |tid: u64, name: &str, wait: &'static str| ThreadRow {
            tid,
            name: name.to_string(),
            wait,
        };
        let rows = vec![
            row(1, "app-rt", "WrPushLock"),
            row(2, "app-rt", "WrPushLock"),
            row(3, "app-rt", "WrQueue"),
            row(4, "mcp-api-rt", "UserRequest"),
        ];
        let workers = std::collections::HashSet::from([1u64, 2]);
        let t = tally_by_name_and_wait(&rows, &workers);
        assert_eq!(t["app-rt [worker]"]["WrPushLock"], 2);
        assert_eq!(
            t["app-rt"]["WrQueue"], 1,
            "a non-worker app-rt thread is the blocking pool"
        );
        assert_eq!(t["mcp-api-rt"]["UserRequest"], 1);
        assert!(!t.contains_key("mcp-api-rt [worker]"));
    }

    #[test]
    fn the_joint_tally_is_absent_from_every_ordinary_record() {
        let line = render_record(&fixture_record());
        assert!(
            !line.contains("threads_by_name_and_wait"),
            "the tally is written only by the runtime_starved capture: {line}"
        );
        let v: serde_json::Value = serde_json::from_str(line.trim_end()).expect("valid JSON");
        assert!(
            v.get("runtime").is_none(),
            "`runtime` is written only by the runtime_starved capture: {line}"
        );
    }

    #[test]
    fn a_record_names_the_command_that_was_running_and_only_then() {
        let mut record = fixture_record();
        let line = render_record(&record);
        assert!(!line.contains("running_command"), "{line}");
        record.running_command = Some(crate::command_lane::RunningCommand {
            command: "terminal_session_list_history".to_string(),
            running_ms: 13_000,
        });
        let v: serde_json::Value = serde_json::from_str(&render_record(&record)).unwrap();
        assert_eq!(
            v["running_command"],
            serde_json::json!({ "command": "terminal_session_list_history", "runningMs": 13_000 })
        );
    }

    #[test]
    fn a_runtime_starved_record_names_the_runtime_that_starved() {
        let mut record = fixture_record();
        record.event = "runtime_starved";
        record.runtime = Some("app-rt");
        let line = render_record(&record);
        let v: serde_json::Value = serde_json::from_str(line.trim_end()).expect("valid JSON");
        assert_eq!(v["runtime"], "app-rt", "{line}");
    }

    #[test]
    fn the_record_is_one_json_object_per_line() {
        let line = render_record(&fixture_record());
        assert!(
            line.ends_with('\n'),
            "JSONL lines must be newline-terminated"
        );
        assert_eq!(line.matches('\n').count(), 1, "no embedded newlines");
        let v: serde_json::Value = serde_json::from_str(line.trim_end()).expect("valid JSON");
        assert_eq!(v["pid"], 4242);
        assert_eq!(v["event"], "escalate");
        assert_eq!(v["consecutive_failures"], 3);
        assert_eq!(v["unresponsive_for_secs"], 4093);
        assert_eq!(
            v["tracked_blocking_bodies"]["tracked_in_flight_all_runtimes"],
            552
        );
        assert_eq!(
            v["tracked_blocking_bodies"]["by_spawning_thread"]["tokio-runtime-worker"],
            512
        );
        assert_eq!(
            v["tracked_blocking_bodies"]["by_spawning_thread"]["fleet-pub-rt"],
            40
        );
        assert_eq!(
            v["tracked_blocking_bodies"]["per_runtime_pool_capacity_default"],
            512
        );
        assert_eq!(v["threads"]["total"], 540);
        assert_eq!(v["threads"]["by_wait_reason"]["UserRequest"], 528);
        assert_eq!(v["ui_thread"]["os_thread_id"], 7104);
        assert_eq!(v["ui_thread"]["wait_reason"], "WrUserRequest");
        assert_eq!(v["children"]["total"], 324);
        assert_eq!(v["children"]["oldest"][0]["pid"], 9001);
    }

    /// The exact wire bytes. This file is an append-only evidence sink that
    /// outlives the process and will be read by tools and by humans years after
    /// the incident, so the field names and their order are a contract, not an
    /// implementation detail — pinned here rather than left to whatever the
    /// struct definition happens to say next month.
    #[test]
    fn the_wire_format_is_pinned() {
        // The two self-describing fields are spliced in from their constants
        // rather than retyped: pinning the PROSE here would make every wording
        // fix a two-file edit, while pinning the field names and their ORDER —
        // which is what a downstream reader or tool binds to — is the contract
        // that actually matters.
        let what = serde_json::to_string(TRACKED_BLOCKING_WHAT).expect("what");
        let untracked = serde_json::to_string(UNTRACKED_POOL_CONSUMERS).expect("untracked");
        let expected = String::new()
            + r#"{"ts":"2026-08-30T12:00:00+00:00","pid":4242,"event":"escalate","#
            + r#""consecutive_failures":3,"unresponsive_for_secs":4093,"#
            + r#""unresponsive_for_ms":4093500,"#
            + r#""tracked_blocking_bodies":{"what":"#
            + &what
            + r#","tracked_in_flight_all_runtimes":552,"#
            + r#""by_spawning_thread":{"fleet-pub-rt":40,"tokio-runtime-worker":512},"#
            + r#""per_runtime_pool_capacity_default":512,"untracked_pool_consumers":"#
            + &untracked
            + r#"},"#
            + r#""threads":{"total":540,"by_wait_reason":{"Executive":12,"UserRequest":528}},"#
            + r#""ui_thread":{"os_thread_id":7104,"state":"Waiting","wait_reason":"WrUserRequest","#
            + r#""user_time_ms":1234,"kernel_time_ms":56,"context_switches":789},"#
            + r#""children":{"total":324,"by_name":{"git.exe":324},"#
            + r#""oldest":[{"pid":9001,"name":"git.exe","elapsed_secs":4000,"#
            + r#""cpu_percent":0.0}]},"detector":"backend_wedged"}"#
            + "\n";
        assert_eq!(render_record(&fixture_record()), expected);
    }

    /// **The headline number must not be readable as pool occupancy.**
    ///
    /// The finding this pins: one process-global counter printed as
    /// `{"in_flight":N,"capacity":512}` invited two false conclusions during an
    /// incident — `472/512` reads as a healthy pool when 40 of those bodies
    /// belong to a *different* runtime and the Tauri pool is actually full, and
    /// `550/512` reads as an impossible over-saturation when it is two healthy
    /// pools summed. Both are gone only if the wire says what the number is, so
    /// the wire is what is asserted here.
    #[test]
    fn the_record_cannot_be_read_as_single_pool_occupancy() {
        let v: serde_json::Value =
            serde_json::from_str(render_record(&fixture_record()).trim_end()).expect("valid JSON");
        let b = &v["tracked_blocking_bodies"];

        // The old, misleading field names must not come back.
        assert!(
            v.get("blocking_pool").is_none(),
            "the ambiguous `blocking_pool` object is back on the wire"
        );
        assert!(
            b.get("in_flight").is_none() && b.get("capacity").is_none(),
            "`in_flight`/`capacity` invite exactly the N-over-512 misreading"
        );

        // The record states its own limits, in the record.
        let what = b["what"].as_str().expect("the record must describe itself");
        assert!(
            what.contains("lower bound"),
            "the record does not say it is a lower bound: {what}"
        );
        assert!(
            what.contains("EVERY tokio runtime"),
            "the record does not say the total spans runtimes: {what}"
        );

        // The `tokio::fs` blind spot is named, not left to be inferred.
        let untracked: Vec<&str> = b["untracked_pool_consumers"]
            .as_array()
            .expect("untracked_pool_consumers must be a list")
            .iter()
            .map(|c| c.as_str().expect("a string"))
            .collect();
        assert!(
            untracked.iter().any(|c| c.contains("tokio::fs")),
            "the tokio::fs blind spot is not disclosed: {untracked:?}"
        );
        assert!(
            untracked.iter().any(|c| c.contains("tokio::process")),
            "the tokio::process blind spot is not disclosed: {untracked:?}"
        );

        // The capacity that IS on the wire is per-runtime, and each lane — not
        // the total — is what it bounds.
        assert_eq!(b["per_runtime_pool_capacity_default"], 512);
        assert!(
            b["tracked_in_flight_all_runtimes"].as_u64().unwrap()
                > b["per_runtime_pool_capacity_default"].as_u64().unwrap(),
            "the fixture is meant to exercise a cross-runtime total that EXCEEDS one \
             pool's ceiling — the reading that used to be an impossible `550/512`"
        );
    }

    /// An unavailable field must read as a bare reason string, never as an
    /// empty census — "we could not look" and "there was nothing there" are
    /// different findings and the record must not conflate them.
    #[test]
    fn an_unavailable_field_serializes_as_its_reason_string() {
        let mut r = fixture_record();
        r.threads = Captured::Unavailable("timed_out");
        r.children = Captured::Unavailable("unsupported_platform");
        let v: serde_json::Value =
            serde_json::from_str(render_record(&r).trim_end()).expect("valid JSON");
        assert_eq!(v["threads"], "timed_out");
        assert_eq!(v["children"], "unsupported_platform");
    }

    /// A record with a 300+ child population must still be one readable line.
    #[test]
    fn a_huge_child_population_stays_a_bounded_line() {
        let mut by_name = BTreeMap::new();
        let mut oldest = Vec::new();
        for i in 0..400u32 {
            by_name.insert(format!("child-{i}.exe"), 1);
            oldest.push(ChildProcess {
                pid: i,
                name: format!("child-{i}.exe"),
                elapsed_secs: i as u64,
                cpu_percent: 0.0,
            });
        }
        let by_name = cap_tally(by_name, MAX_CHILD_NAMES);
        oldest.truncate(MAX_CHILDREN_LISTED);
        let mut r = fixture_record();
        r.children = Captured::Value(ChildCensus {
            total: 400,
            by_name,
            oldest,
        });
        let line = render_record(&r);
        assert!(
            line.len() < 4096,
            "a 400-child record rendered {} bytes — the caps are not holding",
            line.len()
        );
        let v: serde_json::Value = serde_json::from_str(line.trim_end()).expect("valid JSON");
        assert_eq!(
            v["children"]["total"], 400,
            "the full population must survive as a total even when the list is capped"
        );
    }

    #[test]
    fn cap_tally_keeps_the_most_frequent_deterministically() {
        let t = BTreeMap::from([
            ("a".to_string(), 1),
            ("b".to_string(), 9),
            ("c".to_string(), 5),
        ]);
        assert_eq!(
            cap_tally(t, 2),
            BTreeMap::from([("b".to_string(), 9), ("c".to_string(), 5)])
        );
    }

    // ---- retention policy (pure: a fake listing) ----

    #[test]
    fn retention_keeps_the_newest_fourteen_and_nothing_else() {
        let mut names: Vec<String> = (1..=20)
            .map(|d| diagnostics_file_name(&format!("2026-08-{d:02}")))
            .collect();
        // Unrelated siblings in the same dev-logs dir must never be touched.
        names.push("qontinui-runner.log.2026-08-30".to_string());
        names.push("wedge-incidents.log".to_string());
        names.push("wedge-diagnostics.jsonl.bak".to_string());

        let pruned = files_to_prune(&names, DIAGNOSTICS_MAX_FILES);
        assert_eq!(pruned.len(), 6, "20 dated files minus a 14-file window");
        assert_eq!(pruned[0], diagnostics_file_name("2026-08-01"));
        assert_eq!(pruned[5], diagnostics_file_name("2026-08-06"));
        for p in &pruned {
            assert!(
                p.starts_with(DIAGNOSTICS_PREFIX),
                "retention reached outside its own sink: {p}"
            );
        }
        assert!(!pruned.iter().any(|p| p.ends_with(".bak")));
    }

    #[test]
    fn retention_is_a_no_op_below_the_window() {
        let names: Vec<String> = (1..=14)
            .map(|d| diagnostics_file_name(&format!("2026-08-{d:02}")))
            .collect();
        assert!(files_to_prune(&names, DIAGNOSTICS_MAX_FILES).is_empty());
    }

    #[test]
    fn only_our_own_rolled_files_are_recognised() {
        assert!(is_diagnostics_file("wedge-diagnostics.jsonl"));
        assert!(is_diagnostics_file("wedge-diagnostics.jsonl.2026-08-30"));
        assert!(!is_diagnostics_file("wedge-diagnostics.jsonl.bak"));
        assert!(!is_diagnostics_file("wedge-diagnostics.jsonl.old"));
        assert!(!is_diagnostics_file("qontinui-runner.log.2026-08-30"));
    }

    #[test]
    fn retention_actually_unlinks_on_disk() {
        let tmp = tempfile::tempdir().expect("tempdir");
        for d in 1..=20 {
            std::fs::write(
                tmp.path()
                    .join(diagnostics_file_name(&format!("2026-08-{d:02}"))),
                b"{}\n",
            )
            .expect("write");
        }
        std::fs::write(tmp.path().join("qontinui-runner.log.2026-08-01"), b"x").expect("write");

        let mut rig = WedgeDiagnostics::with_capturer(
            tmp.path().to_path_buf(),
            "ui_thread_wedged",
            BoundedCapturer::with_runner(Duration::from_millis(50), |s| match s {
                CaptureStep::Threads => StepOutput::Threads(None),
                CaptureStep::UiThread => StepOutput::UiThread(Err("ui_thread_not_identified")),
                CaptureStep::Children => StepOutput::Children(None),
            }),
        );
        rig.append("2026-08-21", "{\"x\":1}\n");

        let remaining: Vec<String> = std::fs::read_dir(tmp.path())
            .expect("read_dir")
            .flatten()
            .filter_map(|e| e.file_name().to_str().map(|s| s.to_string()))
            .filter(|n| is_diagnostics_file(n))
            .collect();
        assert_eq!(
            remaining.len(),
            DIAGNOSTICS_MAX_FILES,
            "retention did not hold: {remaining:?}"
        );
        assert!(
            tmp.path().join("qontinui-runner.log.2026-08-01").exists(),
            "retention deleted a file it did not write"
        );
        assert!(tmp
            .path()
            .join(diagnostics_file_name("2026-08-21"))
            .exists());
    }

    // ---- bounded capture ----

    /// The load-bearing bound. A census that hangs must yield `"timed_out"`
    /// within budget rather than parking the one thread whose job is to survive
    /// a parked runtime.
    ///
    /// Neuter check: replace `recv_timeout` with `recv` in
    /// `BoundedCapturer::capture` and this test hangs instead of failing —
    /// which is precisely the production failure it is guarding against.
    #[test]
    fn a_hanging_capture_step_times_out_within_budget() {
        let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
        let mut cap = BoundedCapturer::with_runner(Duration::from_millis(200), move |s| {
            let _ = release_rx.recv();
            match s {
                CaptureStep::Threads => StepOutput::Threads(None),
                CaptureStep::UiThread => StepOutput::UiThread(Err("ui_thread_not_identified")),
                CaptureStep::Children => StepOutput::Children(None),
            }
        });

        let started = std::time::Instant::now();
        assert_eq!(cap.capture(CaptureStep::Threads), Err("timed_out"));
        // The SECOND call must be instant: the worker still owes an answer, so
        // re-queueing onto it would cost the deadline again on every
        // escalation, and (if the worker were per-capture) leak a thread each
        // time. This is the `LivezProber` trap, copied.
        assert_eq!(cap.capture(CaptureStep::Children), Err("timed_out"));
        let elapsed = started.elapsed();
        assert!(
            elapsed < Duration::from_millis(900),
            "two capture steps against a hung worker took {elapsed:?} — the second re-waited \
             the full deadline instead of reporting immediately"
        );
        let _ = release_tx.send(());
    }

    /// A record built against a hung capturer is still a valid, complete record
    /// — every field present, the unavailable ones naming why.
    #[test]
    #[expect(
        clippy::string_slice,
        reason = "legacy str byte slice — migrate to str::get / char_indices / str_utils::truncate_str; plan 2026-09-14-runner-str-byte-slice-class-has-no-lint-gate"
    )]
    fn a_timed_out_capture_still_produces_a_complete_record() {
        let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
        let tmp = tempfile::tempdir().expect("tempdir");
        let mut rig = WedgeDiagnostics::with_capturer(
            tmp.path().to_path_buf(),
            "ui_thread_wedged",
            BoundedCapturer::with_runner(Duration::from_millis(150), move |s| {
                let _ = release_rx.recv();
                match s {
                    CaptureStep::Threads => StepOutput::Threads(None),
                    CaptureStep::UiThread => StepOutput::UiThread(Err("ui_thread_not_identified")),
                    CaptureStep::Children => StepOutput::Children(None),
                }
            }),
        );
        let started = std::time::Instant::now();
        rig.capture_and_append("escalate", 63, Duration::from_secs(4093));
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "the capture path blocked the caller for {:?}",
            started.elapsed()
        );

        let day = chrono::Utc::now().to_rfc3339()[..10].to_string();
        let body = std::fs::read_to_string(diagnostics_path(tmp.path(), &day)).expect("record");
        let v: serde_json::Value =
            serde_json::from_str(body.trim_end()).expect("a valid JSONL record");
        assert_eq!(v["threads"], "timed_out");
        assert_eq!(v["ui_thread"], "timed_out");
        assert_eq!(v["children"], "timed_out");
        assert_eq!(v["detector"], "ui_thread_wedged");
        assert_eq!(v["consecutive_failures"], 63);
        assert_eq!(
            v["unresponsive_for_secs"], 4093,
            "the Phase-3 elapsed must survive into the diagnostic record"
        );
        let _ = release_tx.send(());
    }

    /// A capturer whose worker answers normally produces values, and the record
    /// lands in the day-stamped file the record's own timestamp names.
    #[test]
    #[expect(
        clippy::string_slice,
        reason = "legacy str byte slice — migrate to str::get / char_indices / str_utils::truncate_str; plan 2026-09-14-runner-str-byte-slice-class-has-no-lint-gate"
    )]
    fn a_healthy_capture_lands_a_value_record_in_the_days_file() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let mut rig = WedgeDiagnostics::with_capturer(
            tmp.path().to_path_buf(),
            "ui_thread_wedged",
            BoundedCapturer::with_runner(Duration::from_secs(2), |s| match s {
                CaptureStep::Threads => StepOutput::Threads(Some(ThreadCensus {
                    total: 7,
                    by_wait_reason: BTreeMap::from([("UserRequest".to_string(), 7)]),
                })),
                CaptureStep::UiThread => StepOutput::UiThread(Ok(UiThreadState {
                    os_thread_id: 4242,
                    state: "Waiting",
                    wait_reason: "UserRequest",
                    user_time_ms: 10,
                    kernel_time_ms: 2,
                    context_switches: 30,
                })),
                CaptureStep::Children => StepOutput::Children(Some(ChildCensus {
                    total: 2,
                    by_name: BTreeMap::from([("git".to_string(), 2)]),
                    oldest: vec![],
                })),
            }),
        );
        rig.capture_and_append("re-escalate", 123, Duration::from_secs(600));

        let day = chrono::Utc::now().to_rfc3339()[..10].to_string();
        let body = std::fs::read_to_string(diagnostics_path(tmp.path(), &day)).expect("record");
        let v: serde_json::Value = serde_json::from_str(body.trim_end()).expect("valid JSONL");
        assert_eq!(v["event"], "re-escalate");
        assert_eq!(v["threads"]["total"], 7);
        assert_eq!(v["ui_thread"]["os_thread_id"], 4242);
        assert_eq!(v["ui_thread"]["state"], "Waiting");
        assert_eq!(v["children"]["total"], 2);

        // A second escalation appends rather than truncating.
        rig.capture_and_append("re-escalate", 183, Duration::from_secs(900));
        let body = std::fs::read_to_string(diagnostics_path(tmp.path(), &day)).expect("record");
        assert_eq!(body.lines().count(), 2, "the sink must be append-only");
    }

    /// A healthy round trip returns the step's OWN output, and a `None` census
    /// comes back as a value the caller can name a reason for — never as a
    /// timeout, which would be a different finding.
    #[test]
    fn a_round_trip_returns_the_steps_own_output() {
        let mut cap = BoundedCapturer::with_runner(Duration::from_secs(30), |s| match s {
            CaptureStep::Threads => StepOutput::Threads(None),
            CaptureStep::UiThread => StepOutput::UiThread(Err("ui_thread_not_found")),
            CaptureStep::Children => StepOutput::Children(Some(ChildCensus {
                total: 0,
                by_name: BTreeMap::new(),
                oldest: vec![],
            })),
        });
        assert_eq!(
            cap.capture(CaptureStep::Threads),
            Ok(StepOutput::Threads(None))
        );
        assert!(matches!(
            cap.capture(CaptureStep::Children),
            Ok(StepOutput::Children(Some(_)))
        ));
        // A reason the step itself returned comes back as that reason, never as
        // a timeout.
        assert_eq!(
            cap.capture(CaptureStep::UiThread),
            Ok(StepOutput::UiThread(Err("ui_thread_not_found")))
        );
    }

    #[test]
    fn thread_state_names_are_the_kernels() {
        assert_eq!(thread_state_name(2), "Running");
        assert_eq!(thread_state_name(5), "Waiting");
        assert_eq!(thread_state_name(9), "WaitingForProcessInSwap");
        assert_eq!(thread_state_name(42), "UnknownThreadState");
    }

    /// The native arm finds a thread it was pointed at in THIS process — the
    /// test thread itself stands in for the UI thread.
    #[test]
    #[cfg_attr(
        not(target_os = "windows"),
        ignore = "the UI thread is a Win32 concept"
    )]
    fn the_ui_thread_step_reads_an_identified_thread_of_this_process() {
        #[cfg(target_os = "windows")]
        {
            let me = unsafe { windows_sys::Win32::System::Threading::GetCurrentThreadId() };
            let state = windows_thread_census::thread_state(me).expect("own thread found");
            assert_eq!(state.os_thread_id, me);
            // This thread is executing the enumeration, so it is not Waiting.
            assert_ne!(state.state, "Waiting", "{state:?}");
            assert_eq!(
                windows_thread_census::thread_state(u32::MAX - 3),
                Err("ui_thread_not_found")
            );
        }
    }

    // ---- native census: it must produce plausible values for THIS process ----

    #[test]
    #[cfg_attr(
        not(any(target_os = "linux", target_os = "windows")),
        ignore = "no per-thread enumeration on this platform"
    )]
    fn the_thread_census_sees_this_test_process() {
        let c = capture_thread_census().expect("a native thread census");
        assert!(c.total >= 1, "a live process has at least one thread");
        assert!(
            !c.by_wait_reason.is_empty(),
            "the census produced no wait-reason buckets"
        );
        let summed: usize = c.by_wait_reason.values().sum();
        assert_eq!(
            summed, c.total,
            "the histogram must account for every thread it counted"
        );
    }

    // ---- thread-NAME census (plan 2026-09-21-runner-blocking-pool-ratchets…) ----

    fn rows(names: &[&str]) -> Vec<(String, usize)> {
        collapse_thread_names(names.iter().copied())
            .into_iter()
            .map(|r| (r.name, r.count))
            .collect()
    }

    /// A trailing hex or decimal id collapses onto `<prefix>-*`; the runtime
    /// names and a `notify-rs` loop stay whole.
    #[test]
    fn collapse_folds_id_suffixes_and_leaves_runtime_names_alone() {
        let got = rows(&[
            "terminal-reader-3f2a",
            "terminal-reader-0b1c",
            "terminal-waiter-17",
            "terminal-waiter-3",
            "tokio-rt-worker",
            "tokio-rt-worker",
            "app-rt",
            "mcp-api-rt",
            "notify-rs windows loop",
        ]);
        assert_eq!(
            got,
            vec![
                ("terminal-reader-*".to_string(), 2),
                ("terminal-waiter-*".to_string(), 2),
                ("tokio-rt-worker".to_string(), 2),
                ("app-rt".to_string(), 1),
                ("mcp-api-rt".to_string(), 1),
                ("notify-rs windows loop".to_string(), 1),
            ]
        );
    }

    /// Ordering is count DESCENDING, then name ASCENDING — deterministic for a
    /// given multiset, and the biggest family is always row 0.
    #[test]
    fn collapse_orders_by_count_then_name() {
        let got = rows(&["zeta", "alpha", "beta", "beta", "alpha"]);
        assert_eq!(
            got,
            vec![
                ("alpha".to_string(), 2),
                ("beta".to_string(), 2),
                ("zeta".to_string(), 1),
            ]
        );
    }

    /// Fifteen distinct names in, exactly twelve rows out — the twelve with
    /// the highest counts.
    #[test]
    fn collapse_truncates_to_twelve_rows() {
        let mut names: Vec<String> = Vec::new();
        for i in 0..15 {
            // `family-i` repeated (i + 1) times, so the counts are distinct
            // and the cut is unambiguous: families 3..15 survive, 0..2 do not.
            for _ in 0..=i {
                names.push(format!("family{i}-worker"));
            }
        }
        let got = collapse_thread_names(names.iter().map(String::as_str));
        assert_eq!(got.len(), MAX_THREAD_NAME_ROWS);
        assert_eq!(got[0].name, "family14-worker");
        assert_eq!(got[0].count, 15);
        assert_eq!(got[11].name, "family3-worker");
        assert_eq!(got[11].count, 4);
        assert!(got.iter().all(|r| r.name != "family2-worker"));
    }

    /// An empty or whitespace-only description is the `<unnamed>` bucket.
    #[test]
    fn collapse_buckets_unnamed_threads() {
        let got = rows(&["", "  ", "tokio-rt-worker", ""]);
        assert_eq!(
            got,
            vec![
                (UNNAMED_THREAD.to_string(), 3),
                ("tokio-rt-worker".to_string(), 1),
            ]
        );
    }

    /// The id rule needs at least one DECIMAL digit: `foo-cafe` is a name,
    /// `foo-c4fe` is an id; a bare `-17` has no prefix and stays whole.
    #[test]
    fn collapse_id_rule_edges() {
        assert_eq!(collapse_thread_name("foo-cafe"), "foo-cafe");
        assert_eq!(collapse_thread_name("foo-c4fe"), "foo-*");
        assert_eq!(collapse_thread_name("foo-0"), "foo-*");
        assert_eq!(collapse_thread_name("-17"), "-17");
        assert_eq!(collapse_thread_name("fleet-pub-rt-2"), "fleet-pub-rt-*");
        assert_eq!(collapse_thread_name("livez-prober"), "livez-prober");
        assert!(looks_like_thread_id("3f2a"));
        assert!(looks_like_thread_id("17"));
        assert!(!looks_like_thread_id(""));
        assert!(!looks_like_thread_id("rt"));
        assert!(!looks_like_thread_id("worker"));
        assert!(!looks_like_thread_id("3f2a-"));
    }

    /// UNKNOWN is `None`: an empty walk never becomes an empty census.
    #[test]
    fn an_empty_walk_is_not_a_census() {
        assert_eq!(finish_thread_name_census(Vec::new()), None);
        let c = finish_thread_name_census(vec!["a".to_string(), "".to_string()])
            .expect("two names make a census");
        assert_eq!(c.total, 2);
        assert_eq!(c.by_name.len(), 2);
        assert_eq!(c.session_threads, 0);
    }

    /// A Windows terminal thread keeps its full `terminal-reader-<uuid>`
    /// description, and the collapse must fold the WHOLE uuid, not just its
    /// last group — or every terminal is its own row.
    #[test]
    fn collapse_folds_a_trailing_uuid() {
        assert_eq!(
            collapse_thread_name("terminal-reader-3f2a1b4c-9d8e-4f00-a1b2-0123456789ab"),
            "terminal-reader-*"
        );
        assert_eq!(
            collapse_thread_name("terminal-waiter-FFFFFFFF-0000-4000-8000-ABCDEFabcdef"),
            "terminal-waiter-*"
        );
        // A bare uuid has no prefix and stays whole; a malformed one falls
        // through to the single-segment rule.
        let bare = "3f2a1b4c-9d8e-4f00-a1b2-0123456789ab";
        assert_eq!(collapse_thread_name(bare), "3f2a1b4c-9d8e-4f00-a1b2-*");
        assert_eq!(
            collapse_thread_name("x-3f2a1b4c-9d8e-4f00-a1b2-0123456789a"),
            "x-3f2a1b4c-9d8e-4f00-a1b2-*"
        );
        assert_eq!(
            strip_uuid_suffix("x-3f2a1b4c-9d8e-4f00-a1b2-0123456789az"),
            None
        );
    }

    /// The per-session tally is taken over the RAW names, so it survives both
    /// the 12-row cap and either platform's spelling. 164 Windows terminals
    /// (328 distinct uuid-suffixed names) used to be 328 one-count rows that
    /// all fell off `by_name`; the tally counts all of them, and `by_name` now
    /// shows the two families as two rows.
    #[test]
    fn the_session_tally_is_uncapped_and_platform_independent() {
        let mut windows: Vec<String> = Vec::new();
        for i in 0..164u32 {
            let id = format!("{i:08x}-0000-4000-8000-000000000000");
            windows.push(format!("terminal-reader-{id}"));
            windows.push(format!("terminal-waiter-{id}"));
        }
        for i in 0..171 {
            windows.push(format!("family{}-worker", i % 20));
        }
        let c = finish_thread_name_census(windows).expect("census");
        assert_eq!(c.total, 499);
        assert_eq!(c.session_threads, 328);
        assert!(c
            .by_name
            .iter()
            .any(|r| r.name == "terminal-reader-*" && r.count == 164));
        assert!(c
            .by_name
            .iter()
            .any(|r| r.name == "terminal-waiter-*" && r.count == 164));

        // Linux: `comm` truncation leaves the bare family name.
        let mut linux: Vec<String> = vec!["terminal-reader".to_string(); 164];
        linux.extend(vec!["terminal-waiter".to_string(); 164]);
        linux.extend(vec!["tokio-rt-worker".to_string(); 171]);
        let c = finish_thread_name_census(linux).expect("census");
        assert_eq!(c.session_threads, 328);

        // Not per-session: transient and singleton families stay out.
        let c = finish_thread_name_census(vec![
            "pipe-drain".to_string(),
            "transcript-scan".to_string(),
            "terminal".to_string(),
        ])
        .expect("census");
        assert_eq!(c.session_threads, 0);
    }

    /// A holder-backed pane's runner-side `pty-holder-ctl-<key>` and
    /// `pty-holder-pump-<key>` threads are per-session load, under both the
    /// Linux `comm` truncation and the full Windows name. Before this they fell
    /// into the non-session remainder (nawa, 2026-11-04: 468 of them, the
    /// whole margin of `thread_pressure:warn:1099_over_1085`). The holder
    /// process's own singletons and the transient per-pane helpers stay out.
    #[test]
    fn holder_pane_threads_are_session_threads() {
        assert_eq!(
            SESSION_THREAD_FAMILIES,
            [
                IN_PROCESS_SESSION_THREAD_FAMILIES,
                HOLDER_SESSION_THREAD_FAMILIES
            ]
            .concat()
            .as_slice()
        );

        // Linux: 15-byte `comm` truncation of `pty-holder-ctl-<key>` and
        // `pty-holder-pump-<key>`.
        let mut linux: Vec<String> = Vec::new();
        for family in [
            "terminal-reader",
            "terminal-waiter",
            "pty-holder-ctl-",
            "pty-holder-pump",
        ] {
            linux.extend(vec![family.to_string(); 234]);
        }
        linux.extend(vec!["app-rt".to_string(); 34]);
        let c = finish_thread_name_census(linux).expect("census");
        assert_eq!(c.session_threads, 936);
        assert_eq!(c.holder_session_threads, 468);

        // Windows: the full description survives.
        let pane_id = "3f2a1b4c-9d8e-4f00-a1b2-0123456789ab";
        let c = finish_thread_name_census(vec![
            format!("pty-holder-ctl-{pane_id}"),
            format!("pty-holder-pump-{pane_id}"),
        ])
        .expect("census");
        assert_eq!(c.session_threads, 2);
        assert_eq!(c.holder_session_threads, 2);

        // Not per-session: transient per-pane helpers and boot singletons.
        let c = finish_thread_name_census(vec![
            "pty-holder-settle-1".to_string(),
            "pty-holder-adopt-1".to_string(),
            "pty-holder-census".to_string(),
            "pty-holder-boot-sweep".to_string(),
        ])
        .expect("census");
        assert_eq!(c.session_threads, 0);
    }

    /// The live census sees this test process and, on it, the thread this
    /// test names — so the OS description path is exercised end to end rather
    /// than only the pure collapse.
    #[test]
    #[cfg_attr(
        not(any(target_os = "linux", target_os = "windows")),
        ignore = "no per-thread enumeration on this platform"
    )]
    fn the_thread_name_census_sees_a_named_thread_of_this_process() {
        // Six, not one: the test binary runs every other test's thread
        // alongside this one, each a count-1 row, and the census keeps only
        // twelve rows. A family of six is never cut by a field of singletons.
        const PROBES: usize = 6;
        let (tx, rx) = std::sync::mpsc::channel::<()>();
        let rx = std::sync::Arc::new(std::sync::Mutex::new(rx));
        let (ready_tx, ready_rx) = std::sync::mpsc::channel::<()>();
        let handles: Vec<_> = (0..PROBES)
            .map(|i| {
                let ready_tx = ready_tx.clone();
                let rx = std::sync::Arc::clone(&rx);
                std::thread::Builder::new()
                    .name(format!("census-probe-{i}"))
                    .spawn(move || {
                        ready_tx.send(()).ok();
                        // Parks until the sender is dropped, which unblocks
                        // every probe in turn (each `recv` returns `Err`).
                        let guard = rx.lock().unwrap_or_else(|e| e.into_inner());
                        let _ = guard.recv();
                    })
                    .expect("spawn a named thread")
            })
            .collect();
        for _ in 0..PROBES {
            ready_rx.recv().expect("a probe thread started");
        }

        let c = capture_thread_name_census().expect("a native thread-name census");
        assert!(
            c.total > PROBES,
            "this process has more threads than the probes"
        );
        let summed: usize = c.by_name.iter().map(|r| r.count).sum();
        assert!(summed <= c.total, "capped rows cannot exceed the total");
        let probe_row = c.by_name.iter().find(|r| r.name == "census-probe-*");
        assert!(
            probe_row.is_some_and(|r| r.count >= PROBES),
            "the census must carry the {PROBES} threads this test named, collapsed onto one \
             row; got {:?}",
            c.by_name
        );

        drop(tx);
        for h in handles {
            h.join().ok();
        }
    }

    /// Kills and reaps its child on drop, so a failed assertion leaves nothing
    /// running.
    struct KillOnDrop(std::process::Child);

    impl Drop for KillOnDrop {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    #[test]
    fn the_child_census_runs_and_counts_a_real_child() {
        // Spawned directly, with no shell between, so `kill()` ends it; and it
        // lives far longer than a census takes, so a miss is the census's.
        let (cmd, args): (&str, &[&str]) = if cfg!(windows) {
            ("ping", &["-n", "60", "127.0.0.1"])
        } else {
            ("sleep", &["60"])
        };
        let child = KillOnDrop(
            std::process::Command::new(cmd)
                .args(args)
                .stdout(std::process::Stdio::null())
                .spawn()
                .expect("spawn a child"),
        );
        let pid = child.0.id();

        // By pid, on the uncapped list: another test's child can satisfy a
        // count, and the cap discards the youngest child first.
        let kids = collect_children();
        assert!(
            kids.iter().any(|k| k.pid == pid),
            "the census missed the child this test just spawned (pid {pid}) among {} children",
            kids.len()
        );

        // The child is still alive, so none of these can be empty.
        let c = capture_child_census().expect("a native child census");
        assert!(
            c.total >= 1 && !c.oldest.is_empty() && !c.by_name.is_empty(),
            "the census lost every child: {c:?}"
        );
        assert!(
            c.oldest.len() <= MAX_CHILDREN_LISTED,
            "the listed-children cap is not holding"
        );
        assert!(
            c.by_name.len() <= MAX_CHILD_NAMES,
            "the name-tally cap is not holding"
        );
    }

    /// On Linux `sysinfo` lists our own threads as processes whose parent is
    /// us. None of them is a child process.
    #[test]
    #[cfg(target_os = "linux")]
    fn our_own_threads_are_not_counted_as_children() {
        let (release, parked) = std::sync::mpsc::channel::<()>();
        let handle = std::thread::spawn(move || {
            let _ = parked.recv();
        });
        let threads: Vec<u32> = std::fs::read_dir("/proc/self/task")
            .expect("read /proc/self/task")
            .flatten()
            .filter_map(|e| e.file_name().to_str()?.parse().ok())
            .collect();

        let kids = collect_children();
        drop(release);
        handle.join().expect("the parked thread");

        assert!(threads.len() >= 2, "expected a parked thread: {threads:?}");
        let counted: Vec<&ChildProcess> =
            kids.iter().filter(|k| threads.contains(&k.pid)).collect();
        assert!(
            counted.is_empty(),
            "our own threads were counted as child processes: {counted:?}"
        );
    }

    /// **A spinning child must not report 0.0%.**
    ///
    /// The finding this pins: with a single `sysinfo` refresh, `cpu_usage()`
    /// returns EXACTLY `0.0` for every process on Linux
    /// (`unix/linux/process.rs` short-circuits while the previous utime/stime
    /// are both zero), and on Windows a lifetime-over-uptime ratio that rounds
    /// to ~0 on a long-lived box. Either way the field could not tell a child
    /// pinning a core from an idle one — the one question a wedge record wants
    /// it for. `collect_children` therefore refreshes CPU twice, separated by
    /// [`CPU_SAMPLE_INTERVAL`].
    ///
    /// Neuter check, once per arm of `collect_children`: delete its second CPU
    /// refresh. On Linux the child then reads exactly 0.0. On Windows it reads
    /// its CPU time over the uptime. The bar there is its age over the uptime,
    /// which is higher unless the box slept for much of that uptime, and is far
    /// below a real sample once the box has been up for some minutes.
    ///
    /// Not measured on other platforms, and ignored there: a test that silently
    /// passes where it cannot measure is worse than one that says so.
    #[test]
    #[cfg_attr(
        not(any(target_os = "linux", windows)),
        ignore = "the busy-child CPU assertion is measured on Linux and Windows only"
    )]
    fn a_spinning_child_reports_meaningful_cpu() {
        let (cmd, args) = if cfg!(windows) {
            ("cmd", ["/c", "for /L %i in (0,0,1) do @rem"])
        } else {
            ("sh", ["-c", "while :; do :; done"])
        };
        let started = std::time::Instant::now();
        let child = KillOnDrop(
            std::process::Command::new(cmd)
                .args(args)
                .spawn()
                .expect("spawn a spinning child"),
        );
        let pid = child.0.id();
        // Let it actually get on a core before the first refresh reads it.
        std::thread::sleep(Duration::from_millis(200));

        // Deliberately the UNCAPPED seam, not `capture_child_census()`: the
        // census's `oldest` list keeps only the oldest MAX_CHILDREN_LISTED
        // children, so this just-spawned child is the first one the cap
        // discards. Asserting through `oldest` passed in isolation and failed
        // under the full suite, where the process has many live children.
        // Sample up to ATTEMPTS times and stop at the first reading above the bar.
        //
        // WHY NOT ONE SAMPLE AT A 5% FLOOR, which is what this was: that
        // assertion assumes an IDLE machine. Under the full suite on a CI
        // runner the spinner competes for cores with everything else, so a
        // genuinely core-pinning child can measure well under 5% across one
        // `CPU_SAMPLE_INTERVAL` window. coord's per-test flake history scored
        // this test at flake_rate 0.400 over its last 20 runs (8 failures) —
        // the single largest flake in the repo, and a direct contributor to
        // the red-main freezes that `2026-08-30-runner-ci-has-no-flake-
        // detection…` was written about.
        //
        // This is the SECOND time contention has broken this test. The comment
        // above already records the first: asserting through the census's
        // `oldest` list "passed in isolation and failed under the full suite".
        // That fixed the enumeration half and left the threshold half with the
        // same idle-machine assumption.
        //
        // WHAT THE ASSERTION IS ACTUALLY FOR, per its own message and the
        // neuter check above: separating a real two-refresh diff from the
        // single-refresh reading, which is EXACTLY 0.0 on Linux. `> 0.0` is
        // therefore the honest discriminator there — deleting the second
        // CPU refresh still fails this test, which is the property that
        // matters. The old `5.0` was headroom on top of that discriminator, and
        // headroom is precisely what a loaded runner does not have.
        const ATTEMPTS: usize = 5;
        let mut samples = Vec::with_capacity(ATTEMPTS);
        let mut seen = false;
        let mut measured = false;
        for _ in 0..ATTEMPTS {
            let kids = collect_children();
            // Above what a single refresh reads; see the neuter check.
            let single_refresh_bar = if cfg!(windows) {
                let uptime = sysinfo::System::uptime().max(1) as f64;
                (100.0 * started.elapsed().as_secs_f64() / uptime) as f32
            } else {
                0.0
            };
            let Some(c) = kids.iter().find(|c| c.pid == pid) else {
                samples.push((f32::NAN, single_refresh_bar));
                continue;
            };
            seen = true;
            samples.push((c.cpu_percent, single_refresh_bar));
            if c.cpu_percent > single_refresh_bar {
                measured = true;
                break;
            }
        }
        drop(child);

        assert!(
            seen,
            "the spinning child (pid {pid}) was not among the direct children \
             enumerated in any of {ATTEMPTS} attempts — the census could not \
             see it at all"
        );
        assert!(
            measured,
            "a child spinning a core flat out (pid {pid}) never read more than a \
             single `sysinfo` refresh can, so it cannot be told from an idle one; \
             (CPU %, single-refresh bar) per sample: {samples:?}"
        );
    }

    // ---- pure parsers ----

    /// `comm` is parenthesised and may contain spaces AND parentheses, so a
    /// left-to-right tokenise reads the wrong field. Pinning the hostile case.
    #[test]
    fn proc_stat_is_parsed_from_the_last_paren() {
        let line = "1234 (tokio (odd) name) D 991 1234 0 0 -1 4194304 100 0";
        assert_eq!(parse_proc_stat_state(line), Some('D'));
        assert_eq!(parse_proc_stat_ppid(line), Some(991));
        assert_eq!(parse_proc_stat_state("garbage"), None);
    }

    #[test]
    fn wait_reasons_render_the_kernels_names() {
        assert_eq!(wait_reason_name(0), "Executive");
        assert_eq!(wait_reason_name(6), "UserRequest");
        assert_eq!(wait_reason_name(14), "WrEventPair");
        assert_eq!(wait_reason_name(15), "WrQueue");
        assert_eq!(wait_reason_name(9_999), "UnknownWaitReason");
    }

    #[test]
    fn linux_states_render_long_hand() {
        assert_eq!(linux_state_name('D'), "UninterruptibleDisk");
        assert_eq!(linux_state_name('S'), "Sleeping");
        assert_eq!(linux_state_name('?'), "UnknownState");
    }
}
