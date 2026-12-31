//! Per-machine resource samples (plan
//! `2026-08-02-fleet-resource-telemetry-and-ci-allocation.md` §A1/§A2, runner
//! half).
//!
//! POSTs a typed, **lane-separated** snapshot of this machine's capacity to
//! `POST /coord/devices/{device_id}/resource-sample` so the fleet's headroom
//! stops being a number an agent has to shell out for, one `Get-CimInstance`
//! at a time.
//!
//! ## Why this has no timer of its own
//!
//! It is driven from [`crate::fleet::spawn_budget_republisher`], which already
//! runs a periodic loop and — load-bearingly — already returns early on a
//! secondary instance. Every runner on a box shares one
//! `~/.qontinui/machine.json` and therefore one `device_id`, so a `test-*`
//! runner's samples would be indistinguishable from the primary's while
//! describing a different workload. On 2026-07-28 exactly that shape (a temp
//! runner writing the shared device row) left coord's shadow lane electing no
//! device for six days; the write-up is on `fleet::machine_state_publish_allowed`.
//! Hanging the sampler off the already-gated loop inherits the gate rather than
//! restating it — a rule keyed in one place is the whole point of that helper.
//!
//! ## Lanes are not summable
//!
//! `.wslconfig` caps WSL at a ceiling well below physical RAM, so `host` and
//! `wsl` measure different pools. They are also **coupled**, not disjoint:
//! `pageReporting=true` means WSL returns idle pages to Windows, so the host
//! lane's free-commit figure already nets out WSL's live usage and the WSL
//! lane's spendable headroom is `min(ceiling - used, host_free)`. A row without
//! a lane is uninterpretable, and a UI that adds the two is confidently wrong.
//! We publish both, labelled; we never publish a single "machine RAM" number.
//!
//! ## Best-effort, always
//!
//! A coord outage must never affect the runner. Failures are logged at DEBUG
//! (WARN on the first few) and the sample is DROPPED — never buffered, never
//! retried. The next tick re-observes the machine, and a sample is only
//! interesting while it is fresh.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::time::Duration;

use qontinui_runner_lib::wedge_diagnostics::{spawn_blocking_tracked, tracked_blocking_by_thread};

use crate::fleet::workload_census::{self, WorkloadEntry};
use serde::Serialize;
use tracing::{debug, info, warn};

/// Default sample cadence in seconds.
///
/// Deliberately much faster than [`crate::fleet::BUDGET_REPUBLISH_DEFAULT_SECS`]
/// (600s): the budget writes an **authoritative column** that coord's
/// dispatchers read as this device's declared capacity, while a sample is an
/// observation that ages out. Re-asserting an authoritative value fast buys
/// nothing and multiplies the blast radius of a wrong one; observing fast is
/// the only way headroom-based admission sees a spike at all.
const SAMPLE_DEFAULT_SECS: u64 = 30;

/// Floor for the sample cadence. Below this the WSL probe (a `wsl.exe`
/// subprocess) starts costing more than the signal is worth.
const SAMPLE_MIN_SECS: u64 = 10;

/// Bound on the `wsl.exe` probe. A wedged or starting-up WSL VM must not stall
/// the sampler loop — it just costs that tick's `wsl` lane.
#[cfg(windows)]
pub(crate) const WSL_PROBE_TIMEOUT: Duration = Duration::from_secs(5);

/// HTTP timeout for one sample POST. Short on purpose: a sample that arrives
/// after the next one was taken is worse than no sample.
pub(crate) const POST_TIMEOUT: Duration = Duration::from_secs(8);

/// The most this sampler's own work adds to one tick of the loop beyond its
/// sleep: the `wsl` lane's one probe, its bound grown by the workload census's
/// in-guest budget (where this host has a `wsl` lane), and the sample POST.
/// The loop's other work per tick ([`crate::fleet::spawn_budget_republisher`])
/// is not counted here.
pub(crate) fn tick_work_bound() -> Duration {
    #[cfg(windows)]
    let probe = WSL_PROBE_TIMEOUT + workload_census::GUEST_CENSUS_BUDGET;
    #[cfg(not(windows))]
    let probe = Duration::ZERO;
    probe + POST_TIMEOUT
}

/// Resolve the sample cadence, applying the [`SAMPLE_MIN_SECS`] floor.
/// Overridable via `COORD_RESOURCE_SAMPLE_SECS`.
pub(crate) fn sample_interval_secs() -> u64 {
    std::env::var("COORD_RESOURCE_SAMPLE_SECS")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(SAMPLE_DEFAULT_SECS)
        .max(SAMPLE_MIN_SECS)
}

/// One tick's sleep: the cadence with symmetric ±20% jitter, so a fleet of
/// machines rebooted together does not converge onto one POST instant. Reuses
/// [`crate::agent_pusher::jittered_interval`] rather than rolling a second
/// jitter helper.
pub(crate) fn jittered_sleep(interval_secs: u64) -> Duration {
    let jitter = (interval_secs / 5).max(1);
    Duration::from_secs(crate::agent_pusher::jittered_interval(
        interval_secs,
        jitter,
    ))
}

/// Which resource pool a sample describes. `lane` is mandatory and
/// load-bearing — see the module docs on why lanes must never be summed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Lane {
    Host,
    Wsl,
    /// The runner process's own OS thread budget.
    ///
    /// **Never published as a sample lane** — a `ResourceSample` describes a
    /// machine-level pool that coord ranks across machines, and this one is a
    /// property of a single process. It lives in this enum for the reason the
    /// [`Lane::as_str`] doc gives: the spawn gate's fleet-limit cache selects a
    /// lane's limits by this string, and the thread ceiling needs a lookup key
    /// (`mcp::fleet_policy_poller::SessionFloorsByLane::for_lane`,
    /// `resource_guard::effective_thread_ceilings`). A second bare `"threads"`
    /// literal in one of those two places is exactly how a renamed lane becomes
    /// a silently empty lookup instead of a compile error.
    Threads,
}

impl Lane {
    /// The wire name, and the name that lands in [`ResourceSample::lane`].
    ///
    /// `pub(crate)` so the lane vocabulary has exactly ONE home: the spawn
    /// gate's fleet-floor cache (`mcp::fleet_policy_poller`) selects a lane's
    /// floors by this string, and a second literal `"host"` somewhere else is
    /// how a renamed lane turns into a silently empty lookup rather than a
    /// compile error.
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Lane::Host => "host",
            Lane::Wsl => "wsl",
            Lane::Threads => "threads",
        }
    }
}

/// Which instrument produced a lane's saturation counts.
///
/// **Not bookkeeping — without it the number changes meaning silently.** coord
/// already carries exactly this field, as `process_health.rs:163`'s
/// `pids_source`, and `:158`-`:160` says why in one line: `"cgroup"` counts
/// **tasks (threads)** and `"proc"` counts **thread-group leaders**, and *"they
/// are different quantities."* A publisher that probes the cgroup, fails, and
/// falls back to the OS-wide table therefore emits a number that can differ
/// from the previous tick by an order of magnitude with nothing in the row
/// saying so — and coord's saturation ratio would divide it by a ceiling
/// measured on the *other* quantity.
///
/// Read together with [`Saturation`]'s doc for the rule that decides WHICH
/// instrument this names when a row carries counts from two of them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SaturationSource {
    /// The pids cgroup controller — tasks (threads) inside one cgroup.
    ///
    /// coord's own `container`-lane arm. The runner publishes the `host` and
    /// `wsl` lanes, neither of which has a root-cgroup pids ceiling to read, so
    /// nothing here emits it; the variant exists so the vocabulary has one home
    /// rather than two.
    Cgroup,
    /// The kernel's own task table, read through `/proc`: this module takes
    /// `/proc/loadavg`'s fourth field (`runnable/total`, proc(5)'s "kernel
    /// scheduling entities") against `/proc/sys/kernel/threads-max`, which
    /// bounds exactly that quantity.
    ///
    /// There is no Windows arm of this variant, and that is deliberate:
    /// `GetPerformanceInfo` reports a live `ThreadCount` and **no ceiling for
    /// it**, so a `"proc"` reading on the Windows host lane could only ever be
    /// half a pair. See [`Saturation`].
    Proc,
    /// A Windows **job object**'s process accounting — `ActiveProcesses`
    /// against `ActiveProcessLimit`. NEW with this plan — coord's
    /// `process_health.rs` emits `"cgroup"` and `"proc"` only, so do not go
    /// looking for a shipped publisher of this string and conclude the
    /// vocabulary is broken.
    JobObject,
}

impl SaturationSource {
    /// The wire string. The vocabulary is
    /// `"cgroup" | "proc" | "job_object" | NULL` and the column is deliberately
    /// free text (no CHECK) — see `fleet_res_tel_04_saturation_columns.py`.
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            SaturationSource::Cgroup => "cgroup",
            SaturationSource::Proc => "proc",
            SaturationSource::JobObject => "job_object",
        }
    }
}

/// One `coord.device_resource_samples` row (§A1 field names).
///
/// Every numeric field is `Option`: a metric no probe carried is **UNKNOWN,
/// never 0**. A lone zero in an otherwise populated row is the more dangerous
/// reading of the two — it looks like a measurement. `resource-sampler.sh`
/// learned this the hard way and its awk reducer says the same thing.
#[derive(Debug, Clone, Serialize, PartialEq)]
pub(crate) struct ResourceSample {
    /// `'host' | 'wsl'`.
    pub(crate) lane: String,
    /// Which publisher within the lane. `None` = "the only publisher for this
    /// lane", which is the runner's host lane; the WSL lane names its distro.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) lane_instance: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) cpu_cores: Option<i32>,
    /// 1-minute load average. `None` on the Windows host lane — Windows has no
    /// equivalent, and a fabricated 0.0 would read as "idle".
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) load_1m: Option<f64>,
    /// CPU package temperature in degrees Celsius, display only (plan
    /// `2026-10-13-cpu-temperature-in-fleet-resource-telemetry`). `None` means
    /// UNMEASURED: Windows, the `wsl` lane (no `/sys/class/thermal`), a Linux
    /// host with no `x86_pkg_temp` zone or `coretemp` hwmon, or an implausible
    /// reading. Never a fabricated 0, which would read as "cool".
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) cpu_temp_c: Option<f64>,
    /// Whole-host CPU busy ratio in permille (0..=1000), measured between this
    /// sample and the previous one on every OS. `None` on the first sample
    /// after start (no delta exists yet) — never a fabricated 0.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) cpu_busy_permille: Option<i32>,
    /// 5- and 15-minute load averages — same source and same `None` rule as
    /// [`Self::load_1m`] (plan 2026-09-30 §3.4: extend the existing column
    /// family, never a second `load1`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) load_5m: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) load_15m: Option<f64>,
    /// Linux PSI, percent 0-100, from `/proc/pressure/{memory,cpu,io}`.
    /// `psi_cpu_full_*` is `None` on kernels before 5.13, which print no
    /// `full` line for cpu — UNKNOWN, not "no stall".
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) psi_memory_some_avg10: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) psi_memory_some_avg60: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) psi_memory_full_avg10: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) psi_memory_full_avg60: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) psi_cpu_some_avg10: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) psi_cpu_some_avg60: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) psi_cpu_full_avg10: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) psi_cpu_full_avg60: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) psi_io_some_avg10: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) psi_io_some_avg60: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) psi_io_full_avg10: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) psi_io_full_avg60: Option<f64>,
    /// `/proc/vmstat` `oom_kill` — monotonic since boot, so a delta across a
    /// `boot_id` change is meaningless and consumers must key on both.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) oom_kill_total: Option<u64>,
    /// The kernel's per-boot UUID (`/proc/sys/kernel/random/boot_id`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) boot_id: Option<String>,
    /// Axis name → `measured` | `not_supported` | `unavailable` for the axes
    /// this lane attempted (see [`crate::fleet::host_axes`]). An axis absent
    /// from the manifest was not attempted by this lane: UNKNOWN.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) measured: Option<BTreeMap<String, String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) mem_total_bytes: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) mem_available_bytes: Option<u64>,
    /// Windows commit limit / free commit. Off Windows the pair is `MemTotal` /
    /// `MemAvailable`: [`memory_status`] writes the one physical reading into
    /// both slots there. The Linux kernel's own `CommitLimit` is on `/health`
    /// `machineCapability` ([`super::machine_capability`]), not on this wire.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) commit_total_bytes: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) commit_available_bytes: Option<u64>,
    /// Swap leads the analysis, not the memory fields — see
    /// [`crate::ci_node::admission::Headroom`].
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) swap_total_bytes: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) swap_used_bytes: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) disk_total_bytes: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) disk_free_bytes: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) disk_mount: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) build_slots_total: Option<i32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) build_slots_busy: Option<i32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) build_queue_depth: Option<i32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) ci_jobs_running: Option<i32>,
    /// OS threads in **this runner process** — the proxy for its tokio
    /// blocking-pool headroom, and the number the 2026-08-29 wedge was made of
    /// (540 threads against tokio's 512-slot default blocking pool, after a
    /// burst of ~130 concurrent session spawns).
    ///
    /// ## Not a duplicate of [`Self::threads_used`] — a different scope
    ///
    /// `threads_used` is **lane-scoped**: a kernel or cgroup task-table count
    /// (`/proc/sys/kernel/threads-max`, a cgroup `pids.max`, or a Windows job
    /// object) whose whole purpose is to be divided by the ceiling beside it.
    /// It answers "how close is this *machine or container* to running out of
    /// scheduling entities". This field is **process-scoped** and has no
    /// ceiling column at all — it answers "how close is *the runner* to
    /// exhausting the pool it spawns PTYs from", a limit that lives inside one
    /// process and is invisible to every lane-scoped instrument.
    ///
    /// The two numbers can therefore diverge by four orders of magnitude in
    /// either direction, and on the platform that actually wedged they do not
    /// even coexist: **on Windows the host lane publishes the *pids* pair (a
    /// job object's `ActiveProcesses`/`ActiveProcessLimit`), so `threads_used`
    /// is NULL there** — see [`host_saturation`]'s Windows arm on why no
    /// system-wide thread ceiling is readable. A dashboard watching only the
    /// saturation axis could not have caught the incident on that box even in
    /// principle. This field is the one that would have.
    ///
    /// `i32`, deliberately, and NOT `i64` like the saturation pair above: this
    /// joins the `build_slots_*` / `ci_jobs_running` counter group, which coord
    /// stores as `INTEGER` and reads as `Option<i32>`. Reading an `INTEGER`
    /// column as `i64` is a runtime type error in tokio-postgres, not a
    /// widening — do not pattern-match the type off the neighbouring `BIGINT`
    /// saturation fields.
    ///
    /// ## ⚠️ The enforcing ceiling is NO LONGER a constant, and coord cannot
    /// see it yet — so a consumer's grade of this number may disagree with
    /// the guard's
    ///
    /// `resource_guard` derives each machine's thread ceilings from the box —
    /// session capacity from cores and `MemTotal`, min'd with constant
    /// blocking-pool headroom above the measured at-rest floor, floored at the
    /// shipped 256 / 400 plus that floor's shift, and replaceable by the
    /// operator in either direction (plan `2026-10-01-runner-thread-ceilings-
    /// ignore-the-machine-and-the-guard-dialog-says-low-memory`) — so on a
    /// 48-core box under load the runner may enforce e.g. 555 / 747 while
    /// coord's `DEFAULT_THREAD_WARN_COUNT` / `DEFAULT_THREAD_CRITICAL_COUNT`
    /// still grade at 256 / 400. **That divergence is real, known, WIDENED by
    /// that plan, and not closed by this field.** A red coord tile on a scaled
    /// box is this gap, not a regression; `/health` `threadCeilings` names the
    /// enforced pair and where each number came from.
    ///
    /// The fix is published beside this field: the host lane carries
    /// [`Self::launch_headroom`], [`Self::launch_verdict`], the GRADED reading
    /// and the enforced warn / critical ceilings, so coord admits against the
    /// device's own answer (plan
    /// `2026-11-14-coord-spawn-admission-uses-the-runners-own-launch-ceiling`
    /// Phase 2). That plan orders the rollout: coord's ingest of those keys
    /// (and qontinui-web's columns) deploys BEFORE a runner publishing them
    /// merges, because a key coord does not know lands in
    /// `ResourceSampleItem::unknown_fields` with a `tracing::warn!` — ~2,880
    /// lines per runner per day at a 30 s tick.
    ///
    /// This doc used to say coord "grades this warn at 256 / critical at 400,
    /// the same two numbers as this runner's shipped
    /// [`crate::settings::SessionGuardSettings`] … so the dashboard's verdict
    /// and the local spawn gate's cannot drift into two opinions." That was
    /// true only while the ceilings were absolute constants. They are now
    /// derived per machine ([`crate::resource_guard::merge_thread_ceilings`]),
    /// so a 48-core box enforces a different pair from a 4-core one and a hardcoded
    /// 256/400 on the reader's side IS the drift that sentence promised could
    /// not happen. Publishing the pair beside the reading is what keeps the
    /// promise; hardcoding it is what breaks it.
    ///
    /// `None` when [`crate::health_monitor::thread_count_reading`] cannot read
    /// the sensor — UNKNOWN, never 0, for the reason [`Saturation`]'s "NULL,
    /// never 0" section argues at length: a fabricated zero reads as a
    /// perfectly idle process on the one axis built to catch a saturated one.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) thread_count: Option<i32>,
    /// Live terminal sessions on this device — the input side of the number
    /// above, and the one an operator can act on.
    ///
    /// Threads are the resource that runs out; sessions are what consumes them,
    /// so publishing both is what turns "device is spawn-throttled" from a
    /// symptom into a diagnosis: 540 threads beside 130 sessions is the
    /// 2026-08-29 shape, while 540 threads beside 2 sessions is a leak
    /// somewhere else entirely.
    ///
    /// `i32` for exactly the reason [`Self::thread_count`] gives — same
    /// `INTEGER` counter group, same tokio-postgres constraint.
    ///
    /// `None`, never `Some(0)`, when the registry cannot be read: either the
    /// `TerminalManager` mutex is poisoned
    /// ([`crate::terminal::TerminalManager::count_checked`]) or there is no
    /// Tauri runtime / no managed state at all (a headless or unit-test host).
    /// A zero here would render the most loaded device in the fleet as the
    /// idlest, and coord's `NULLS LAST` ranking would then promote it to the
    /// front of the dispatch queue — the same inversion the saturation axis
    /// documents.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) active_terminal_sessions: Option<i32>,
    /// Further unattended launches this runner's own admission would take
    /// right now before refusing one (`0` = the next launch is refused) —
    /// [`crate::launch_capacity::launch_headroom`], the same projection
    /// `admit_launch` decides on, capped at
    /// [`crate::launch_capacity::LAUNCH_HEADROOM_CAP`]. coord admits a spawn on
    /// this device only against it (plan
    /// `2026-11-14-coord-spawn-admission-uses-the-runners-own-launch-ceiling`).
    ///
    /// **Host lane only**, for [`Self::thread_count`]'s placement reason: it is
    /// the runner PROCESS's admission. `None` when the session guard is
    /// disabled (`launch_verdict = guard_disabled`) — UNKNOWN, never `0`, which
    /// would read as "full". `i32` for the `INTEGER` counter-group reason
    /// [`Self::thread_count`] gives.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) launch_headroom: Option<i32>,
    /// `proceed` / `warn` / `critical` / `guard_disabled` / `unreadable` —
    /// [`crate::launch_capacity::LaunchVerdict::as_str`], the vocabulary coord's
    /// CHECK constraint carries. Host lane only; always `Some` there.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) launch_verdict: Option<String>,
    /// The GRADED thread reading (raw minus the idle blocking pool) the
    /// thread lane judges — the number the two ceilings below apply to, NOT
    /// [`Self::thread_count`]. `None` when the guard is disabled or the thread
    /// table was unreadable. Host lane only.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) thread_graded: Option<i32>,
    /// The per-machine thread ceilings the runner ENFORCES
    /// ([`crate::resource_guard::merge_thread_ceilings`]). A launch is refused
    /// above the warn one. `None` only when the guard is disabled. Host lane
    /// only.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) thread_warn_ceiling: Option<i32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) thread_critical_ceiling: Option<i32>,
    /// This runner's own autonomous-spawn gate, as
    /// [`crate::coord_drain_state::snapshot`] holds it: `clear` | `drained` |
    /// `unknown` | `role_closed` | `not_enrolled` (plan
    /// `2026-12-03-coord-admission-reads-runner-load-and-the-tenant-in-flight-cap-stops-starving-repair-lanes`
    /// Phase 2.1, D1 input 1). An `unknown` here is the runner pausing every
    /// autonomous spawn because it cannot read coord's drain state — the pause
    /// coord could not see before this field. Mapped by [`SpawnGateFields::of`];
    /// a boot read still pending publishes `unknown`, never `clear`.
    ///
    /// **Host lane only**, for [`Self::launch_headroom`]'s placement reason:
    /// it is this runner PROCESS's gate. The `wsl` lane omits all four.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) spawn_gate_state: Option<String>,
    /// RFC 3339: since when the gate has been in [`Self::spawn_gate_state`],
    /// where the runner knows it (an `unknown` episode's start). `None` where
    /// no start is recorded — including `role_closed`, whose only timestamp
    /// is the last time coord served the role, not when the lane closed.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) spawn_gate_since: Option<String>,
    /// Why the gate is not `clear`, bounded to [`SPAWN_GATE_CAUSE_MAX_CHARS`]
    /// characters (cut on a char boundary). `None` for `clear`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) spawn_gate_cause: Option<String>,
    /// Distinct autonomous work items the gate has deferred since the current
    /// pause began (`CoordDrainSnapshot::deferred_count`; a floor once its cap
    /// is hit). `i32` for the `INTEGER` counter-group reason
    /// [`Self::thread_count`] gives.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) deferred_autonomous_count: Option<i32>,
    /// The live coord-dispatched sessions this runner hosts:
    /// `{"total": n, "by_source": {"<dispatch_source>": n, ...},
    /// "completeness": "exact"}`, or `"completeness": "floor"` plus
    /// `"unattributed": m` — see [`crate::fleet::dispatched_sessions`] (same
    /// plan, Phase 2.3). Host lane only. `None` (omitted) when the terminal
    /// registry cannot be read: UNKNOWN, never a fabricated zero.
    ///
    /// `floor` is the runner-restart case, stated in the JSON so coord's
    /// reader need not know this comment: a pane carried over from the
    /// previous runner process is counted only when its durable record proves
    /// a coord-dispatched origin (a gate continuation, by its sticky
    /// `gate_id`, whether re-adopted from its PTY holder or resumed by the
    /// boot restore). `unattributed` counts the live carried-over panes with
    /// no such proof — a resumed or re-adopted unit continuation, condition
    /// check or handoff among them — so `total` is a lower bound. A pane is
    /// live while its SHELL is, so a pane whose `claude` exited to a live
    /// prompt is still counted; that error runs high.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) live_dispatched_sessions: Option<serde_json::Value>,
    /// Per-lane breakdown of THIS runner process's in-flight tracked blocking
    /// bodies — [`qontinui_runner_lib::wedge_diagnostics::tracked_blocking_by_thread`],
    /// keyed by the thread that spawned each body. Bounded to
    /// `wedge_diagnostics::MAX_BLOCKING_LANES` (15) distinct names plus one
    /// `<other-threads>` overflow bucket, so it needs no additional capping
    /// here.
    ///
    /// **Host lane only** — same placement argument as [`Self::thread_count`]
    /// and [`Self::active_terminal_sessions`] immediately above: this is a
    /// property of the runner PROCESS, not of a machine-level pool the `wsl`
    /// lane could plausibly own. Every other lane keeps
    /// [`ResourceSample::empty`]'s `None`.
    ///
    /// Until this field, the per-lane breakdown reached only an on-incident
    /// local capture ([`crate::wedge_diagnostics`]'s escalation record) — coord
    /// could see a device's aggregate thread count trending up but not which
    /// runtime/lane was leaking. This publishes the same breakdown on the
    /// routine ~30s sample loop so the fleet's dev-ops twin can name the lane
    /// without waiting for an incident.
    ///
    /// `u32`, not `usize`: the wire type coord's ingest DTO deserializes, and
    /// [`tracked_blocking_by_thread`]'s per-lane counts are saturated into it
    /// the same way [`Self::thread_count`] saturates into `i32` — a
    /// pathological in-flight count must not panic the publish loop.
    ///
    /// `None` only when the lane never attempts the read at all (every
    /// non-host lane); the host lane always publishes `Some`, even
    /// `Some(<empty map>)` when nothing is currently in flight — an empty map
    /// is itself the correct reading (`by_thread()`'s own doc: "a zero carries
    /// no information", so an idle lane is omitted rather than zeroed), not a
    /// missing one.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) blocking_lanes: Option<BTreeMap<String, u32>>,
    /// The kernel task ceiling for this lane — `/proc/sys/kernel/threads-max`
    /// on Linux. `i64`, not `u64`, because coord reads the column as
    /// `Option<i64>` and a number it cannot deserialize is a silently dropped
    /// row.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) threads_max: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) threads_used: Option<i64>,
    /// A cgroup or Windows job-object PID ceiling, where one applies and binds.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) pids_max: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) pids_used: Option<i64>,
    /// Which instrument produced the pair above — see [`Saturation`]. Never
    /// written without one.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) saturation_source: Option<String>,
    /// The port the socket census below describes — this runner's ACTUALLY-bound
    /// API port, not the 9876 default, so a secondary or temp runner's row is
    /// self-describing rather than silently attributed to the primary's port.
    ///
    /// Present whenever the census was ATTEMPTED, including when it failed
    /// (`sock_source = "unavailable"`). `None` means the lane does not probe
    /// sockets at all — see [`Self::sock_source`].
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) sock_probe_port: Option<u16>,
    /// `CLOSE_WAIT` sockets whose **local** port is [`Self::sock_probe_port`] —
    /// fds THIS RUNNER owns and has not closed.
    ///
    /// ## Why this is two columns and not one
    ///
    /// The 2026-08-31 incident's hand census grouped by "the port appears
    /// anywhere in the tuple". On a loopback-only API a single connection is
    /// two rows in the kernel's table, one per endpoint, and both carry the
    /// port — so a client-side descriptor leak in the MONITORING SCRIPT and a
    /// server-side close-side bug in the RUNNER produce the identical number.
    /// Both causal claims that number supported were later refuted by
    /// measurement (60 full HTTP cycles produce zero CLOSE_WAIT; 40 bare TCP
    /// connect-then-close produce 40, draining sub-second), and neither could
    /// have been settled from a summed count at all.
    ///
    /// This is the counter that indicts the runner. [`Self::sock_close_wait_remote`]
    /// is the one that indicts its caller. A dashboard that adds them has
    /// rebuilt the defect.
    ///
    /// `None`, never `Some(0)`, when the census could not be taken — see
    /// [`crate::fleet::socket_census`]. A fabricated zero on this axis reads as
    /// a perfectly healthy accept path, which is exactly the reading the
    /// instrument exists to make impossible.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) sock_close_wait_local: Option<u32>,
    /// `CLOSE_WAIT` sockets whose **remote** port is [`Self::sock_probe_port`] —
    /// fds owned by a process TALKING TO this runner (very often a monitoring
    /// probe). Opposite owner, opposite meaning; see the field above.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) sock_close_wait_remote: Option<u32>,
    /// `ESTABLISHED` sockets on the local port — the live-connection
    /// denominator that makes the two CLOSE_WAIT counts interpretable.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) sock_established_local: Option<u32>,
    /// `TIME_WAIT` sockets on the local port. Normal churn on a busy loopback
    /// API; published so a spike in it is not misread as a leak.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) sock_time_wait_local: Option<u32>,
    /// Which instrument produced the four counts: `'ss' | 'netstat' |
    /// 'unavailable'`, the vocabulary owned by
    /// [`crate::fleet::socket_census::CensusSource::as_str`].
    ///
    /// **`"unavailable"` is a measurement, not a gap.** It says the lane ran
    /// the probe and got nothing usable — no tool on `PATH`, a non-zero exit, a
    /// timeout, an unreadable (localised) state column. A lane that never
    /// probes at all publishes this as `None` together with every counter, and
    /// the two must stay distinguishable: "asked, no answer" and "never asked"
    /// are different facts about a device.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) sock_source: Option<String>,
    /// Per-slice cgroup v2 memory (`ci-runners.slice`, `agent-builds.slice`,
    /// `qontinui-runner.slice`): `memory.current/high/max` and the
    /// `memory.events` `high/max/oom_kill` counters, as a JSON map keyed by
    /// slice (plan `2026-10-19-ci-nodes-run-the-tauri-runner-always-on-as-ci-node-role`
    /// Phase 0b; shape in [`crate::fleet::slice_telemetry`]). **Host lane only**
    /// and Linux only: `None` is UNKNOWN, never 0 — see [`Self::slice_source`].
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) cgroup_slices: Option<serde_json::Value>,
    /// PSI `memory`/`cpu`/`io` `some`/`full` `avg10`/`avg60`, system-wide and
    /// per slice. `None` = unmeasured (not Linux, PSI disabled), never zeroes.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) psi: Option<serde_json::Value>,
    /// `"linux_cgroup_v2"` when the cgroup tree was read, `"not_supported"`
    /// when this host cannot be measured. A lane that never probes (WSL)
    /// publishes `None`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) slice_source: Option<String>,
    /// The top commit consumers on this host (plan
    /// `2026-11-05-devops-a-host-commit-climb-to-99-7-percent-names-no-consumer-and-reads-ok-two-minutes-out`,
    /// D1): ≤ 5 processes by private bytes, plus `scanned` / `unreadable` /
    /// `attributed_private_bytes` so a list that misses the real consumer does
    /// not read like one that names it. Host lane only. `None` — the key is
    /// omitted, UNKNOWN — when the process table could not be enumerated or the
    /// OS has no reader; never an empty list pretending zero.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) top_consumers: Option<crate::fleet::top_consumers::TopConsumers>,
    /// The DYNAMIC per-GPU axes — an array of `{index, util_pct,
    /// mem_used_bytes, power_w, temp_c}`, or the string `"not_supported"` on a
    /// host with no NVIDIA tooling ([`crate::fleet::gpu_sample`]; plan
    /// `2026-10-01-fleet-capacity-page-finds-the-bottleneck-and-the-idle-hardware`
    /// Decision 3). **Host lane only** — set through [`Self::set_gpu`], which
    /// refuses every other lane, because coord nulls `gpu` off the host lane
    /// and counts a decline. `None` (absent from the wire, NULL in coord) is
    /// UNKNOWN: a failed or malformed reading, the census kill switch, a runner
    /// inside a WSL guest. Never 0, and no `measured` entry — see the
    /// `gpu_sample` module docs for why coord cannot take one yet.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) gpu: Option<crate::fleet::gpu_sample::GpuWire>,
    /// Kernel pool, kernel objects and OS spawn latency (plan
    /// `2026-10-19-fleet-is-blind-to-kernel-object-leaks-and-os-process-creation-latency`
    /// D2): `kernel_paged_bytes` … `kernel_source`, flattened so each is its own
    /// top-level key named for its `coord.device_resource_samples` column.
    /// Read by the `os-health` thread on every instance and only COPIED here —
    /// host lane only; every other lane keeps [`ResourceSample::empty`]'s
    /// all-`None`. The fields, their wire names and the NULL rules are
    /// documented on [`crate::os_health::OsHealthSampleFields`].
    #[serde(flatten)]
    pub(crate) os_health: crate::os_health::OsHealthSampleFields,
    /// The lane's workload class census —
    /// [`crate::fleet::workload_census`], one `{class, cpu_pct, rss_bytes,
    /// gpu_mem_bytes, proc_count, root_count}` per non-empty class, at most
    /// [`crate::fleet::workload_census::MAX_WORKLOAD_ENTRIES`].
    ///
    /// **Both lanes, and they are not summable.** The host lane's `wsl_vm`
    /// entry is the whole VM as the host sees it; the `wsl` lane breaks the
    /// same load down from inside the guest. Adding them counts the VM twice.
    ///
    /// `None` — absent from the wire, NULL in coord — when the census is
    /// switched off (`QONTINUI_WORKLOAD_CENSUS=0` or the tenant's
    /// `workload_census_enabled = false`) or the lane could not take one. Never
    /// `Some(vec![])`: an empty census reads as "measured, nothing running".
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) workloads: Option<Vec<WorkloadEntry>>,
    /// `'runner' | 'supervisor' | 'ci-step'`. Distinguishes this row from the
    /// supervisor's host-lane row for the same device.
    pub(crate) source: String,
}

/// Longest [`ResourceSample::spawn_gate_cause`], in characters.
pub(crate) const SPAWN_GATE_CAUSE_MAX_CHARS: usize = 200;

/// The four spawn-gate fields of a host-lane sample, derived from one
/// [`crate::coord_drain_state::CoordDrainSnapshot`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SpawnGateFields {
    pub(crate) state: &'static str,
    pub(crate) since: Option<String>,
    pub(crate) cause: Option<String>,
    pub(crate) deferred_autonomous_count: i32,
}

impl SpawnGateFields {
    /// PURE: map a drain snapshot onto the published vocabulary.
    ///
    /// * a boot read still pending is `unknown` / `boot_read_pending` — the
    ///   runner has not read coord yet, so it can claim nothing, least of all
    ///   `clear`;
    /// * a dispatch role that closes the agent lane is `role_closed`, whatever
    ///   the drain says (the gate checks the role first);
    /// * otherwise the drain state maps 1:1 — except that a `clear` drain
    ///   whose gate still refuses autonomous spawns (no dispatch role served
    ///   or persisted yet) is `unknown` / `dispatch_role_unknown`, and an
    ///   expired `drained` the gate already allows is `clear`. The published
    ///   state is the GATE's answer, never a reading the gate contradicts.
    pub(crate) fn of(snap: &crate::coord_drain_state::CoordDrainSnapshot) -> Self {
        let rfc = |t: chrono::DateTime<chrono::Utc>| t.to_rfc3339();
        let (state, since, cause): (&'static str, Option<String>, Option<String>) =
            if snap.boot_read_pending {
                (
                    "unknown",
                    snap.since.map(rfc),
                    Some("boot_read_pending".into()),
                )
            } else if snap.agent_lane_closed_by_role {
                (
                    "role_closed",
                    // Not `dispatch_role_observed_at`: that is when coord LAST
                    // served the role, which moves on every read, so it would
                    // never say when the lane closed. The runner records no
                    // first-seen instant, so the start is unknown.
                    None,
                    Some(format!(
                        "dispatch_role:{}",
                        snap.dispatch_role.unwrap_or("unknown")
                    )),
                )
            } else {
                match snap.state {
                    "not_enrolled" => ("not_enrolled", None, snap.cause.clone()),
                    "unknown" => ("unknown", snap.since.map(rfc), snap.cause.clone()),
                    "drained" if !snap.autonomous_spawns_allowed => {
                        ("drained", None, snap.reason.clone())
                    }
                    "clear" | "drained" if snap.autonomous_spawns_allowed => ("clear", None, None),
                    "clear" | "drained" => ("unknown", None, Some("dispatch_role_unknown".into())),
                    other => ("unknown", None, Some(format!("unrecognised_state:{other}"))),
                }
            };
        Self {
            state,
            since,
            cause: cause
                .filter(|c| !c.is_empty())
                .map(|c| bound_chars(&c, SPAWN_GATE_CAUSE_MAX_CHARS)),
            deferred_autonomous_count: i32::try_from(snap.deferred_count).unwrap_or(i32::MAX),
        }
    }
}

/// `s` cut to at most `max` characters, always on a char boundary.
pub(crate) fn bound_chars(s: &str, max: usize) -> String {
    s.chars().take(max).collect()
}

/// One lane's saturation reading — a **complete** count/ceiling pair plus the
/// instrument that produced both. The axis the 2026-08-27 fork-exhaustion
/// incident sat at 99.3% of while every memory gauge on the box read ≤ 21%.
///
/// Plan `2026-08-27-fleet-telemetry-has-no-saturation-dimension-but-memory`,
/// Phase 3. The storage is `coord.device_resource_samples`'s `threads_max` /
/// `threads_used` / `pids_max` / `pids_used` / `saturation_source`
/// (qontinui-web migration `fleet_res_tel_04`).
///
/// ## Why this type cannot hold half a pair
///
/// That is the whole reason it is a type and not four `Option` fields, and it
/// is not tidiness. coord grades the saturation axis as soon as a row carries
/// **any** of the four columns (`SaturationInputs::is_unmeasured`), and a count
/// without its ceiling — or a ceiling without its count — is a *real gap*
/// there, so it grades `Unknown`. `Unknown` outranks `Warn` and `Ok` in coord's
/// worst-of `headroom` composition, so publishing half a pair would strip the
/// row of its perfectly good memory and disk verdicts, permanently, for the
/// sake of a number nothing can divide. **Publishing nothing is strictly better
/// than publishing half** — and a publisher that carries no saturation
/// instrument at all (every runner in the fleet until its next start) is
/// skipped by coord rather than graded, which is exactly the shape a lane with
/// no readable ceiling must present.
///
/// The ratio's numerator and denominator are therefore always the same
/// quantity, from the same instrument, in the same read.
///
/// ## NULL, never 0
///
/// A fabricated `0` here does not merely misreport — it **inverts** the
/// reading: `threads_used = 0` renders as perfectly idle on the one axis built
/// to catch a box at 99.3%, and coord's `NULLS LAST` ranking would then promote
/// the blind machine to the front of the dispatch queue. A `0` **ceiling** is
/// worse still: coord's ratio divides by it. Both are rejected in
/// [`Self::new`], which is why every constructor returns `Option`.
///
/// An **unbounded** ceiling — cgroup v2's literal `max`, or a Windows job
/// object with no `JOB_OBJECT_LIMIT_ACTIVE_PROCESS` — is likewise nothing at
/// all, never a sentinel: any non-NULL stand-in would render an unbounded scope
/// as saturated, and "nothing bounds this scope" is a real and important fact
/// (it is precisely what `docker inspect`'s `PidsLimit=<nil>` said during the
/// incident).
///
/// ## One pair per lane, and which one
///
/// A narrower ceiling that actually **bounds** the lane is the binding
/// constraint and wins; where nothing narrower is bounded, the kernel thread
/// table is the binding one. That is exactly the (deliberate, and correct)
/// cross-scope comparison the incident was diagnosed by — 190,840 cgroup tasks
/// against a host-wide `threads-max` of 192,146, correct *because* nothing
/// bounded the cgroup.
///
/// **Exactly one pair is ever written**, whichever arm answered — see
/// [`ResourceSample::set_saturation`], which takes one reading and not four
/// columns. That is what keeps the publisher and the consumer in agreement
/// without them having to share a preference order: coord's `lane_saturation`
/// reads the threads pair first and falls back to pids, so a row carrying
/// *both* would let coord divide by the wider ceiling while the publisher had
/// already decided the narrower one binds. Emitting one pair makes that
/// disagreement unrepresentable rather than merely unlikely.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Saturation {
    counter: SaturationCounter,
    used: i64,
    max: i64,
    source: SaturationSource,
}

/// Which pair of columns a [`Saturation`] fills.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SaturationCounter {
    /// `threads_used` / `threads_max` — the kernel task table.
    Threads,
    /// `pids_used` / `pids_max` — a cgroup or job-object ceiling.
    Pids,
}

impl Saturation {
    /// A reading, or `None` if it is not a complete and usable pair.
    ///
    /// Rejects a missing half, a non-positive ceiling (coord's ratio divides by
    /// it, and a `0` ceiling would render an unbounded lane as saturated) and a
    /// negative count. Every rejection publishes NOTHING for the lane rather
    /// than a partial row — see the type docs.
    fn new(
        counter: SaturationCounter,
        used: Option<i64>,
        max: Option<i64>,
        source: SaturationSource,
    ) -> Option<Self> {
        let (used, max) = (used?, max?);
        (max > 0 && used >= 0).then_some(Self {
            counter,
            used,
            max,
            source,
        })
    }

    /// The kernel task table: `threads_used` / `threads_max`.
    pub(crate) fn threads(
        used: Option<i64>,
        max: Option<i64>,
        source: SaturationSource,
    ) -> Option<Self> {
        Self::new(SaturationCounter::Threads, used, max, source)
    }

    /// A cgroup / job-object PID ceiling: `pids_used` / `pids_max`.
    pub(crate) fn pids(
        used: Option<i64>,
        max: Option<i64>,
        source: SaturationSource,
    ) -> Option<Self> {
        Self::new(SaturationCounter::Pids, used, max, source)
    }

    /// This reading's saturation ratio, `used / max`.
    ///
    /// **Total, not `Option`** — deliberately, and it is the payoff of the
    /// complete-pair invariant above: [`Self::new`] has already rejected a
    /// missing half and a non-positive ceiling, so a reading that exists is
    /// always divisible and no caller has to re-guard the divisor. The
    /// `Option` lives one level up, on whether the lane produced a reading at
    /// all — which is the same place coord puts it (`NULLIF(threads_max, 0)`
    /// guards a *stored* row this publisher never writes).
    pub(crate) fn ratio(self) -> f64 {
        self.used as f64 / self.max as f64
    }

    /// The count half of the pair (never negative — [`Self::new`] refused it).
    pub(crate) fn used(self) -> i64 {
        self.used
    }

    /// The ceiling half of the pair (always positive — [`Self::new`] refused
    /// anything else).
    pub(crate) fn max(self) -> i64 {
        self.max
    }

    /// Which tasks the pair counts: `"threads"` or `"pids"`.
    pub(crate) fn counter_name(self) -> &'static str {
        match self.counter {
            SaturationCounter::Threads => "threads",
            SaturationCounter::Pids => "pids",
        }
    }
}

impl ResourceSample {
    /// Write the launch capacity onto this sample — the only way its five
    /// fields are set. Counts saturate into `i32` (a pathological count must
    /// not wrap to a negative, which reads as room against every line).
    fn set_launch_capacity(&mut self, capacity: &crate::launch_capacity::LaunchCapacity) {
        let narrow = |n: usize| i32::try_from(n).unwrap_or(i32::MAX);
        self.launch_headroom = capacity.headroom.map(narrow);
        self.launch_verdict = Some(capacity.verdict.as_str().to_string());
        self.thread_graded = capacity.graded.map(narrow);
        self.thread_warn_ceiling = capacity.warn.map(narrow);
        self.thread_critical_ceiling = capacity.critical.map(narrow);
    }

    /// Write the spawn-gate reading onto this sample — the only way its four
    /// fields are set.
    fn set_spawn_gate(&mut self, gate: SpawnGateFields) {
        self.spawn_gate_state = Some(gate.state.to_string());
        self.spawn_gate_since = gate.since;
        self.spawn_gate_cause = gate.cause;
        self.deferred_autonomous_count = Some(gate.deferred_autonomous_count);
    }

    fn empty(lane: Lane, lane_instance: Option<String>) -> Self {
        Self {
            lane: lane.as_str().to_string(),
            lane_instance,
            cpu_cores: None,
            load_1m: None,
            cpu_temp_c: None,
            cpu_busy_permille: None,
            load_5m: None,
            load_15m: None,
            psi_memory_some_avg10: None,
            psi_memory_some_avg60: None,
            psi_memory_full_avg10: None,
            psi_memory_full_avg60: None,
            psi_cpu_some_avg10: None,
            psi_cpu_some_avg60: None,
            psi_cpu_full_avg10: None,
            psi_cpu_full_avg60: None,
            psi_io_some_avg10: None,
            psi_io_some_avg60: None,
            psi_io_full_avg10: None,
            psi_io_full_avg60: None,
            oom_kill_total: None,
            boot_id: None,
            measured: None,
            mem_total_bytes: None,
            mem_available_bytes: None,
            commit_total_bytes: None,
            commit_available_bytes: None,
            swap_total_bytes: None,
            swap_used_bytes: None,
            disk_total_bytes: None,
            disk_free_bytes: None,
            disk_mount: None,
            build_slots_total: None,
            build_slots_busy: None,
            build_queue_depth: None,
            ci_jobs_running: None,
            thread_count: None,
            active_terminal_sessions: None,
            launch_headroom: None,
            launch_verdict: None,
            thread_graded: None,
            thread_warn_ceiling: None,
            thread_critical_ceiling: None,
            spawn_gate_state: None,
            spawn_gate_since: None,
            spawn_gate_cause: None,
            deferred_autonomous_count: None,
            live_dispatched_sessions: None,
            blocking_lanes: None,
            threads_max: None,
            threads_used: None,
            pids_max: None,
            pids_used: None,
            saturation_source: None,
            sock_probe_port: None,
            sock_close_wait_local: None,
            sock_close_wait_remote: None,
            sock_established_local: None,
            sock_time_wait_local: None,
            sock_source: None,
            cgroup_slices: None,
            psi: None,
            slice_source: None,
            top_consumers: None,
            gpu: None,
            os_health: crate::os_health::OsHealthSampleFields::default(),
            workloads: None,
            source: "runner".to_string(),
        }
    }

    /// Write the dynamic GPU reading — the only way [`Self::gpu`] is set. On
    /// any lane but `host` it writes nothing: the one-writer rule
    /// (`gpu_sample` module docs) is enforced here, not at the call site.
    fn set_gpu(&mut self, reading: Option<crate::fleet::gpu_sample::GpuWire>) {
        self.gpu = if self.lane == Lane::Host.as_str() {
            reading
        } else {
            None
        };
    }

    /// Write a saturation reading onto this sample — **the only way the five
    /// saturation fields are ever set.**
    ///
    /// `None` leaves all five NULL, which is the correct publish for a lane
    /// with no readable ceiling and is what coord's `is_unmeasured` skip is
    /// built for. There is deliberately no setter that takes the columns
    /// individually: [`Saturation`] documents why half a pair is worse than
    /// silence, and a per-column setter is exactly how that invariant would be
    /// lost at some future call site.
    fn set_saturation(&mut self, reading: Option<Saturation>) {
        let Some(r) = reading else {
            return;
        };
        match r.counter {
            SaturationCounter::Threads => {
                self.threads_used = Some(r.used);
                self.threads_max = Some(r.max);
            }
            SaturationCounter::Pids => {
                self.pids_used = Some(r.used);
                self.pids_max = Some(r.max);
            }
        }
        self.saturation_source = Some(r.source.as_str().to_string());
    }

    /// The `wsl` lane's load triple from its existing procfs `cat`, with a
    /// manifest naming the three load axes (and nothing else it did not try).
    fn set_wsl_load(&mut self, load: Option<crate::fleet::host_axes::LoadAvg>) {
        use crate::fleet::host_axes::{Measured, AXIS_LOAD_15M, AXIS_LOAD_1M, AXIS_LOAD_5M};
        let m = Measured::from_read(&load).as_str().to_string();
        if let Some(l) = load {
            self.load_1m = Some(l.one);
            self.load_5m = Some(l.five);
            self.load_15m = Some(l.fifteen);
        }
        self.measured = Some(
            [AXIS_LOAD_1M, AXIS_LOAD_5M, AXIS_LOAD_15M]
                .iter()
                .map(|a| (a.to_string(), m.clone()))
                .collect(),
        );
    }

    /// Write the §3.4 kernel pressure axes and their manifest — the ONLY way
    /// the load/PSI/OOM/boot fields are set, so the values and the manifest
    /// that explains their absence always come from one reading.
    pub(crate) fn set_host_axes(&mut self, a: &crate::fleet::host_axes::HostAxes) {
        if let Some(l) = a.load {
            self.load_1m = Some(l.one);
            self.load_5m = Some(l.five);
            self.load_15m = Some(l.fifteen);
        }
        let split = |p: Option<crate::fleet::host_axes::Psi>| {
            let p = p.unwrap_or_default();
            (
                p.some.map(|x| x.0),
                p.some.map(|x| x.1),
                p.full.map(|x| x.0),
                p.full.map(|x| x.1),
            )
        };
        (
            self.psi_memory_some_avg10,
            self.psi_memory_some_avg60,
            self.psi_memory_full_avg10,
            self.psi_memory_full_avg60,
        ) = split(a.psi_memory);
        (
            self.psi_cpu_some_avg10,
            self.psi_cpu_some_avg60,
            self.psi_cpu_full_avg10,
            self.psi_cpu_full_avg60,
        ) = split(a.psi_cpu);
        (
            self.psi_io_some_avg10,
            self.psi_io_some_avg60,
            self.psi_io_full_avg10,
            self.psi_io_full_avg60,
        ) = split(a.psi_io);
        self.oom_kill_total = a.oom_kill_total;
        self.boot_id = a.boot_id.clone();
        self.measured = (!a.measured.is_empty()).then(|| a.measured.clone());
    }

    /// Overwrite each flat `psi_<res>_*` group from `psi.system.<res>` when
    /// that resource is present there, so a row never carries two
    /// disagreeing readings of system PSI. A resource absent from
    /// `psi.system` keeps the value [`Self::set_host_axes`] wrote.
    pub(crate) fn align_flat_psi_with_system(&mut self) {
        let Some(system) = self.psi.as_ref().and_then(|p| p.get("system")).cloned() else {
            return;
        };
        let pick = |res: &str, line: &str, avg: &str| {
            system
                .get(res)
                .and_then(|r| r.get(line))
                .and_then(|l| l.get(avg))
                .and_then(serde_json::Value::as_f64)
        };
        let group = |res: &str| {
            system.get(res).map(|_| {
                (
                    pick(res, "some", "avg10"),
                    pick(res, "some", "avg60"),
                    pick(res, "full", "avg10"),
                    pick(res, "full", "avg60"),
                )
            })
        };
        if let Some(g) = group("memory") {
            (
                self.psi_memory_some_avg10,
                self.psi_memory_some_avg60,
                self.psi_memory_full_avg10,
                self.psi_memory_full_avg60,
            ) = g;
        }
        if let Some(g) = group("cpu") {
            (
                self.psi_cpu_some_avg10,
                self.psi_cpu_some_avg60,
                self.psi_cpu_full_avg10,
                self.psi_cpu_full_avg60,
            ) = g;
        }
        if let Some(g) = group("io") {
            (
                self.psi_io_some_avg10,
                self.psi_io_some_avg60,
                self.psi_io_full_avg10,
                self.psi_io_full_avg60,
            ) = g;
        }
    }
}

/// Wire shape of `POST /coord/devices/{device_id}/resource-sample`.
///
/// Batched because one tick emits every lane the machine has, and two POSTs
/// for one observation instant would let a lane land without its sibling — the
/// exact "9 GB free WSL beside a 900 MB host" reading §C3 forbids. Mirrors
/// `agent_worktree::census::WorktreeCensusReq`'s envelope (`device_id` +
/// optional `tenant_id` + rows) rather than inventing a second push shape.
#[derive(Debug, Clone, Serialize, PartialEq)]
pub(crate) struct ResourceSampleReq {
    pub(crate) device_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) tenant_id: Option<String>,
    pub(crate) sampled_at: String,
    pub(crate) samples: Vec<ResourceSample>,
}

// ---------------------------------------------------------------------------
// Probes
// ---------------------------------------------------------------------------

/// Available **commit** in bytes, or `None` when it cannot be determined.
///
/// This is the one memory quantity the runner's guards and the A1 snapshot
/// agree on (plan §A3). On Windows it reports free COMMIT (`ullAvailPageFile`),
/// NOT free physical RAM: the binding constraint for a big rustc here is the
/// commit limit, and builds have died at ~90% commit while free-physical still
/// looked healthy. `qontinui-supervisor::build_monitor::available_commit_bytes`
/// and `cargo-guard.sh` read the same underlying number by design — before this
/// plan `ci_node` was the **only** lane on a different quantity
/// (`sysinfo::System::available_memory()`, which on Windows is
/// physical-available), so its 4 GiB floor and the supervisor's 5 GiB floor were
/// not comparable at all. They are now.
///
/// Off Windows this falls back to sysinfo's `available_memory()` (MemAvailable
/// on Linux), which is the closest honest equivalent.
pub(crate) fn available_commit_bytes() -> Option<u64> {
    memory_status().map(|m| m.commit_available)
}

/// Available **physical** memory in bytes, or `None` when it cannot be
/// determined. Same `Option` fail-OPEN contract as [`available_commit_bytes`].
///
/// ## What the quantity is
///
/// On Windows this is `MEMORYSTATUSEX::ullAvailPhys` — the "Available" figure
/// Task Manager and `Get-Counter '\Memory\Available Bytes'` show, which is
/// **free + zero + standby**. It is deliberately NOT the `FreeAndZeroPageList`
/// "Free" counter: standby pages are cached but instantly reclaimable, so a
/// healthy Windows box reads ~0.01 GB "Free" essentially all the time and any
/// floor placed on that counter would fire permanently. "Available" is the
/// number that actually answers "can another `rustc` get its working set".
///
/// Off Windows this is sysinfo's `available_memory()` (`MemAvailable` on
/// Linux), the same kernel-computed reclaim-aware estimate — which is exactly
/// the equivalence [`available_commit_bytes`]'s own doc already argues for its
/// non-Windows fallback.
///
/// ## Why a SECOND sensor, not a replacement
///
/// Free commit and free physical are different pools and they fail
/// independently. Measured during the 2026-08-08 session kills: free commit sat
/// at ~30-41 GB (6-10x every floor in the fleet, so every commit floor read
/// healthy) while free physical was 0.36-0.63 GB and `rustc` was dying with
/// `0xc0000409` / `os error 1455`. A box can also be commit-starved with
/// physical to spare — which is the case [`available_commit_bytes`] documents
/// and is why that probe keeps its callers and its §A3 convergence with
/// `qontinui-supervisor` and `cargo-guard.sh` untouched. Watch both; neither
/// subsumes the other.
// Phase 1 only PRODUCES this figure; Phase 2 of the plan is what gives it a
// floor and its first production consumer. Until then the only callers are the
// tests that pin its coherence, so the lint would fire on a correct, deliberate
// half-step.
#[allow(dead_code)]
pub(crate) fn available_phys_bytes() -> Option<u64> {
    memory_status().map(|m| m.phys_available)
}

/// One `GlobalMemoryStatusEx` reading: both memory pools the OS reports.
///
/// The Windows call fills a whole `MEMORYSTATUSEX` whether we look at it or
/// not, so carrying the physical pair alongside the commit pair costs **zero**
/// extra syscalls — which is the whole reason Phase 1 of plan
/// `2026-08-08-memory-floors-watch-commit-and-physical` is behaviour-neutral.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct MemoryStatus {
    /// `ullTotalPageFile` — the commit limit. Off Windows this is `MemTotal`,
    /// NOT the kernel's `CommitLimit`: it is the total paired with
    /// [`Self::commit_available`], which is what a ratio needs.
    pub(super) commit_total: u64,
    /// `ullAvailPageFile` — free commit. Plan §A3's converged number.
    pub(super) commit_available: u64,
    /// `ullTotalPhys` — installed physical RAM visible to the OS.
    pub(super) phys_total: u64,
    /// `ullAvailPhys` — "Available" physical (free + zero + standby), NOT the
    /// `FreeAndZeroPageList` "Free" counter. See [`available_phys_bytes`].
    pub(super) phys_available: u64,
}

/// Both memory pairs in bytes, from ONE OS call. `None` when the call fails —
/// callers fail OPEN.
///
/// Every successful reading is also handed to
/// `qontinui_runner_lib::util::resource_exhaustion::note_memory_reading`, so
/// the allocation-failure breadcrumb — which runs inside a failing allocator
/// and may not call the OS or allocate — can report the last reading this
/// runner took (plan
/// `2026-09-23-resource-guard-floors-are-constants-and-the-runners-own-git-spawns-are-ungated`
/// Phase 0). Zero extra syscalls: it records what the spawn gate, the publisher
/// and `/health` ([`super::machine_capability::probe`]) were reading anyway.
pub(super) fn memory_status() -> Option<MemoryStatus> {
    let m = read_memory_status()?;
    qontinui_runner_lib::util::resource_exhaustion::note_memory_reading(m.into());
    Some(m)
}

impl From<MemoryStatus> for qontinui_runner_lib::util::resource_exhaustion::MemoryReading {
    fn from(m: MemoryStatus) -> Self {
        Self {
            free_commit: m.commit_available,
            commit_limit: m.commit_total,
            free_phys: m.phys_available,
        }
    }
}

/// A live reading in the shape the spawn-failure classifier's edge event
/// carries — registered with
/// `resource_exhaustion::register_memory_reader` at startup, because the lib
/// cannot name this bin-only module. Reading it also refreshes the cache.
pub(crate) fn exhaustion_memory_reading(
) -> Option<qontinui_runner_lib::util::resource_exhaustion::MemoryReading> {
    memory_status().map(Into::into)
}

/// The OS call behind [`memory_status`].
fn read_memory_status() -> Option<MemoryStatus> {
    #[cfg(windows)]
    {
        use windows_sys::Win32::System::SystemInformation::{GlobalMemoryStatusEx, MEMORYSTATUSEX};
        let mut status: MEMORYSTATUSEX = unsafe { std::mem::zeroed() };
        status.dwLength = std::mem::size_of::<MEMORYSTATUSEX>() as u32;
        // SAFETY: `status` is a correctly-sized, zeroed MEMORYSTATUSEX with
        // `dwLength` set as the API requires; the call only writes into it.
        let ok = unsafe { GlobalMemoryStatusEx(&mut status) };
        if ok == 0 {
            return None;
        }
        // The buffer already holds all four; discarding the physical pair here
        // is precisely the defect this plan closes — every floor in the fleet
        // watched commit and nothing watched the pool that killed sessions.
        Some(MemoryStatus {
            commit_total: status.ullTotalPageFile,
            commit_available: status.ullAvailPageFile,
            phys_total: status.ullTotalPhys,
            phys_available: status.ullAvailPhys,
        })
    }
    #[cfg(not(windows))]
    {
        let mut sys = sysinfo::System::new();
        sys.refresh_memory();
        let avail = sys.available_memory();
        let total = sys.total_memory();
        // Off Windows there is one pool, so both pairs are the same reading:
        // `MemAvailable` is the honest physical equivalent AND the closest
        // honest commit equivalent — exactly the argument
        // `available_commit_bytes`'s own doc already makes for this fallback.
        (avail > 0).then_some(MemoryStatus {
            commit_total: total,
            commit_available: avail,
            phys_total: total,
            phys_available: avail,
        })
    }
}

/// Cumulative CPU time counters, in arbitrary but consistent units (100 ns
/// ticks on Windows, USER_HZ jiffies on Linux). `busy` excludes idle.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct CpuTimes {
    pub(crate) idle: u64,
    pub(crate) total: u64,
}

/// Busy permille between two cumulative readings, clamped to 0..=1000.
/// `None` when no time elapsed or a counter went backwards (UNKNOWN, not 0).
pub(crate) fn cpu_busy_permille_between(prev: CpuTimes, cur: CpuTimes) -> Option<i32> {
    let total = cur.total.checked_sub(prev.total)?;
    let idle = cur.idle.checked_sub(prev.idle)?;
    if total == 0 {
        return None;
    }
    let busy = total.saturating_sub(idle);
    let permille = (u128::from(busy) * 1000 / u128::from(total)).min(1000);
    Some(permille as i32)
}

/// Advance the previous-reading slot and return the delta since it. The first
/// call (empty slot) stores the reading and returns `None`.
pub(crate) fn advance_cpu_busy(slot: &mut Option<CpuTimes>, cur: CpuTimes) -> Option<i32> {
    let prev = slot.replace(cur);
    prev.and_then(|p| cpu_busy_permille_between(p, cur))
}

#[cfg(windows)]
fn read_cpu_times() -> Option<CpuTimes> {
    use windows_sys::Win32::Foundation::FILETIME;
    use windows_sys::Win32::System::Threading::GetSystemTimes;
    let zero = FILETIME {
        dwLowDateTime: 0,
        dwHighDateTime: 0,
    };
    let (mut idle, mut kernel, mut user) = (zero, zero, zero);
    // SAFETY: three valid out-pointers to FILETIME structs.
    let ok = unsafe { GetSystemTimes(&mut idle, &mut kernel, &mut user) };
    if ok == 0 {
        return None;
    }
    let ft = |f: FILETIME| (u64::from(f.dwHighDateTime) << 32) | u64::from(f.dwLowDateTime);
    // Kernel time INCLUDES idle time on Windows.
    Some(CpuTimes {
        idle: ft(idle),
        total: ft(kernel).checked_add(ft(user))?,
    })
}

/// Parse the aggregate `cpu ` line of `/proc/stat`.
#[cfg(any(not(windows), test))]
pub(crate) fn parse_proc_stat_cpu(text: &str) -> Option<CpuTimes> {
    let line = text.lines().find(|l| l.starts_with("cpu "))?;
    let v: Vec<u64> = line
        .split_whitespace()
        .skip(1)
        .map(|x| x.parse().ok())
        .collect::<Option<Vec<_>>>()?;
    if v.len() < 4 {
        return None;
    }
    // user nice system idle iowait irq softirq steal (guest is already in user).
    let idle = v[3].checked_add(v.get(4).copied().unwrap_or(0))?;
    let total = v.iter().take(8).try_fold(0u64, |a, x| a.checked_add(*x))?;
    Some(CpuTimes { idle, total })
}

#[cfg(not(windows))]
fn read_cpu_times() -> Option<CpuTimes> {
    parse_proc_stat_cpu(&std::fs::read_to_string("/proc/stat").ok()?)
}

/// Host CPU busy permille since the previous call; `None` on the first call.
fn sample_cpu_busy_permille() -> Option<i32> {
    static PREV: std::sync::Mutex<Option<CpuTimes>> = std::sync::Mutex::new(None);
    let cur = read_cpu_times()?;
    let mut slot = PREV.lock().unwrap_or_else(|e| e.into_inner());
    advance_cpu_busy(&mut slot, cur)
}

/// Accepted RAW sysfs range, millidegrees Celsius: `1..=150000`, i.e. a
/// converted `0.001..=150` C. Raw `0` is rejected on purpose (a stuck or
/// unavailable sensor reads 0, and "0 C" must never become a datum), and so is
/// any negative raw value (a driver error sentinel such as `-1`). This is the
/// unified collector rule mirrored by the supervisor follow-up.
const CPU_TEMP_RAW_MIN_MILLI: i64 = 1;
const CPU_TEMP_RAW_MAX_MILLI: i64 = 150_000;

/// Parse one sysfs temperature file body (millidegrees Celsius) into Celsius.
/// `None` on empty or non-numeric text or a raw value outside
/// [`CPU_TEMP_RAW_MIN_MILLI`]..=[`CPU_TEMP_RAW_MAX_MILLI`]. `/1000` is applied
/// exactly once, here, so the wire is always Celsius.
fn parse_millidegrees_c(text: &str) -> Option<f64> {
    let milli: i64 = text.trim().parse().ok()?;
    (CPU_TEMP_RAW_MIN_MILLI..=CPU_TEMP_RAW_MAX_MILLI)
        .contains(&milli)
        .then(|| milli as f64 / 1000.0)
}

/// Read the CPU package temperature from a sysfs tree rooted at `sys_root`
/// (`/sys` in production; a fake tree in tests).
///
/// 1. The MAX valid `temp` over ALL `class/thermal/thermal_zone*` whose `type`
///    is exactly `x86_pkg_temp` (independent of directory order).
/// 2. If no such zone yields a valid value: the MAX valid `temp*_input` over
///    ALL `class/hwmon/hwmon*` whose `name` is exactly `coretemp`.
///
/// A directory or file that cannot be read or parsed is skipped, never
/// escalated: it contributes nothing, and the remaining readings still count.
/// `None` only when nothing valid was found (UNKNOWN, never zero).
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
fn read_cpu_package_temp_c(sys_root: &std::path::Path) -> Option<f64> {
    fn read(p: std::path::PathBuf) -> Option<String> {
        std::fs::read_to_string(p).ok()
    }
    fn max_of(a: Option<f64>, b: Option<f64>) -> Option<f64> {
        match (a, b) {
            (Some(x), Some(y)) => Some(x.max(y)),
            (x, None) => x,
            (None, y) => y,
        }
    }
    // An unreadable directory yields no entries rather than an error.
    fn entries(dir: std::path::PathBuf, prefix: &str) -> Vec<std::path::PathBuf> {
        std::fs::read_dir(dir)
            .into_iter()
            .flatten()
            .flatten()
            .filter(|e| e.file_name().to_string_lossy().starts_with(prefix))
            .map(|e| e.path())
            .collect()
    }

    let zones = entries(sys_root.join("class/thermal"), "thermal_zone")
        .into_iter()
        .filter(|z| read(z.join("type")).is_some_and(|t| t.trim() == "x86_pkg_temp"))
        .filter_map(|z| read(z.join("temp")).and_then(|t| parse_millidegrees_c(&t)))
        .fold(None, |m, c| max_of(m, Some(c)));
    if zones.is_some() {
        return zones;
    }

    entries(sys_root.join("class/hwmon"), "hwmon")
        .into_iter()
        .filter(|h| read(h.join("name")).is_some_and(|n| n.trim() == "coretemp"))
        .flat_map(|h| entries(h, "temp"))
        .filter(|p| p.to_string_lossy().ends_with("_input"))
        .filter_map(|p| read(p).and_then(|t| parse_millidegrees_c(&t)))
        .fold(None, |m, c| max_of(m, Some(c)))
}

/// Collect the `host` lane. Blocking (sysinfo refresh + a disk enumeration), so
/// callers run it on a blocking pool.
///
/// **Not for the spawn gate.** The disk enumeration walks every volume the OS
/// reports — including disconnected network and removable drives, which block
/// until the OS gives up — and this also reads the `ci_node` settings and
/// computes build occupancy. That is the right cost for a 30 s publish and the
/// wrong cost immediately before a PTY opens on a tokio worker, so the gate
/// takes [`spawn_gate_reading`] instead (plan
/// `2026-08-07-runner-resource-guard-and-session-protection.md` §Part A).
fn collect_host_lane() -> ResourceSample {
    let mut s = ResourceSample::empty(Lane::Host, None);

    s.cpu_cores = std::thread::available_parallelism()
        .ok()
        .map(|n| n.get().min(i32::MAX as usize) as i32);

    // Swap: published ONLY where it is a real, independently-measured pagefile
    // figure. On Windows sysinfo derives it from the commit charge, so
    // publishing it as `swap_used_bytes` would hand coord's §B1 ranking the
    // commit reading a second time under a Linux name — and the ranking leads
    // on swap precisely because it is meant to be the *other* signal. The
    // Windows host lane carries `commit_*` instead, which is the honest one;
    // the `wsl` lane carries real swap from `/proc/meminfo`. Same rule the
    // local guard follows in `ci_node::admission::probe_headroom`.
    #[cfg(not(windows))]
    {
        let mut sys = sysinfo::System::new();
        sys.refresh_memory();
        let swap_total = sys.total_swap();
        if swap_total > 0 {
            s.swap_total_bytes = Some(swap_total);
            s.swap_used_bytes = Some(sys.used_swap());
        }
    }

    // One reading fills BOTH the physical pair and the commit pair. Two
    // consequences worth stating: the publisher path no longer pays a second
    // sysinfo memory refresh just to restate what `GlobalMemoryStatusEx`
    // already returned, and the spawn gate and the fleet dashboard are now
    // literally the same reading rather than two probes of the same quantity —
    // `spawn_gate_reading` calls this identical function.
    let memory = memory_status();
    if let Some(m) = memory {
        if m.phys_total > 0 {
            s.mem_total_bytes = Some(m.phys_total);
            s.mem_available_bytes = Some(m.phys_available);
        }
        s.commit_total_bytes = Some(m.commit_total);
        s.commit_available_bytes = Some(m.commit_available);
    }

    // Load 1/5/15, PSI, the oom_kill counter and boot_id, with a manifest
    // naming which were measured. Windows has no load average (sysinfo
    // returns zeros there) and no PSI: its manifest says `not_supported` and
    // the values stay NULL — a fabricated 0.0 would render as "idle" on a
    // saturated box.
    s.set_host_axes(&crate::fleet::host_axes::collect());

    // Linux only: Windows has no unprivileged package-temperature interface and
    // `sysinfo`'s `component` feature is deliberately not enabled.
    #[cfg(target_os = "linux")]
    {
        s.cpu_temp_c = read_cpu_package_temp_c(std::path::Path::new("/sys"));
    }

    s.cpu_busy_permille = sample_cpu_busy_permille();

    // Same volume probe the disk floor gates on, so the dashboard's disk figure
    // and the gate's are literally one reading.
    if let Some(root) = crate::agent_runtime::qontinui_root_dir() {
        if let Some(volume) = crate::ci_node::admission::probe_volume_for(&root) {
            s.disk_mount = Some(volume.mount.to_string_lossy().to_string());
            s.disk_total_bytes = Some(volume.total);
            s.disk_free_bytes = Some(volume.available);
        }
    }

    // The runner's build lane IS its `ci_node` executor, so slots and CI jobs
    // are the same occupancy read two ways. The supervisor publishes the
    // Windows build pool's slots under `source='supervisor'`. The total is what
    // admission admits against: with the capacity model (plan 2026-11-05
    // Phase 7) an unset capacity follows the box's load, so busy can briefly
    // read above total after the model lowers it.
    //
    // One settings load serves this block and the commit-ladder shadow below.
    let settings = crate::settings::load_settings();
    let ci = &settings.ci_node;
    let (running, queued) = crate::ci_node::admission::occupancy();
    if ci.enabled {
        s.build_slots_total =
            Some(ci.effective_max_concurrent_builds().min(i32::MAX as u32) as i32);
    }
    s.build_slots_busy = Some(running.min(i32::MAX as usize) as i32);
    s.build_queue_depth = Some(queued.min(i32::MAX as usize) as i32);
    s.ci_jobs_running = Some(running.min(i32::MAX as usize) as i32);

    // Judge the reading this sample publishes against the shipped memory ladder
    // and the two machine-scaled candidates, and count where they differ (plan
    // `2026-09-23-resource-guard-floors-are-constants-and-the-runners-own-git-spawns-are-ungated`,
    // Phase 2). SHADOW: it changes no verdict and adds nothing to the wire. It
    // sits here because this loop already holds every input and is off every
    // spawn path; it adds two short locks and no reading.
    crate::resource_guard::commit_ladder::note_sample(
        memory.map(|m| m.commit_total),
        memory.map(|m| m.commit_available),
        &settings.session_guard,
    );

    // The spawn-pressure pair (plan
    // `2026-08-30-load-aware-spawn-admission-control`, Phase 3b). Pure
    // observability: Phases 1 and 2 already apply the back-pressure locally, and
    // publishing the two numbers is what lets the fleet dashboard say "this
    // device is spawn-throttled" without anyone reading runner logs.
    //
    // **Host lane only, and this is the whole placement argument.** Both figures
    // describe the runner PROCESS and the DEVICE it runs on — not a WSL VM, not
    // a container. The `wsl` lane measures a different kernel with a different
    // task table and holds no PTY of this runner's; attaching a process-scoped
    // number to it would attribute the count to a pool that does not own it, and
    // a dashboard reading a per-lane row could not tell the difference. Every
    // other lane therefore keeps `ResourceSample::empty`'s `None` — UNKNOWN,
    // which is exactly true of them.
    //
    // Cost: on Windows `thread_count_reading` walks a ToolHelp thread snapshot,
    // which is comparatively expensive. That is the RIGHT cost here for the same
    // reason this function's own doc gives for the volume enumeration — a 30 s
    // publish loop can afford it — and the wrong cost on the synchronous spawn
    // path, which is why `spawn_gate_reading` deliberately carries neither of
    // these readings. It already has its own thread reading through
    // `resource_guard::evaluate_threads`, taken at the instant it decides.
    s.thread_count =
        crate::health_monitor::thread_count_reading().map(|n| n.min(i32::MAX as usize) as i32);
    s.active_terminal_sessions = live_terminal_session_count();

    // Fold this tick into the at-rest thread floor the guard re-bases its
    // ceilings onto. Both readings were just taken, on the same tick, two lines
    // apart — which is exactly why the baseline lives off THIS loop and needs
    // no sensor, timer or registry reach of its own. Either one UNKNOWN records
    // nothing; see `record_at_rest_sample`.
    crate::resource_guard::record_at_rest_sample(
        s.thread_count.and_then(|n| usize::try_from(n).ok()),
        s.active_terminal_sessions
            .and_then(|n| usize::try_from(n).ok()),
    );

    // The launch capacity coord admits against (plan
    // `2026-11-14-coord-spawn-admission-uses-the-runners-own-launch-ceiling`
    // Phase 2): judged against the SAME memory reading this sample publishes
    // (the `memory` taken above), plus the live thread reading — this function
    // already runs inside `spawn_blocking_tracked`, so the synchronous
    // thread-table read never lands on an async worker. Host lane only, for the
    // spawn-pressure pair's placement reason: it is this runner PROCESS's
    // admission, which no other lane owns.
    s.set_launch_capacity(&crate::launch_capacity::live_with_memory((
        Lane::Host.as_str(),
        memory.map(|m| m.commit_available),
        memory.map(|m| m.phys_available),
    )));

    // This runner's own autonomous-spawn gate and the coord-dispatched sessions
    // it hosts (plan
    // `2026-12-03-coord-admission-reads-runner-load-and-the-tenant-in-flight-cap-stops-starving-repair-lanes`
    // Phase 2). The gate is the cached drain snapshot — one mutex, no I/O — so
    // a sample can carry `unknown` while the heartbeat that would clear it is
    // failing, which is the case the field exists for. Host lane only, for the
    // launch capacity's placement reason.
    s.set_spawn_gate(SpawnGateFields::of(&crate::coord_drain_state::snapshot()));
    s.live_dispatched_sessions = crate::fleet::dispatched_sessions::live_census();

    s.blocking_lanes = Some(
        tracked_blocking_by_thread()
            .into_iter()
            .map(|(k, v)| (k, v.min(u32::MAX as usize) as u32))
            .collect(),
    );

    // The saturation axis — the third one, and the one the 2026-08-27 incident
    // sat at 99.3% of while every field above it read healthy.
    s.set_saturation(host_saturation());

    // The socket axis (plan
    // `2026-08-31-devops-runner-9876-accept-path-starved-by-close-wait-sockets`,
    // Phases 1 and 2c). The fourth axis, and the one the 2026-08-31 incident
    // was argued over with NO instrument at all: both of its causal claims were
    // refuted by a hand-run measurement afterwards, and the surviving finding
    // was that nothing in the fleet could have shown either.
    //
    // **Host lane only, and the argument is the same one the spawn-pressure
    // pair above makes.** The port is a socket on THIS device's loopback,
    // served by THIS process. The `wsl` lane is a different network namespace
    // whose table contains none of these sockets; publishing a count there
    // would attribute it to a stack that does not hold it, and a per-lane
    // reader could not tell afterwards. `collect_wsl_lane` therefore keeps
    // `ResourceSample::empty`'s `None`s, which correctly read as "this lane
    // does not measure sockets" — distinct from the `"unavailable"` below,
    // which reads as "this lane asked and got no answer".
    //
    // Cost: one short-lived `ss`/`netstat` fork, hard-bounded at 3s. The right
    // cost on a 30s publish loop for the same reason this function's own doc
    // gives for the volume enumeration, and the wrong one on the synchronous
    // spawn path — which is why `spawn_gate_reading` carries none of it.
    let probe_port = crate::mcp::types::bound_port();
    s.sock_probe_port = Some(probe_port);
    match crate::fleet::socket_census::collect(probe_port) {
        Some(census) => {
            s.sock_close_wait_local = Some(census.close_wait_local);
            s.sock_close_wait_remote = Some(census.close_wait_remote);
            s.sock_established_local = Some(census.established_local);
            s.sock_time_wait_local = Some(census.time_wait_local);
            s.sock_source = Some(census.source.as_str().to_string());
        }
        // Counters stay NULL — UNKNOWN, never 0 — while the source records that
        // the probe RAN. Publishing zeroes here would render a starved accept
        // path as a healthy one on the only axis that can see it.
        None => {
            s.sock_source = Some(
                crate::fleet::socket_census::CensusSource::Unavailable
                    .as_str()
                    .to_string(),
            );
        }
    }

    // Per-slice cgroup memory + PSI (plan 2026-10-19-ci-nodes-run-the-tauri-
    // runner-always-on-as-ci-node-role, Phase 0b). Host lane only, for the
    // socket census's reason: the `wsl` lane is a different cgroup tree. Off
    // Linux this stamps `slice_source = "not_supported"` and nothing else.
    let t = crate::fleet::slice_telemetry::collect();
    s.cgroup_slices = t.cgroup_slices;
    s.psi = t.psi;
    s.slice_source = t.slice_source;
    // One reading per row: the flat `psi_*` columns and `psi.system` describe
    // the same quantity, so where the slice reader saw system PSI the flat
    // fields are taken from it rather than from host_axes' earlier read.
    s.align_flat_psi_with_system();
    // Kernel pool, kernel objects and OS spawn latency: COPIED from the
    // `os-health` thread's cached snapshot, never read here — that thread runs
    // on every instance and owns the cadence (plan
    // `2026-10-19-fleet-is-blind-to-kernel-object-leaks-and-os-process-creation-latency`
    // D1). Host lane only, for the same reason as the spawn-pressure pair: the
    // `wsl` lane is a different kernel.
    s.os_health = crate::os_health::sample_fields();

    // The dynamic GPU axes (plan
    // `2026-10-01-fleet-capacity-page-finds-the-bottleneck-and-the-idle-hardware`,
    // Decision 3): one bounded, single-flight `nvidia-smi` per tick through the
    // inventory's own runner. Forks, which is why it is HERE — this function
    // runs under `spawn_blocking_tracked` (see `collect`), never on an async
    // worker. Host lane only (one writer per GPU); `set_gpu` enforces it.
    s.set_gpu(crate::fleet::gpu_sample::host_gpu());

    // The workload axis (plan
    // `2026-10-01-fleet-capacity-page-finds-the-bottleneck-and-the-idle-hardware`,
    // Phase 2): which class of workload the CPU and memory above is spent on.
    // One long-lived process table refreshed once per tick, so the tick is the
    // CPU diff window; the census logs its own duration against its ≤ 50 ms
    // p95 budget.
    s.workloads = workload_census::host_workloads();

    // Top commit consumers (plan
    // `2026-11-05-devops-a-host-commit-climb-to-99-7-percent-names-no-consumer-and-reads-ok-two-minutes-out`,
    // D1). Host lane only, for the socket census's reason: the `wsl` lane is a
    // different process table. A ToolHelp snapshot plus one `OpenProcess` per
    // process on Windows, a `/proc` walk on Linux — and NO child process:
    // a host near commit exhaustion cannot be relied on to spawn one
    // (`0xc0000142`), which is exactly when this reading matters.
    s.top_consumers = crate::fleet::top_consumers::collect();

    s
}

/// Live terminal sessions in the process-global `TerminalManager`, or `None`.
///
/// Reaches the manager the same way [`crate::agent_runtime`]'s
/// `live_terminal_predicate` does — the process-global `AppHandle` slot, then
/// `try_state` — rather than threading an `AppHandle` down through the sampler,
/// which has none: it runs on `spawn_blocking` off a periodic loop.
///
/// **Three distinct failures, one honest answer: `None`.**
///
/// * no `AppHandle` (headless, unit test, or the runner still starting up),
/// * no managed `TerminalManager` state,
/// * a poisoned registry mutex ([`crate::terminal::TerminalManager::count_checked`]).
///
/// `Some(0)` is reserved for the one case that is actually a measurement — a
/// live manager holding no sessions. Collapsing the three above into it would
/// publish "this device is idle" for a device that did not answer, which on a
/// `NULLS LAST` ranking is worse than publishing nothing at all. See
/// [`ResourceSample::active_terminal_sessions`].
pub(crate) fn live_terminal_session_count() -> Option<i32> {
    use std::sync::Arc;
    let app = crate::tauri_app_handle::current()?;
    let manager = tauri::Manager::try_state::<Arc<crate::terminal::TerminalManager>>(&app)?;
    manager
        .count_checked()
        .map(|n| n.min(i32::MAX as usize) as i32)
}

/// The `(lane, free commit, free physical)` reading the spawn gate decides on —
/// the whole reading, nothing else.
///
/// Plan `2026-08-07-runner-resource-guard-and-session-protection.md` §Part A.
/// The terminal-spawn gate needs a verdict before it opens a PTY: the ~30 s
/// publish cadence plus a coord round-trip is far too slow for that decision,
/// and the gate has to keep working when coord is unreachable — which is
/// exactly when the box is most likely to be under load.
///
/// ## Why not [`collect_host_lane`]'s whole sample
///
/// [`crate::resource_guard::evaluate`] consults exactly two things: which lane
/// the reading is from, and how much commit is free. The publisher's sample
/// additionally refreshes sysinfo, enumerates EVERY volume on the box (network
/// and removable drives included — a disconnected mount blocks until the OS
/// gives up), reads the `ci_node` settings and computes build occupancy. None of
/// that reaches the verdict, and `TerminalSession::spawn` is called
/// SYNCHRONOUSLY on a tokio worker from every unattended spawn seam, so a stalled
/// mount would park a runtime worker on the way to opening a PTY. This is one
/// [`available_commit_bytes`] call: microseconds, no allocation, no volume probe,
/// no settings read — the "a few milliseconds, no I/O" the plan's §Part D step 1
/// actually asks for.
///
/// ## Carrying the physical figure too does not weaken that argument
///
/// It cannot: `GlobalMemoryStatusEx` fills the physical pair into the same
/// buffer on the same call whether we read it out or not, so the second reading
/// is a struct-field read, not a probe. This is still ONE OS call, and the
/// "smallest reading that answers the question" argument above survives intact —
/// it is an argument against extra SYSCALLS and extra LOCKS (the thread
/// snapshot, the `TerminalManager` mutex — see
/// `the_spawn_gate_reading_did_not_grow_the_spawn_pressure_probes`), not against
/// fields we have already paid for. Do not re-litigate it by splitting this into
/// two calls.
///
/// The gate and the fleet dashboard still agree on the QUANTITY: both read free
/// commit through this same [`memory_status`], plan §A3's converged number —
/// and since [`collect_host_lane`] now fills its own `mem_*` and `commit_*`
/// fields from that identical function, they agree on the physical figure too.
/// They are two instants of one metric rather than one instant shared, which is
/// all a spawn-time verdict can honestly claim anyway — the published row is up
/// to [`SAMPLE_DEFAULT_SECS`] old by the time a PTY opens.
///
/// ## Host lane ONLY, deliberately
///
/// No WSL lane here, and adding one would be a regression. The WSL probe forks
/// `wsl.exe` under [`WSL_PROBE_TIMEOUT`] (5 s); a pre-PTY gate that can stall
/// five seconds on a wedged or cold-starting WSL VM is a worse user-facing
/// failure than the one it prevents. The host lane is also the *correct* lane
/// for the question: `pageReporting=true` means the host free-commit figure
/// already nets out WSL's live usage (see this module's "Lanes are not
/// summable" docs above), so a host reading is not blind to `vmmemWSL` — it is
/// precisely the quantity that collapsed to 7.25 GB during the 2026-08-06→07
/// incident. The WSL figure still reaches coord in the published sample, where
/// cross-machine ranking can afford the subprocess.
pub(crate) fn spawn_gate_reading() -> (&'static str, Option<u64>, Option<u64>) {
    // ONE call, both readings — see "Carrying the physical figure too" above.
    let m = memory_status();
    (
        Lane::Host.as_str(),
        m.map(|m| m.commit_available),
        m.map(|m| m.phys_available),
    )
}

/// Run one `wsl.exe` probe bounded by [`WSL_PROBE_TIMEOUT`], reaping the child
/// **and its tree** on expiry — [`wsl_probe_within`] at the default bound, the
/// door every caller but the census-carrying `wsl` lane uses.
#[cfg(windows)]
pub(crate) async fn wsl_probe(args: &[&str]) -> Option<std::process::Output> {
    wsl_probe_within(args, WSL_PROBE_TIMEOUT).await
}

/// Run one `wsl.exe` probe bounded by `limit`, reaping the child **and its
/// tree** on expiry.
///
/// The bound is a parameter because the `wsl` lane's one `cat` carries the
/// workload census when it is on, and that probe's bound grows by the census's
/// in-guest budget ([`workload_census::GUEST_CENSUS_BUDGET`]) — see
/// [`collect_wsl_lane`].
///
/// `tokio::time::timeout` only drops the output-future, and tokio does *not*
/// kill on drop by default — so a bare `timeout(Command::output())` orphans a
/// live `wsl.exe` on every expiry, and that orphan holds its VM session open
/// for the runner's whole lifetime. `kill_on_drop` alone is not enough either:
/// `wsl.exe` spawns a second `wsl.exe` to carry the session, and the grandchild
/// outlives a killed parent. Same defect, and the same two-part fix, as the
/// `git push` bound in [`crate::agent_pusher`] — see its `kill_on_drop`
/// comment for the incident that established the pattern.
///
/// Measured 2026-08-27 on the operator box: a WSL VM that could not `fork()`
/// made every probe time out, and the sampler accumulated **512** stuck
/// `wsl.exe` (98k handles, 23% of all system handles) over ~3h — jamming the
/// very distro it was trying to read, and outliving the fault that started it.
#[cfg(windows)]
async fn wsl_probe_within(args: &[&str], limit: Duration) -> Option<std::process::Output> {
    let mut cmd = crate::process_helpers::tokio_no_window("wsl.exe");
    cmd.args(args)
        .kill_on_drop(true)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
    let child = cmd.spawn().ok()?;

    // Held until this function returns; dropping it closes the job and reaps
    // the whole tree. Best-effort — on failure we still have `kill_on_drop`
    // plus the global job, i.e. strictly better than before.
    let _tree_job = {
        let job = qontinui_runner_win32::ScopedKillOnCloseJob::create(None);
        if let (Some(j), Some(handle)) = (job.as_ref(), child.raw_handle()) {
            // SAFETY: `handle` came from the live `child` this scope owns.
            unsafe { j.assign(handle as _) };
        }
        job
    };

    tokio::time::timeout(limit, child.wait_with_output())
        .await
        .ok()?
        .ok()
}

/// Which WSL distro to probe: `QONTINUI_WSL_DISTRO` if set, else the first
/// entry `wsl.exe --list --quiet` reports. `None` = no WSL on this box, which
/// is the honest "this machine has one lane" answer, not an error.
///
/// Resolved once per process and cached — including the negative answer. The
/// installed distro set does not change under a running runner, and a 30s
/// sampler that re-forked `wsl.exe` to re-derive it would double this
/// module's process cost for a constant.
#[cfg(windows)]
async fn wsl_distro() -> Option<String> {
    static CACHE: tokio::sync::OnceCell<Option<String>> = tokio::sync::OnceCell::const_new();
    CACHE.get_or_init(resolve_wsl_distro).await.clone()
}

#[cfg(windows)]
async fn resolve_wsl_distro() -> Option<String> {
    if let Ok(d) = std::env::var("QONTINUI_WSL_DISTRO") {
        let d = d.trim().to_string();
        if !d.is_empty() {
            return Some(d);
        }
    }
    let out = wsl_probe(&["--list", "--quiet"]).await?;
    if !out.status.success() {
        return None;
    }
    first_distro(&decode_utf16le(&out.stdout))
}

/// `wsl.exe --list` writes UTF-16LE, not UTF-8 — decoding it as UTF-8 yields
/// NUL-interleaved garbage that parses as a distro name. Same class as the
/// UTF-16LE Tauri log encoding this repo already tripped over once.
#[cfg(windows)]
pub(crate) fn decode_utf16le(bytes: &[u8]) -> String {
    let units: Vec<u16> = bytes
        .chunks_exact(2)
        .map(|c| u16::from_le_bytes([c[0], c[1]]))
        .collect();
    String::from_utf16_lossy(&units)
}

/// First non-empty line of a `wsl --list --quiet` listing, with the BOM and
/// CR stripped. Pure for tests.
#[cfg_attr(not(windows), allow(dead_code))]
fn first_distro(listing: &str) -> Option<String> {
    listing
        .lines()
        .map(|l| l.trim_matches(|c: char| c == '\u{feff}' || c.is_whitespace() || c == '\0'))
        .find(|l| !l.is_empty())
        .map(|l| l.to_string())
}

/// The procfs files the `wsl` lane reads, in one `cat`, in one fork.
///
/// Order is the order they appear in the probe's stdout, but nothing parses by
/// position: [`parse_meminfo`] and [`parse_proc_saturation`] each recognise their
/// own lines by SHAPE, so a file that is missing on some kernel costs its own
/// reading and nothing else.
#[cfg_attr(not(windows), allow(dead_code))]
const WSL_PROC_FILES: &[&str] = &[
    // Memory, the lane's original reason for existing.
    "/proc/meminfo",
    // The kernel task ceiling — a bare integer. The exact file
    // `process_health.rs:506` reads, and the 192,146 the 2026-08-27 incident
    // ran into.
    "/proc/sys/kernel/threads-max",
    // Current tasks, as the denominator of field 4 (`runnable/total`). Same
    // quantity `threads-max` bounds — proc(5): "kernel scheduling entities",
    // i.e. threads, not thread-group leaders.
    "/proc/loadavg",
];

/// Collect the `wsl` lane by reading the VM's own procfs.
///
/// `None` when there is no WSL, the probe times out, or the output does not
/// parse — a missing lane is honest; a zeroed one is not.
///
/// ## One fork, and that is load-bearing
///
/// Every file in [`WSL_PROC_FILES`] rides the single `cat` this function
/// already ran for `/proc/meminfo`. Adding a second `wsl.exe` probe to publish
/// a fork-exhaustion metric would make this module a contributor to the next
/// incident instead of its detector: the 2026-08-27 event accumulated **512**
/// stuck `wsl.exe` (98k handles, 23% of all system handles) from the
/// *monitoring* path alone, and [`wsl_probe`]'s own doc records it. `:390` and
/// `:625` of this file already warn against re-forking to re-derive a value.
///
/// ## Why the exit status is no longer a gate
///
/// `cat` exits non-zero if **any** operand is missing while still writing every
/// operand that was not — so with three files a kernel lacking one of them
/// would have cost the whole lane, memory included, under the old check. What
/// decides the lane's existence is `MemTotal` parsing, which is the honest test
/// and the one that was always doing the work.
#[cfg(windows)]
async fn collect_wsl_lane() -> Option<ResourceSample> {
    let distro = wsl_distro().await?;
    // Scoped so the `&distro` borrow ends before the name is moved below.
    // The workload census rides the same fork: its words are appended to the
    // one `cat` only while the census is on, and its output follows a marker
    // the memory and saturation parsers never see. Each of its reads is
    // bounded in the guest, and the whole section is killed in the guest at
    // the sum of those bounds plus a slack for its few unbounded steps; the
    // probe's own bound grows by `GUEST_CENSUS_BUDGET` (that whole-section
    // bound plus the longest single read, which can outlive the kill), so a
    // slow census is killed in the guest and published as no census rather
    // than timing the probe out and costing the lane its memory and
    // saturation.
    let census_on = workload_census::census_enabled();
    let out = {
        let mut args = vec!["-d", distro.as_str(), "--", "cat"];
        args.extend_from_slice(WSL_PROC_FILES);
        let mut limit = WSL_PROBE_TIMEOUT;
        if census_on {
            args.extend_from_slice(workload_census::GUEST_PROBE_WORDS);
            limit += workload_census::GUEST_CENSUS_BUDGET;
        }
        wsl_probe_within(&args, limit).await?
    };
    // procfs is plain ASCII even though `wsl --list` is UTF-16.
    let text = String::from_utf8_lossy(&out.stdout);
    // Everything after the census marker is the census's; every procfs parser
    // below reads only what precedes it.
    let (procfs, census) = workload_census::split_guest_output(&text);
    let mut sample = parse_meminfo(procfs, distro)?;
    sample.set_saturation(parse_proc_saturation(procfs));
    // `/proc/loadavg` already rides this one `cat`; PSI, vmstat and boot_id
    // do not (three PSI files share one line shape and could not be told
    // apart without markers), so this lane's manifest names only the load
    // axes it actually attempted.
    sample.set_wsl_load(crate::fleet::host_axes::parse_loadavg(procfs));
    attach_wsl_disk(&mut sample);
    sample.workloads = workload_census::guest_workloads(census.filter(|_| census_on));
    Some(sample)
}

#[cfg(not(windows))]
async fn collect_wsl_lane() -> Option<ResourceSample> {
    None
}

/// Populate the `wsl` lane's DISK axis, fork-free, from the Windows side.
///
/// ## Why the lane needs a disk reading at all
///
/// coord seeds its verdict from the disk axis and folds every other axis in
/// with a worst-of whose severity order is `Breach > Unknown > Warn > Ok`
/// (`device_resource_samples.rs`, `Headroom::severity`). A null
/// `disk_free_bytes` grades `Unknown`, and `Unknown` outranks both `Warn` and
/// `Ok` — so a `wsl` row publishing no disk reading can never grade `ok`, no
/// matter how healthy its swap and saturation axes are. Its grade is pinned to
/// `{unknown, breach}`, and a gauge that reads `unknown` on a healthy day
/// cannot report *becoming* unknown. On 2026-08-27 this lane went stale for 22
/// minutes against a wedged distro and looked exactly like a healthy one.
///
/// ## Which volume, and the two rejected alternatives
///
/// The **Windows volume hosting the distro's VHDX**, resolved from the
/// registry.
///
/// * Probing inside the VM would need a second `wsl.exe` fork — the probe
///   class that accumulated 512 stuck `wsl.exe` (98k handles, 23% of all
///   system handles) on 2026-08-27, which [`wsl_probe`] exists to bound and
///   which `the_wsl_lane_still_takes_exactly_one_fork` now pins mechanically.
///   A registry read is a read, not a fork.
/// * Reusing the host lane's `qontinui_root_dir()` volume is one line, but it
///   republishes the host lane's own number under a second lane name. A full
///   VHDX volume is what actually kills the WSL VM, so it is the constraint
///   this lane exists to report — and `disk_mount` has to name the volume the
///   row is about.
///
/// ## Failure is NULL, never zero
///
/// Every failure arm — no `Lxss` key, no matching distro, no `BasePath`, a UNC
/// base path, an unresolvable volume — leaves all three `disk_*` fields `None`,
/// so the row grades `unknown` exactly as it does today.
/// [`crate::ci_node::admission::enumerate_mounts`] states the same rule one
/// level down: an empty probe is blind, "never zero free space".
#[cfg(windows)]
fn attach_wsl_disk(sample: &mut ResourceSample) {
    let Some(distro) = sample.lane_instance.clone() else {
        return;
    };
    let Some(root) = wsl_distro_base_path(&distro).and_then(|p| wsl_base_path_probe_root(&p))
    else {
        return;
    };
    // The SAME single enumeration site the host lane and the CI-node disk floor
    // read, so the dashboard's number and the gate's are one reading rather
    // than two instruments that agree on a name.
    if let Some(volume) = crate::ci_node::admission::probe_volume_for(&root) {
        sample.disk_mount = Some(volume.mount.to_string_lossy().to_string());
        sample.disk_total_bytes = Some(volume.total);
        sample.disk_free_bytes = Some(volume.available);
    }
}

/// The `BasePath` WSL records for `distro` — the directory holding its VHDX.
///
/// `HKCU\Software\Microsoft\Windows\CurrentVersion\Lxss\<guid>` is one
/// subkey per installed distro, keyed by an opaque GUID, so the NAME has to be
/// matched against each subkey's `DistributionName` rather than looked up
/// directly. The name comes from [`wsl_distro`], which honours
/// `QONTINUI_WSL_DISTRO` and otherwise takes the first `wsl --list --quiet`
/// entry — on this fleet that is `docker-desktop`, not an `Ubuntu-*`, so
/// nothing here may assume a prefix.
///
/// `None` on every failure, and a read rather than a fork.
#[cfg(windows)]
fn wsl_distro_base_path(distro: &str) -> Option<String> {
    use winreg::enums::HKEY_CURRENT_USER;
    use winreg::RegKey;

    const LXSS: &str = r"Software\Microsoft\Windows\CurrentVersion\Lxss";

    let lxss = RegKey::predef(HKEY_CURRENT_USER).open_subkey(LXSS).ok()?;
    let wanted = distro.trim();
    for name in lxss.enum_keys().flatten() {
        let Ok(key) = lxss.open_subkey(&name) else {
            continue;
        };
        let Ok(recorded) = key.get_value::<String, _>("DistributionName") else {
            continue;
        };
        // WSL resolves distro names case-insensitively and `wsl --list` echoes
        // the registry's own casing — but `QONTINUI_WSL_DISTRO` is operator
        // input and need not.
        if recorded.eq_ignore_ascii_case(wanted) {
            return key.get_value::<String, _>("BasePath").ok();
        }
    }
    None
}

/// Turn a registry `BasePath` into a path
/// [`crate::ci_node::admission::probe_volume_for`] can resolve to a volume.
/// PURE — this is the half of the lookup that is testable off Windows.
///
/// `probe_volume_for` picks the longest mount the path `starts_with`, and the
/// mounts `sysinfo` enumerates are spelled `C:\`, `D:\`. WSL writes
/// `BasePath` with the `\\?\` extended-length prefix on some installs and
/// without it on others, and `\\?\C:\…` starts with no drive mount at all —
/// so the prefix has to come off, or the probe silently returns `None` and the
/// lane stays `unknown` for a reason nothing reports.
///
/// A base path with no LOCAL volume — a plain UNC share, or `\\?\UNC\…` —
/// returns `None` rather than a guess: no censused volume sits behind it, and
/// inventing one would publish a number about a different machine.
#[cfg_attr(not(windows), allow(dead_code))]
fn wsl_base_path_probe_root(base_path: &str) -> Option<std::path::PathBuf> {
    let p = base_path.trim();
    // Order matters: `\\?\UNC\…` also starts with `\\?\`, so the UNC test
    // has to run BEFORE the prefix is stripped or a remote share arrives
    // downstream looking local.
    if p.starts_with(r"\\?\UNC\") {
        return None;
    }
    let p = p.strip_prefix(r"\\?\").unwrap_or(p);
    if p.is_empty() || p.starts_with(r"\\") {
        return None;
    }
    Some(std::path::PathBuf::from(p))
}

/// One `/proc/meminfo` line's value in BYTES: `key` is the full `Name:`
/// prefix, the value is the kB figure before the `kB` suffix. `None` when the
/// key is absent or the value does not parse. Shared by [`parse_meminfo`] and
/// the `os-health` Linux collector, so the two read meminfo one way.
pub(crate) fn meminfo_value_bytes(text: &str, key: &str) -> Option<u64> {
    text.lines()
        .find_map(|l| l.strip_prefix(key)?.trim().strip_suffix("kB"))
        .and_then(|v| v.trim().parse::<u64>().ok())
        .map(|v| v.saturating_mul(1024))
}

/// Parse `/proc/meminfo` into a `wsl`-lane sample. Values are kB.
///
/// Swap is reported as total + **used** (`SwapTotal - SwapFree`) because a bare
/// swap byte count cannot be read as pressure — the ceiling differs per host,
/// so pressure only means something against it.
fn parse_meminfo(text: &str, lane_instance: String) -> Option<ResourceSample> {
    let kb = |key: &str| meminfo_value_bytes(text, key);

    let mem_total = kb("MemTotal:")?;
    let mut s = ResourceSample::empty(Lane::Wsl, Some(lane_instance));
    s.mem_total_bytes = Some(mem_total);
    s.mem_available_bytes = kb("MemAvailable:");
    if let Some(swap_total) = kb("SwapTotal:") {
        // A zero ceiling is a real configuration, not a missing reading — but
        // "used" against it is meaningless, so only publish the pair.
        s.swap_total_bytes = Some(swap_total);
        s.swap_used_bytes = kb("SwapFree:").map(|free| swap_total.saturating_sub(free));
    }
    Some(s)
}

/// A `/proc`-derived saturation reading, out of `threads-max` and `loadavg`
/// text — the same concatenated probe output [`parse_meminfo`] reads on the
/// `wsl` lane, and two direct file reads on a Linux `host` lane.
///
/// `threads_used / threads_max` — both whole-kernel, both from `/proc`, and
/// both the *same quantity*: `/proc/loadavg`'s fourth field counts kernel
/// scheduling entities (threads), which is exactly what `kernel.threads-max`
/// bounds. That agreement is the property `saturation_source` exists to record;
/// the label is `"proc"` because the instrument is procfs, and the column NAME
/// (`threads_used`, not `pids_used`) is what fixes the quantity as threads —
/// coord's `cgroup`-vs-`proc` note is about which *pids* count a publisher
/// took, and this publisher takes none.
///
/// This is the WIDER of the two Linux arms and therefore the fallback, not the
/// preference: see [`parse_cgroup_saturation`] for the narrower one and
/// [`Saturation`] for why a ceiling that actually bounds the lane wins.
///
/// Parsing is by shape, not by position — see [`WSL_PROC_FILES`]. The files are
/// unambiguous against each other: every `meminfo` line carries a `Key:`,
/// `threads-max` is a lone integer, and `loadavg` is the one line whose fourth
/// whitespace-separated field is `a/b`.
fn parse_proc_saturation(text: &str) -> Option<Saturation> {
    let threads_max = text
        .lines()
        .map(str::trim)
        .find(|l| !l.is_empty() && l.bytes().all(|b| b.is_ascii_digit()))
        .and_then(|l| l.parse::<i64>().ok());

    let threads_used = text.lines().find_map(|l| {
        let fields: Vec<&str> = l.split_whitespace().collect();
        if fields.len() < 5 {
            return None;
        }
        let (_runnable, total) = fields[3].split_once('/')?;
        total.parse::<i64>().ok()
    });

    Saturation::threads(threads_used, threads_max, SaturationSource::Proc)
}

/// One pids-controller value: a bare integer, or cgroup **v2**'s literal `max`.
///
/// `None` — never 0, never a sentinel — for:
///
/// * **`max`**, which is how cgroup v2 spells UNBOUNDED. This is not an edge
///   case: it is exactly what `docker inspect` reported as `PidsLimit=<nil>`
///   during the 2026-08-27 incident, when nothing bounded the container that
///   consumed the whole kernel task table. A sentinel here would render an
///   unbounded cgroup as *saturated*, and a 0 would make the consumer's ratio
///   divide by zero. "Nothing bounds this scope" is a real and important fact,
///   and NULL is how the schema spells it.
/// * an absent, empty, non-numeric or negative read — the file did not answer,
///   which is UNKNOWN and not a measurement.
#[cfg_attr(windows, allow(dead_code))]
fn parse_cgroup_value(text: &str) -> Option<i64> {
    let token = text.split_whitespace().next()?;
    if token == "max" {
        return None;
    }
    token.parse::<i64>().ok().filter(|v| *v >= 0)
}

/// The `"cgroup"` arm: a pids-controller count against the ceiling that bounds
/// it, over the cgroup **v1** paths with the **v2** paths as fallback.
///
/// The two paths, in this order, are the ones `process_health.rs:510` already
/// reads (`/sys/fs/cgroup/pids/pids.max`, then `/sys/fs/cgroup/pids.max`), and
/// the count is their siblings — matching that module's vocabulary and its
/// semantics rather than minting a second one.
///
/// **The fallback is keyed on whether a path ANSWERED, not on whether its value
/// parsed.** A v1 `pids.max` reading `max` means unbounded *on the hierarchy
/// this lane is actually in*; falling through to v2 on that would publish a
/// ceiling from a hierarchy that does not bound this lane at all — a number
/// that looks like a measurement and is about somewhere else. An unbounded
/// hierarchy publishes nothing, which is the honest answer and is what coord's
/// `is_unmeasured` skip is built for.
///
/// Each argument is the file's CONTENT, or `None` when the read failed, so the
/// whole decision is pure and testable without a cgroup mount.
#[cfg_attr(windows, allow(dead_code))]
fn parse_cgroup_saturation(
    pids_max_v1: Option<&str>,
    pids_max_v2: Option<&str>,
    pids_current_v1: Option<&str>,
    pids_current_v2: Option<&str>,
) -> Option<Saturation> {
    fn answered(text: Option<&str>) -> Option<&str> {
        text.filter(|t| !t.trim().is_empty())
    }
    let max = answered(pids_max_v1)
        .or_else(|| answered(pids_max_v2))
        .and_then(parse_cgroup_value);
    let used = answered(pids_current_v1)
        .or_else(|| answered(pids_current_v2))
        .and_then(parse_cgroup_value);
    Saturation::pids(used, max, SaturationSource::Cgroup)
}

/// [`parse_cgroup_saturation`] over the live filesystem.
#[cfg(not(windows))]
fn cgroup_saturation() -> Option<Saturation> {
    let read = |path: &str| std::fs::read_to_string(path).ok();
    let (max_v1, max_v2) = (
        read("/sys/fs/cgroup/pids/pids.max"),
        read("/sys/fs/cgroup/pids.max"),
    );
    let (used_v1, used_v2) = (
        read("/sys/fs/cgroup/pids/pids.current"),
        read("/sys/fs/cgroup/pids.current"),
    );
    parse_cgroup_saturation(
        max_v1.as_deref(),
        max_v2.as_deref(),
        used_v1.as_deref(),
        used_v2.as_deref(),
    )
}

/// The `host` lane's saturation reading on **Windows**, or `None`.
///
/// `None` on this fleet today, and that is the correct answer rather than a gap
/// to paper over: **Windows exposes no system-wide thread or handle ceiling.**
/// `GetPerformanceInfo` reports live `ThreadCount` / `HandleCount` /
/// `ProcessCount` with no bound for any of them, and the per-process
/// handle-table maximum (2^24) is not a system quantity. A job object's
/// `ActiveProcessLimit` is the one readable, *enforced* bound in this family,
/// so it is what the `"job_object"` arm publishes — and where no job sets one,
/// the lane publishes nothing at all and coord's `is_unmeasured` skip leaves
/// the row's memory and disk verdicts intact.
///
/// Publishing a live thread count against a NULL ceiling instead would pin the
/// host row to `unknown` forever; see [`Saturation`]. **Do not "fix" this by
/// inventing a ceiling** — a fabricated denominator is the one failure mode
/// worse than the blind spot this plan closed.
///
/// `pub(crate)` because `ci_node::admission::probe_headroom` reads the
/// SAME function for its local defer decision. The node's threshold and coord's
/// dashboard must be two instants of one instrument, never two instruments —
/// §C1 of plan `2026-08-02-fleet-resource-telemetry-and-ci-allocation` is the
/// recorded cost of getting that wrong (a correctly-shared ratio with an
/// unshared threshold, and a strip that disagreed with the dispatcher anyway).
#[cfg(windows)]
pub(crate) fn host_saturation() -> Option<Saturation> {
    let (used, max) = qontinui_runner_win32::current_job_pid_saturation()?;
    Saturation::pids(Some(used), Some(max), SaturationSource::JobObject)
}

/// The `host` lane's saturation reading on **Linux**, straight off the
/// filesystem with no subprocess at all.
///
/// **The narrower ceiling first.** A pids cgroup that declares a limit is the
/// constraint that actually binds this process tree — a containerised runner at
/// 95 of a 100-PID cgroup limit is out of PIDs while `kernel.threads-max` still
/// reads 0.05% used — so the `"cgroup"` arm leads and the whole-kernel
/// `"proc"` pair is the fallback for the ordinary case where nothing narrower
/// bounds the lane. That is the same judgement, in the same direction, as the
/// 2026-08-27 diagnosis: the *binding* ceiling is the one to divide by, and
/// which one that is has to be read, never assumed.
///
/// Exactly one pair is ever published, so coord's threads-first preference is
/// satisfied trivially — see [`Saturation`]'s "one pair per lane" note.
///
/// The `/proc` half is read into the same text shape [`parse_proc_saturation`]
/// parses on the `wsl` lane, so the two lanes cannot drift into two definitions
/// of one ratio.
///
/// `pub(crate)` for the same reason as the Windows arm above.
#[cfg(not(windows))]
pub(crate) fn host_saturation() -> Option<Saturation> {
    if let Some(bounded) = cgroup_saturation() {
        return Some(bounded);
    }
    let mut text = std::fs::read_to_string("/proc/sys/kernel/threads-max").unwrap_or_default();
    text.push('\n');
    text.push_str(&std::fs::read_to_string("/proc/loadavg").unwrap_or_default());
    parse_proc_saturation(&text)
}

// ---------------------------------------------------------------------------
// Publish
// ---------------------------------------------------------------------------

/// Read `active_tenant_id` from `~/.qontinui/machine.json` — the DEVICE-LEVEL
/// DEFAULT binding, which is the right attribution for a machine-scoped
/// observation. `None` for single-tenant operators; coord attributes the
/// sample to the device's resolved tenant regardless.
fn resolve_tenant_id() -> Option<String> {
    crate::fleet::load_machine_json()?
        .active_tenant_id_str()
        .map(str::to_string)
}

/// Collect every lane this machine has, as one observation instant.
pub(crate) async fn collect() -> Vec<ResourceSample> {
    let host = spawn_blocking_tracked(collect_host_lane).await.ok();
    let wsl = collect_wsl_lane().await;
    host.into_iter().chain(wsl).collect()
}

/// Take one observation and POST it. Best-effort end to end: every failure
/// path returns quietly, so a coord outage costs the sample and nothing else.
///
/// **Not gated here.** The caller — [`crate::fleet::spawn_budget_republisher`]
/// — is already gated on shared-machine-state ownership, and this function is
/// deliberately reachable only from inside it. Re-checking would restate the
/// rule in a second place; the whole lesson of the 2026-07-28 outage is that a
/// rule keyed in one place is the one that survives the next mechanism.
///
/// Returns what the attempt established ([`PublishOutcome`]); the sampler loop
/// discards it, and the log lines are unchanged by it.
pub(crate) async fn publish_once() -> PublishOutcome {
    let Some(device) = crate::fleet::load_device_file() else {
        debug!("fleet::resource_sample: no ~/.qontinui/machine.json — skipping");
        return PublishOutcome::Skipped(SkipReason::NoDevice);
    };
    let Some(base) = qontinui_runner_lib::profiles::connected_coord_base() else {
        debug!("fleet::resource_sample: no coord base configured — skipping");
        return PublishOutcome::Skipped(SkipReason::NoCoordBase);
    };

    // Bearer BEFORE the probes: the door is device-keyed (coord binds the path
    // `:device_id` to the device principal, so the allocator's inputs are not a
    // wider attack surface than the allocator itself), and there is no
    // anonymous fallback. On an unpaired or auth-wedged device this returns
    // every tick, so resolving it first is what stops the sampler forking
    // `wsl.exe` twice a minute forever for a POST that can never be sent.
    let Some(bearer) = crate::coord_mcp::read_usable_device_jwt().await else {
        debug!("fleet::resource_sample: no usable device JWT — skipping this tick");
        return PublishOutcome::Skipped(SkipReason::NoBearer);
    };

    let samples = collect().await;
    if samples.is_empty() {
        debug!("fleet::resource_sample: no lane produced a sample this tick");
        return PublishOutcome::Skipped(SkipReason::NoSamples);
    }

    let body = ResourceSampleReq {
        device_id: device.device_id.clone(),
        tenant_id: resolve_tenant_id(),
        sampled_at: chrono::Utc::now().to_rfc3339(),
        samples,
    };

    let url = format!(
        "{}/coord/devices/{}/resource-sample",
        base.trim_end_matches('/'),
        device.device_id
    );

    let client = match reqwest::Client::builder().timeout(POST_TIMEOUT).build() {
        Ok(c) => c,
        Err(e) => {
            debug!("fleet::resource_sample: http client build failed: {e}");
            return PublishOutcome::Skipped(SkipReason::ClientBuild);
        }
    };

    // coord-auth-exempt(device-jwt-required): resolves through
    // `coord_mcp::read_usable_device_jwt` and returns early without one, so a
    // sample is skipped rather than published anonymously.
    match client
        .post(&url)
        .bearer_auth(bearer)
        .json(&body)
        .send()
        .await
    {
        Ok(resp) if resp.status().is_success() => {
            // A 200 is not "stored": coord drops invalid items and unknown
            // fields INSIDE a 200 and says so only in the body.
            let text = resp.text().await.ok();
            let ack = sample_ack(text.as_deref(), body.samples.len());
            log_sample_ack(ack.clone());
            PublishOutcome::Acked(ack)
        }
        Ok(resp) => {
            let status = resp.status();
            let class = http_failure_class(status.as_u16());
            warn_once(&class, format!("POST {url} -> HTTP {status}"));
            PublishOutcome::HttpFailure(class)
        }
        Err(e) => {
            let class = transport_failure_class(e.is_connect(), e.is_timeout());
            warn_once(class, format!("POST {url} failed: {e}"));
            PublishOutcome::TransportFailure(class)
        }
    }
}

/// Why [`publish_once`] sent nothing this tick.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SkipReason {
    /// No readable `machine.json` naming both a device id and a hostname.
    NoDevice,
    /// No connected coord base is configured.
    NoCoordBase,
    /// No usable (present, unexpired) device JWT.
    NoBearer,
    /// No lane produced a sample.
    NoSamples,
    /// The HTTP client could not be built.
    ClientBuild,
}

/// What one [`publish_once`] attempt established.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum PublishOutcome {
    /// Nothing was sent, for this reason.
    Skipped(SkipReason),
    /// coord answered 2xx; the body classified by [`sample_ack`].
    Acked(SampleAck),
    /// coord answered non-2xx: the [`http_failure_class`].
    HttpFailure(String),
    /// The request got no answer: the [`transport_failure_class`].
    TransportFailure(&'static str),
}

/// The one line logged for a 2xx body that is not coord's documented outcome.
const ACK_UNKNOWN_LINE: &str =
    "coord's 2xx body is not the documented outcome; whether the samples were stored is UNKNOWN";

/// What a 2xx from `POST /coord/devices/{id}/resource-sample` established.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum SampleAck {
    /// The documented outcome naming no loss: coord stored `persisted` of the
    /// `sent` lanes, and `persisted` is not fewer than `sent`.
    Stored { persisted: u64, sent: usize },
    /// The documented outcome naming what coord did NOT store.
    Problems(Vec<String>),
    /// The body could not be read, is not the documented outcome, or names no
    /// `persisted` count: whether anything was stored is UNKNOWN — never read
    /// as success.
    Unknown,
}

/// Classify a 2xx body (`None` = it could not be read) for `sent` lanes. A
/// clean body that persisted fewer lanes than were sent is a loss, not a
/// store. PURE.
pub(crate) fn sample_ack(body: Option<&str>, sent: usize) -> SampleAck {
    let Some(body) = body else {
        return SampleAck::Unknown;
    };
    match sample_ack_problems(body) {
        None => SampleAck::Unknown,
        Some(problems) if !problems.is_empty() => SampleAck::Problems(problems),
        Some(_) => serde_json::from_str::<serde_json::Value>(body)
            .ok()
            .and_then(|v| v.get("persisted")?.as_u64())
            .map_or(SampleAck::Unknown, |persisted| {
                if persisted < sent as u64 {
                    SampleAck::Problems(vec![format!(
                        "coord persisted {persisted} of {sent} sent sample(s)"
                    )])
                } else {
                    SampleAck::Stored { persisted, sent }
                }
            }),
    }
}

/// The line a [`SampleAck`] logs, or `None` for [`SampleAck::Problems`], whose
/// lines are [`log_ack_problems`]'s. PURE.
pub(crate) fn sample_ack_line(ack: &SampleAck) -> Option<String> {
    match ack {
        SampleAck::Stored { persisted, sent } => {
            Some(format!("coord stored {persisted}/{sent} lane(s)"))
        }
        SampleAck::Problems(_) => None,
        SampleAck::Unknown => Some(ACK_UNKNOWN_LINE.to_string()),
    }
}

/// Log one 2xx outcome: a clean store at debug (and the recovery line when an
/// earlier loss cleared), a loss through [`log_ack_problems`], and an UNKNOWN
/// outcome at info ONCE per process.
fn log_sample_ack(ack: SampleAck) {
    let line = sample_ack_line(&ack);
    match ack {
        SampleAck::Stored { .. } => {
            log_ack_problems(Vec::new());
            if let Some(line) = line {
                debug!("fleet::resource_sample: {line}");
            }
        }
        SampleAck::Problems(problems) => log_ack_problems(problems),
        SampleAck::Unknown => {
            use std::sync::atomic::{AtomicBool, Ordering};
            static LOGGED: AtomicBool = AtomicBool::new(false);
            if let Some(line) = line {
                if !LOGGED.swap(true, Ordering::Relaxed) {
                    info!("fleet::resource_sample: {line}");
                } else {
                    debug!("fleet::resource_sample: {line}");
                }
            }
        }
    }
}

/// What a 200 from `POST /coord/devices/{id}/resource-sample` says was NOT
/// stored, one line per kind of loss. Empty = everything sent was stored.
/// `None` = the body is not a JSON object (an older coord, or a body that could
/// not be read) — UNKNOWN, which is neither a loss nor a recovery. PURE.
pub(crate) fn sample_ack_problems(body: &str) -> Option<Vec<String>> {
    let v = serde_json::from_str::<serde_json::Value>(body)
        .ok()
        .filter(serde_json::Value::is_object)
        // An object carrying none of the documented counts is not the
        // documented shape: UNKNOWN, not "everything was stored".
        .filter(|v| {
            ["received", "accepted", "persisted", "rejected"]
                .iter()
                .any(|k| v.get(*k).is_some())
        })?;
    let num = |k: &str| v.get(k).and_then(serde_json::Value::as_u64);
    let strs = |k: &str| -> Vec<String> {
        v.get(k)
            .and_then(serde_json::Value::as_array)
            .map(|a| {
                a.iter()
                    .filter_map(|x| x.as_str().map(str::to_string))
                    .collect()
            })
            .unwrap_or_default()
    };
    let mut out = Vec::new();
    let rejected = strs("rejected");
    if !rejected.is_empty() {
        out.push(format!(
            "coord dropped invalid sample(s): {}",
            rejected.join("; ")
        ));
    }
    let unknown = strs("unknown_fields");
    if !unknown.is_empty() {
        out.push(format!(
            "coord did not recognise and did NOT store field(s) {unknown:?}"
        ));
    }
    if v.get("schema_pending").and_then(serde_json::Value::as_bool) == Some(true) {
        out.push(
            "coord's samples table is not migrated yet (schema_pending) — samples were not stored"
                .into(),
        );
    } else if let (Some(accepted), Some(persisted)) = (num("accepted"), num("persisted")) {
        if persisted < accepted {
            out.push(format!(
                "coord persisted {persisted} of {accepted} accepted sample(s)"
            ));
        }
    }
    // Only meaningful for rows that landed: coord leaves it `false` when
    // nothing was persisted, and that loss is already named above.
    if num("persisted").is_some_and(|n| n > 0)
        && v.get("computer_axes_stored")
            .and_then(serde_json::Value::as_bool)
            == Some(false)
    {
        out.push(
            "coord did not store the computer-model axes (load_5m/15m, PSI, oom_kill_total, \
             boot_id, measured) — its catalogue does not carry them yet"
                .into(),
        );
    }
    if v.get("body_device_id_mismatch")
        .and_then(serde_json::Value::as_bool)
        == Some(true)
    {
        out.push("coord saw a body device_id that disagrees with the path (the path won)".into());
    }
    // Census content (`gpu`, `workloads`) coord stored only in part, as
    // `<column>.<reason>` -> count (qontinui-coord#3473's `census_declined`).
    // The rows persisted; entries were dropped, fields or a column nulled.
    // Rendered `<column>.<reason> <n>` so the count is its own token and a
    // steady decline keys the same in `ack_problems_key`.
    if let Some(declined) = v
        .get("census_declined")
        .and_then(serde_json::Value::as_object)
    {
        let parts: Vec<String> = declined
            .iter()
            .filter_map(|(k, n)| n.as_u64().filter(|n| *n > 0).map(|n| format!("{k} {n}")))
            .collect();
        if !parts.is_empty() {
            out.push(format!(
                "coord did not store census content as sent (the rows persisted): {}",
                parts.join(", ")
            ));
        }
    }
    Some(out)
}

/// The change key of a problem list: every whitespace-separated token that is
/// a NUMBER (as `f64` parses it, after trimming punctuation — so `140`,
/// `100.5`, `101`, `-3`, `NaN`, `inf`) becomes `#`, so a value coord echoes
/// ("psi_cpu_some 140 is outside its domain", "persisted 3 of 5") does not make
/// the same steady loss read as a new one every push. Field names are kept
/// whole: `load_5m` and `load_15m`, or `avg10` and `avg60`, stay distinct
/// because neither token parses as a number. PURE.
pub(crate) fn ack_problems_key(problems: &[String]) -> Vec<String> {
    let token_key = |t: &str| -> String {
        let core =
            t.trim_matches(|c: char| !(c.is_alphanumeric() || matches!(c, '_' | '-' | '+' | '.')));
        let core = core.trim_end_matches('.');
        if !core.is_empty() && core.parse::<f64>().is_ok() {
            t.replacen(core, "#", 1)
        } else {
            t.to_string()
        }
    };
    problems
        .iter()
        .map(|p| {
            p.split_whitespace()
                .map(token_key)
                .collect::<Vec<_>>()
                .join(" ")
        })
        .collect()
}

/// Log [`sample_ack_problems`] when its [`ack_problems_key`] CHANGES (a
/// steady partial loss at a 30 s cadence would otherwise repeat forever), and
/// say once when it clears.
fn log_ack_problems(problems: Vec<String>) {
    static LAST: std::sync::Mutex<Vec<String>> = std::sync::Mutex::new(Vec::new());
    let Ok(mut last) = LAST.lock() else {
        return;
    };
    let key = ack_problems_key(&problems);
    if *last == key {
        return;
    }
    if problems.is_empty() {
        debug!("fleet::resource_sample: coord stores every sample again");
    } else {
        warn!(
            "fleet::resource_sample: published, but {}",
            problems.join(" | ")
        );
    }
    *last = key;
}

/// WARNs each publish-failure class gets per process before it drops to debug.
const WARNS_PER_FAILURE_CLASS: u32 = 3;

/// The failure class of a non-2xx answer: `http:<status>`. PURE.
pub(crate) fn http_failure_class(status: u16) -> String {
    format!("http:{status}")
}

/// The failure class of a request that got no answer, from
/// `reqwest::Error::is_connect` / `is_timeout`. PURE.
pub(crate) fn transport_failure_class(is_connect: bool, is_timeout: bool) -> &'static str {
    if is_connect {
        "transport:connect"
    } else if is_timeout {
        "transport:timeout"
    } else {
        "transport:other"
    }
}

/// A failure arriving after this long with NO failure at all starts a new
/// outage, and every class gets its full WARN budget back. A delivered POST
/// alone does not: a coord answering 2xx and 503 by turns would otherwise
/// refill the budget between every pair and WARN every failure.
const FAILURE_QUIET_SECS: u64 = 600;

/// The per-class WARN budget, refilled by a quiet period ([`FAILURE_QUIET_SECS`]).
#[derive(Debug, Default)]
pub(crate) struct FailureWarns {
    spent: BTreeMap<String, u32>,
    last_failure: Option<std::time::Instant>,
}

impl FailureWarns {
    pub(crate) const fn new() -> Self {
        Self {
            spent: BTreeMap::new(),
            last_failure: None,
        }
    }

    /// Record one failure of `class` at `now`: `true` = WARN it, while the
    /// class has budget left. PURE.
    pub(crate) fn admit(&mut self, class: &str, now: std::time::Instant) -> bool {
        let quiet = std::time::Duration::from_secs(FAILURE_QUIET_SECS);
        if self
            .last_failure
            .is_some_and(|t| now.saturating_duration_since(t) >= quiet)
        {
            self.spent.clear();
        }
        self.last_failure = Some(now);
        let spent = self.spent.entry(class.to_string()).or_default();
        *spent = spent.saturating_add(1);
        *spent <= WARNS_PER_FAILURE_CLASS
    }
}

/// The per-process budget [`warn_once`] spends.
static FAILURE_WARNS: std::sync::Mutex<FailureWarns> = std::sync::Mutex::new(FailureWarns::new());

/// Log a publish failure loudly the first few times PER CLASS, then quietly.
///
/// A 30s sampler against a coord that is down for an hour would otherwise emit
/// 120 identical WARNs and bury whatever the operator is actually reading. The
/// first ones are the diagnosis; the rest are noise. The budget is per failure
/// class, so a NEW kind of failure (a 422 after three 503s, a refused connect
/// after three 5xx) is WARNed rather than lost under the first kind's budget,
/// and it refills after [`FAILURE_QUIET_SECS`] without a failure, so the next
/// outage is diagnosable too.
fn warn_once(class: &str, msg: String) {
    let loud = FAILURE_WARNS
        .lock()
        .map(|mut b| b.admit(class, std::time::Instant::now()))
        .unwrap_or(true);
    if loud {
        warn!("fleet::resource_sample: {msg} (best-effort — sample dropped)");
    } else {
        debug!("fleet::resource_sample: {msg} (best-effort — sample dropped)");
    }
}

#[cfg(test)]
#[path = "resource_sample_publish_tests.rs"]
mod publish_tests;

#[cfg(test)]
mod tests {
    use super::*;
    use qontinui_runner_lib::wedge_diagnostics::OVERFLOW_LANE_NAME;

    /// Plan `2026-11-13-computer-services-cap-and-sample-outcome` Phase 2: a
    /// 2xx whose body is unreadable or undocumented reads UNKNOWN, never
    /// "stored"; a clean body names how many lanes coord stored.
    #[test]
    fn an_unread_2xx_is_unknown_and_a_clean_one_names_what_was_stored() {
        for unknown in [
            None,
            Some(""),
            Some("not json"),
            Some("{}"),
            Some(r#"{"rejected":[]}"#),
        ] {
            let ack = sample_ack(unknown, 2);
            assert_eq!(ack, SampleAck::Unknown, "{unknown:?}");
            let line = sample_ack_line(&ack).unwrap();
            assert_eq!(
                line,
                "coord's 2xx body is not the documented outcome; whether the samples were stored is UNKNOWN"
            );
            assert!(
                !line.starts_with("coord stored"),
                "no stored line for {unknown:?}"
            );
        }

        let clean = r#"{"received":2,"accepted":2,"persisted":2,"rejected":[],"schema_pending":false,"computer_axes_stored":true,"unknown_fields":[]}"#;
        let ack = sample_ack(Some(clean), 2);
        assert_eq!(
            ack,
            SampleAck::Stored {
                persisted: 2,
                sent: 2
            }
        );
        assert_eq!(
            sample_ack_line(&ack).as_deref(),
            Some("coord stored 2/2 lane(s)")
        );

        // Review A2: a body naming no loss of its own but persisting fewer
        // lanes than were sent is a loss, never a debug "stored" line — and
        // its key masks the numbers, so a steady shortfall is logged once.
        let short = sample_ack(Some(r#"{"persisted":1}"#), 2);
        assert_eq!(
            short,
            SampleAck::Problems(vec!["coord persisted 1 of 2 sent sample(s)".to_string()])
        );
        assert_eq!(sample_ack_line(&short), None);
        assert_eq!(
            ack_problems_key(&["coord persisted 1 of 2 sent sample(s)".to_string()]),
            ack_problems_key(&["coord persisted 3 of 4 sent sample(s)".to_string()])
        );

        let lossy = r#"{"received":2,"accepted":2,"persisted":1}"#;
        let ack = sample_ack(Some(lossy), 2);
        assert!(
            matches!(&ack, SampleAck::Problems(p) if p.len() == 1),
            "{ack:?}"
        );
        assert_eq!(sample_ack_line(&ack), None);
    }

    /// Review round 3, A3: a coord answering 2xx and 503 by turns does not
    /// refill the budget — the 503s stop WARNing after three — and a quiet
    /// period of ten minutes without a failure does, so the next outage is
    /// WARNed again.
    #[test]
    fn only_a_quiet_period_refills_the_warn_budget() {
        let t0 = std::time::Instant::now();
        let at = |secs: u64| t0 + std::time::Duration::from_secs(secs);
        let mut warns = FailureWarns::new();
        // A 503 every other 30 s tick (a 2xx between each) for 40 minutes.
        let loud = (0..40)
            .filter(|i| warns.admit("http:503", at(i * 60)))
            .count();
        assert_eq!(
            loud, 3,
            "alternating 2xx/503 WARNs three 503s, not every one"
        );
        // Ten minutes of 2xx since the last failure: a new outage.
        assert!(warns.admit("http:503", at(39 * 60 + 600)));
        // Just under ten minutes is not quiet enough.
        let mut warns = FailureWarns::new();
        for i in 0..3 {
            assert!(warns.admit("http:503", at(i)));
        }
        assert!(!warns.admit("http:503", at(2 + 599)));
    }

    /// Phase 2: each failure class has its own budget of three WARNs.
    #[test]
    fn a_new_failure_class_is_warned_after_three_of_another() {
        let now = std::time::Instant::now();
        let mut warns = FailureWarns::new();
        for _ in 0..3 {
            assert!(warns.admit(&http_failure_class(503), now));
        }
        assert!(
            !warns.admit(&http_failure_class(503), now),
            "a fourth 503 is quiet"
        );
        assert_eq!(http_failure_class(422), "http:422");
        assert!(
            warns.admit(&http_failure_class(422), now),
            "a 422 after three 503s is WARNed"
        );

        let mut warns = FailureWarns::new();
        for status in [500, 502, 503] {
            for _ in 0..3 {
                assert!(warns.admit(&http_failure_class(status), now));
            }
        }
        let connect = transport_failure_class(true, false);
        assert_eq!(connect, "transport:connect");
        assert!(
            warns.admit(connect, now),
            "a refused connect after the 5xx is WARNed"
        );
        assert_eq!(transport_failure_class(false, true), "transport:timeout");
        assert_eq!(transport_failure_class(false, false), "transport:other");
    }

    /// coord#3473 stores `gpu` / `workloads` content in part and says so in
    /// `census_declined` (`<column>.<reason>` -> count) while the row persists.
    /// The ack names it, a steady decline keys the same whatever its count,
    /// and an empty map (or a zero count) is a clean ack.
    #[test]
    fn a_200_ack_names_census_content_coord_did_not_store() {
        let declined = r#"{"received":1,"accepted":1,"persisted":1,"rejected":[],"census_declined":{"gpu.extra_key":2,"workloads.duplicate":1}}"#;
        let p = sample_ack_problems(declined).unwrap();
        assert_eq!(p.len(), 1, "{p:?}");
        assert!(p[0].contains("gpu.extra_key 2"), "{p:?}");
        assert!(p[0].contains("workloads.duplicate 1"), "{p:?}");

        for clean in [
            r#"{"accepted":1,"persisted":1,"census_declined":{}}"#,
            r#"{"accepted":1,"persisted":1,"census_declined":{"gpu.duplicate":0}}"#,
            r#"{"accepted":1,"persisted":1}"#,
        ] {
            assert_eq!(sample_ack_problems(clean), Some(vec![]), "{clean}");
        }

        let ack = |m: &str| {
            sample_ack_problems(&format!(
                r#"{{"accepted":1,"persisted":1,"census_declined":{m}}}"#
            ))
            .unwrap()
        };
        let (a, b, c) = (
            ack(r#"{"gpu.extra_key":2}"#),
            ack(r#"{"gpu.extra_key":5}"#),
            ack(r#"{"gpu.duplicate":2}"#),
        );
        assert_eq!(ack_problems_key(&a), ack_problems_key(&b));
        assert_ne!(
            ack_problems_key(&a),
            ack_problems_key(&c),
            "a new column.reason is a new loss"
        );
    }

    #[test]
    fn a_200_ack_names_what_coord_did_not_store() {
        let clean = r#"{"received":3,"accepted":3,"persisted":3,"rejected":[],"schema_pending":false,"computer_axes_stored":true,"computer_id":null,"body_device_id_mismatch":false,"unknown_fields":[]}"#;
        assert_eq!(sample_ack_problems(clean), Some(vec![]));
        assert_eq!(
            sample_ack_problems(""),
            None,
            "an unread body is UNKNOWN, not clean"
        );
        assert_eq!(sample_ack_problems("not json"), None);
        assert_eq!(sample_ack_problems("[]"), None);

        let lossy = r#"{"received":3,"accepted":2,"persisted":1,"rejected":["lane \"x\": unknown"],"schema_pending":false,"computer_axes_stored":false,"body_device_id_mismatch":true,"unknown_fields":["psi_cpu_sme"]}"#;
        let p = sample_ack_problems(lossy).unwrap();
        assert_eq!(p.len(), 5, "{p:?}");
        assert!(p[0].contains("lane \"x\": unknown"));
        assert!(p[1].contains("psi_cpu_sme"));
        assert!(p[2].contains("persisted 1 of 2"));
        assert!(p[3].contains("computer-model axes"));
        assert!(p[4].contains("device_id"));

        // schema_pending explains the shortfall; it is not reported twice.
        let pending = r#"{"accepted":2,"persisted":0,"schema_pending":true}"#;
        let p = sample_ack_problems(pending).unwrap();
        assert_eq!(p.len(), 1);
        assert!(p[0].contains("schema_pending"));

        // A value coord echoes does not make a steady loss read as new.
        let a = sample_ack_problems(
            r#"{"rejected":["psi_cpu_some 140 is outside its domain"],"accepted":5,"persisted":3}"#,
        )
        .unwrap();
        let b = sample_ack_problems(
            r#"{"rejected":["psi_cpu_some 151 is outside its domain"],"accepted":4,"persisted":2}"#,
        )
        .unwrap();
        assert_ne!(a, b);
        assert_eq!(ack_problems_key(&a), ack_problems_key(&b));
        let c = sample_ack_problems(r#"{"rejected":["load_5m 9 is outside its domain"]}"#).unwrap();
        assert_ne!(
            ack_problems_key(&a),
            ack_problems_key(&c),
            "a different field is a new loss"
        );
        // Field names differing only in digits stay distinct; a value's
        // formatting (101 vs 100.5, NaN, a sign) does not.
        let key = |s: &str| ack_problems_key(&[s.to_string()]);
        assert_ne!(
            key("psi_memory_some_avg10 140 is outside its domain"),
            key("psi_memory_some_avg60 140 is outside its domain")
        );
        assert_ne!(key("load_5m 9 is outside"), key("load_15m 9 is outside"));
        assert_eq!(
            key("psi_cpu_some 100.5 is outside"),
            key("psi_cpu_some 101 is outside")
        );
        assert_eq!(
            key("psi_cpu_some NaN is outside"),
            key("psi_cpu_some -3 is outside")
        );
        assert_eq!(key("… and 5 more"), key("… and 12 more"));
        // A sentence-final value merges; a quoted field name next to it does not.
        assert_eq!(
            key("axis \"psi\" has state 5."),
            key("axis \"psi\" has state 7.")
        );
        assert_ne!(key("field(s) [\"gpus_v2\"]"), key("field(s) [\"gpus_v3\"]"));
        assert_eq!(
            sample_ack_problems("{}"),
            None,
            "no documented key is UNKNOWN"
        );
    }

    /// One row never carries two readings of system PSI: `psi.system` wins
    /// for every resource it names, and a resource it omits keeps the
    /// host_axes value.
    #[test]
    fn flat_psi_aligns_with_psi_system() {
        let mut s = ResourceSample::empty(Lane::Host, None);
        s.psi_memory_some_avg10 = Some(9.0);
        s.psi_memory_full_avg60 = Some(9.0);
        s.psi_io_some_avg10 = Some(7.0);
        s.psi = Some(serde_json::json!({"system": {
            "memory": {"some": {"avg10": 1.5, "avg60": 2.25}},
            "cpu": {"some": {"avg10": 3.0, "avg60": 4.0}}
        }}));
        s.align_flat_psi_with_system();
        assert_eq!(s.psi_memory_some_avg10, Some(1.5));
        assert_eq!(s.psi_memory_some_avg60, Some(2.25));
        // `full` absent in the reading: UNKNOWN, not the stale 9.0.
        assert_eq!(s.psi_memory_full_avg60, None);
        assert_eq!(s.psi_cpu_some_avg60, Some(4.0));
        assert_eq!(s.psi_cpu_full_avg10, None);
        // io absent from psi.system: the host_axes value stands.
        assert_eq!(s.psi_io_some_avg10, Some(7.0));

        // No psi at all: nothing changes.
        let mut t = ResourceSample::empty(Lane::Host, None);
        t.psi_cpu_some_avg10 = Some(5.0);
        t.align_flat_psi_with_system();
        assert_eq!(t.psi_cpu_some_avg10, Some(5.0));
    }

    #[test]
    fn cpu_temp_parse_millidegrees() {
        assert_eq!(parse_millidegrees_c("71000"), Some(71.0));
        assert_eq!(parse_millidegrees_c("71000\n"), Some(71.0));
        assert_eq!(parse_millidegrees_c(""), None);
        assert_eq!(parse_millidegrees_c("abc"), None);
        assert_eq!(parse_millidegrees_c("-1"), None);
        assert_eq!(parse_millidegrees_c("0"), None);
        assert_eq!(parse_millidegrees_c("1"), Some(0.001));
        assert_eq!(parse_millidegrees_c("150000"), Some(150.0));
        assert_eq!(parse_millidegrees_c("150001"), None);
        assert_eq!(parse_millidegrees_c("255000"), None);
    }

    fn fake_sys(name: &str) -> std::path::PathBuf {
        let d =
            std::env::temp_dir().join(format!("qontinui-cputemp-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    fn put(root: &std::path::Path, rel: &str, body: &str) {
        let p = root.join(rel);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, body).unwrap();
    }

    #[test]
    fn cpu_temp_reader_prefers_pkg_zone_then_coretemp_then_none() {
        let r = fake_sys("zone");
        put(&r, "class/thermal/thermal_zone0/type", "acpitz\n");
        put(&r, "class/thermal/thermal_zone0/temp", "20000\n");
        put(&r, "class/thermal/thermal_zone1/type", "x86_pkg_temp\n");
        put(&r, "class/thermal/thermal_zone1/temp", "71000\n");
        put(&r, "class/hwmon/hwmon3/name", "coretemp\n");
        put(&r, "class/hwmon/hwmon3/temp1_input", "90000\n");
        assert_eq!(read_cpu_package_temp_c(&r), Some(71.0));
        let _ = std::fs::remove_dir_all(&r);

        let r = fake_sys("hwmon");
        put(&r, "class/hwmon/hwmon1/name", "nvme\n");
        put(&r, "class/hwmon/hwmon1/temp1_input", "99000\n");
        put(&r, "class/hwmon/hwmon3/name", "coretemp\n");
        put(&r, "class/hwmon/hwmon3/temp1_input", "55000\n");
        put(&r, "class/hwmon/hwmon3/temp2_input", "63500\n");
        put(&r, "class/hwmon/hwmon3/temp3_input", "255000\n");
        assert_eq!(read_cpu_package_temp_c(&r), Some(63.5));
        let _ = std::fs::remove_dir_all(&r);

        let r = fake_sys("bad");
        put(&r, "class/thermal/thermal_zone0/type", "x86_pkg_temp\n");
        put(&r, "class/thermal/thermal_zone0/temp", "abc");
        assert_eq!(read_cpu_package_temp_c(&r), None);
        assert_eq!(read_cpu_package_temp_c(&r.join("missing")), None);
        let _ = std::fs::remove_dir_all(&r);
    }

    #[test]
    fn cpu_temp_takes_max_over_all_pkg_zones_regardless_of_order() {
        for (first, second) in [("60000", "75000"), ("75000", "60000")] {
            let r = fake_sys("twozones");
            put(&r, "class/thermal/thermal_zone0/type", "x86_pkg_temp\n");
            put(&r, "class/thermal/thermal_zone0/temp", first);
            put(&r, "class/thermal/thermal_zone1/type", "x86_pkg_temp\n");
            put(&r, "class/thermal/thermal_zone1/temp", second);
            put(&r, "class/thermal/thermal_zone2/type", "x86_pkg_temp\n");
            put(&r, "class/thermal/thermal_zone2/temp", "0\n");
            assert_eq!(read_cpu_package_temp_c(&r), Some(75.0));
            let _ = std::fs::remove_dir_all(&r);
        }
    }

    #[test]
    fn cpu_temp_falls_back_to_max_across_all_coretemp_hwmons() {
        let r = fake_sys("twohw");
        put(&r, "class/thermal/thermal_zone0/type", "x86_pkg_temp\n");
        put(&r, "class/thermal/thermal_zone0/temp", "0\n");
        put(&r, "class/hwmon/hwmon1/name", "coretemp\n");
        put(&r, "class/hwmon/hwmon1/temp1_input", "58000\n");
        put(&r, "class/hwmon/hwmon2/name", "coretemp\n");
        put(&r, "class/hwmon/hwmon2/temp1_input", "66500\n");
        put(&r, "class/hwmon/hwmon2/temp2_input", "-1\n");
        put(&r, "class/hwmon/hwmon3/name", "coretemp_other\n");
        put(&r, "class/hwmon/hwmon3/temp1_input", "99000\n");
        assert_eq!(read_cpu_package_temp_c(&r), Some(66.5));
        let _ = std::fs::remove_dir_all(&r);
    }

    #[test]
    fn cpu_temp_unreadable_entry_does_not_discard_a_valid_reading() {
        let r = fake_sys("unreadable");
        // A zone whose `temp` is a DIRECTORY (read fails) and one whose
        // `type` file is missing, beside a valid zone.
        std::fs::create_dir_all(r.join("class/thermal/thermal_zone0/temp")).unwrap();
        put(&r, "class/thermal/thermal_zone0/type", "x86_pkg_temp\n");
        std::fs::create_dir_all(r.join("class/thermal/thermal_zone1")).unwrap();
        put(&r, "class/thermal/thermal_zone2/type", "x86_pkg_temp\n");
        put(&r, "class/thermal/thermal_zone2/temp", "64000\n");
        // hwmon: an unreadable hwmon dir name entry beside a valid one.
        std::fs::create_dir_all(r.join("class/hwmon/hwmon0/name")).unwrap();
        assert_eq!(read_cpu_package_temp_c(&r), Some(64.0));
        let _ = std::fs::remove_dir_all(&r);

        let r = fake_sys("unreadable-hw");
        std::fs::create_dir_all(r.join("class/hwmon/hwmon0/name")).unwrap();
        put(&r, "class/hwmon/hwmon1/name", "coretemp\n");
        put(&r, "class/hwmon/hwmon1/temp1_input", "51000\n");
        std::fs::create_dir_all(r.join("class/hwmon/hwmon1/temp2_input")).unwrap();
        assert_eq!(read_cpu_package_temp_c(&r), Some(51.0));
        let _ = std::fs::remove_dir_all(&r);
    }

    #[test]
    fn cpu_temp_serializes_only_when_known_and_wsl_stays_none() {
        let mut s = ResourceSample::empty(Lane::Host, None);
        let j = serde_json::to_value(&s).unwrap();
        assert!(j.get("cpu_temp_c").is_none(), "None must omit the key");
        s.cpu_temp_c = Some(71.5);
        let j = serde_json::to_value(&s).unwrap();
        assert_eq!(j["cpu_temp_c"], 71.5);
        let w = ResourceSample::empty(Lane::Wsl, Some("Ubuntu".into()));
        assert_eq!(w.cpu_temp_c, None);
        assert!(serde_json::to_value(&w)
            .unwrap()
            .get("cpu_temp_c")
            .is_none());
    }

    #[test]
    fn cpu_busy_delta_arithmetic() {
        let a = CpuTimes {
            idle: 100,
            total: 200,
        };
        let b = CpuTimes {
            idle: 150,
            total: 300,
        };
        // 100 total, 50 idle -> 500 permille.
        assert_eq!(cpu_busy_permille_between(a, b), Some(500));
        assert_eq!(cpu_busy_permille_between(a, a), None);
    }

    #[test]
    fn cpu_busy_first_tick_is_none_then_measured() {
        let mut slot = None;
        let a = CpuTimes {
            idle: 0,
            total: 100,
        };
        assert_eq!(advance_cpu_busy(&mut slot, a), None);
        let b = CpuTimes {
            idle: 0,
            total: 200,
        };
        assert_eq!(advance_cpu_busy(&mut slot, b), Some(1000));
    }

    #[test]
    fn cpu_busy_clamps_and_rejects_backwards() {
        let a = CpuTimes {
            idle: 0,
            total: 100,
        };
        // idle moved backwards relative to total growth is rejected, not wrapped.
        assert_eq!(
            cpu_busy_permille_between(
                CpuTimes {
                    idle: 10,
                    total: 100
                },
                CpuTimes {
                    idle: 5,
                    total: 200
                }
            ),
            None
        );
        // idle grew more than total: busy saturates at 0.
        assert_eq!(
            cpu_busy_permille_between(
                a,
                CpuTimes {
                    idle: 100,
                    total: 150
                }
            ),
            Some(0)
        );
        // counter reset
        assert_eq!(
            cpu_busy_permille_between(
                CpuTimes {
                    idle: 0,
                    total: 500
                },
                a
            ),
            None
        );
    }

    #[test]
    fn proc_stat_parse() {
        let t = parse_proc_stat_cpu("cpu  10 0 10 70 10 0 0 0 0 0\ncpu0 1 1 1 1\n").unwrap();
        assert_eq!(
            t,
            CpuTimes {
                idle: 80,
                total: 100
            }
        );
        assert!(parse_proc_stat_cpu("nothing").is_none());
    }

    #[test]
    fn host_sample_serializes_cpu_busy_only_when_known() {
        let mut s = ResourceSample::empty(Lane::Host, None);
        let j = serde_json::to_value(&s).unwrap();
        assert!(j.get("cpu_busy_permille").is_none());
        s.cpu_busy_permille = Some(420);
        let j = serde_json::to_value(&s).unwrap();
        assert_eq!(j["cpu_busy_permille"], 420);
    }

    #[test]
    fn sample_cadence_is_floored_and_much_faster_than_the_budget() {
        // The floor is what stops a hand-edit turning a 30s observation into a
        // `wsl.exe` fork storm.
        assert!(SAMPLE_MIN_SECS >= 10);
        assert!(
            SAMPLE_DEFAULT_SECS < crate::fleet::BUDGET_REPUBLISH_DEFAULT_SECS,
            "the sample is an observation and must out-pace the authoritative \
             budget re-assert, not match it"
        );
    }

    #[test]
    fn jitter_stays_within_the_band() {
        for _ in 0..200 {
            let d = jittered_sleep(30).as_secs();
            assert!((24..=36).contains(&d), "jittered 30s tick out of band: {d}");
        }
        // The floor case must not underflow to zero.
        for _ in 0..50 {
            let d = jittered_sleep(10).as_secs();
            assert!((8..=12).contains(&d), "jittered 10s tick out of band: {d}");
        }
    }

    #[test]
    fn the_spawn_gate_reading_is_the_host_lane_and_only_the_host_lane() {
        // The gate looks its fleet floors up by this exact string
        // (`mcp::fleet_policy_poller::SessionFloorsByLane::for_lane`), and an
        // unrecognised lane there yields NO floors — a renamed lane must break
        // here rather than silently disable the fleet term. It must also never
        // be the `wsl` lane: a pre-PTY gate cannot afford the `wsl.exe` fork
        // behind WSL_PROBE_TIMEOUT.
        let (lane, _, _) = spawn_gate_reading();
        assert_eq!(lane, "host");
        assert_eq!(lane, Lane::Host.as_str());
        // Same lane the publisher labels its host row with, so the gate and the
        // dashboard are talking about the same pool.
        assert_eq!(lane, collect_host_lane().lane);
    }

    #[cfg(windows)]
    #[test]
    fn the_spawn_gate_reading_carries_the_commit_figure_the_gate_reads() {
        // On Windows the guard ladder's one memory quantity is free COMMIT
        // (`available_commit_bytes`, plan §A3). If the reading did not carry
        // it, the gate would silently have nothing to compare against — and
        // because the gate fails OPEN on `None`, that failure would be invisible
        // rather than loud.
        let (_, commit, phys) = spawn_gate_reading();
        assert!(
            commit.is_some(),
            "GlobalMemoryStatusEx must populate the free-commit figure on Windows"
        );
        // The same call fills the physical pair into the same buffer, so the
        // two readings are present or absent together — never one without the
        // other. A gate that had commit but no physical would mean someone had
        // split this back into two probes.
        assert_eq!(
            commit.is_some(),
            phys.is_some(),
            "one GlobalMemoryStatusEx fills both pools — they cannot disagree \
             about being readable"
        );
        // It is the SAME probe the publisher's sample carries, which is the
        // property that keeps the gate's number and the dashboard's comparable.
        assert_eq!(commit.is_some(), available_commit_bytes().is_some());
        assert_eq!(phys.is_some(), available_phys_bytes().is_some());
        let host = collect_host_lane();
        assert!(host.commit_total_bytes.unwrap_or(0) > 0);
        // Phase 1's other half: the dashboard's physical pair now comes from
        // that same reading rather than a separate sysinfo refresh.
        assert!(host.mem_total_bytes.unwrap_or(0) > 0);
        assert!(host.mem_available_bytes.is_some());
    }

    /// Every host sample is judged by the shadow memory ladder, and `/health`
    /// serves the count. Enters through the sampler, so removing its call reds
    /// this. Other tests in this process sample too, so the count only has to
    /// have moved.
    #[test]
    fn a_host_sample_reaches_the_shadow_ladder_counts() {
        let judged = || {
            let json = crate::resource_guard::commit_ladder::health_json(None);
            let counts = &json["countsSinceBoot"];
            counts["samples"].as_u64().unwrap() + counts["unreadable"].as_u64().unwrap()
        };
        let before = judged();
        let _ = collect_host_lane();
        assert!(judged() > before);
    }

    #[test]
    fn meminfo_parses_totals_and_derives_swap_used() {
        let text = "\
MemTotal:       16375488 kB
MemFree:        15122944 kB
MemAvailable:   15335424 kB
SwapTotal:       8388608 kB
SwapFree:        8036352 kB
";
        let s = parse_meminfo(text, "Ubuntu-24.04".to_string()).expect("parses");
        assert_eq!(s.lane, "wsl");
        assert_eq!(s.lane_instance.as_deref(), Some("Ubuntu-24.04"));
        assert_eq!(s.mem_total_bytes, Some(16_375_488 * 1024));
        assert_eq!(s.mem_available_bytes, Some(15_335_424 * 1024));
        assert_eq!(s.swap_total_bytes, Some(8_388_608 * 1024));
        // used = total - free, so the ratio is meaningful against the ceiling.
        assert_eq!(s.swap_used_bytes, Some((8_388_608 - 8_036_352) * 1024));
        // No commit concept inside the VM, and the runner cannot see the
        // Actions runners' occupancy from outside it.
        assert_eq!(s.commit_available_bytes, None);
        assert_eq!(s.ci_jobs_running, None);
    }

    #[test]
    fn meminfo_missing_keys_are_unknown_never_zero() {
        // MemAvailable absent (an old kernel, or a truncated read): the field
        // must stay None. A 0 here would render as "no memory left".
        let s = parse_meminfo("MemTotal:  1024 kB\n", "d".to_string()).expect("parses");
        assert_eq!(s.mem_available_bytes, None);
        assert_eq!(s.swap_total_bytes, None);
        assert_eq!(s.swap_used_bytes, None);
        // Without MemTotal there is no lane at all.
        assert!(parse_meminfo("SwapTotal: 10 kB\n", "d".to_string()).is_none());
    }

    #[test]
    fn unknown_fields_are_omitted_from_the_wire_not_sent_as_null_zero() {
        let s = ResourceSample::empty(Lane::Host, None);
        let v = serde_json::to_value(&s).expect("serializes");
        let obj = v.as_object().expect("object");
        assert_eq!(obj.get("lane").and_then(|v| v.as_str()), Some("host"));
        assert_eq!(obj.get("source").and_then(|v| v.as_str()), Some("runner"));
        assert!(
            !obj.contains_key("mem_available_bytes"),
            "an unmeasured field must be absent, never 0 — a zero looks like a \
             measurement"
        );
        assert!(!obj.contains_key("lane_instance"));
    }

    /// Plan 2026-09-30 §3.4 / contract §2: the new axes use coord's exact
    /// column names, and the manifest rides beside them. Built from synthetic
    /// procfs text in the kernel's line shape, with the cpu PSI file unreadable.
    #[test]
    fn the_pressure_axes_use_the_contract_wire_names() {
        let axes = crate::fleet::host_axes::linux_axes_from(
            Some("32.07 28.81 31.69 31/16803 2177659\n"),
            Some("some avg10=2.12 avg60=7.81 avg300=2.78 total=1\nfull avg10=1.95 avg60=7.18 avg300=2.56 total=1\n"),
            None,
            Some("some avg10=2.97 avg60=9.17 avg300=3.48 total=1\n"),
            Some("pgfault 9\noom_kill 6\n"),
            Some("0f0e0d0c-0b0a-4908-8706-050403020100\n"),
        );
        let mut s = ResourceSample::empty(Lane::Host, None);
        s.set_host_axes(&axes);
        let v = serde_json::to_value(&s).unwrap();
        let o = v.as_object().unwrap();
        assert_eq!(o["load_1m"], 32.07);
        assert_eq!(o["load_5m"], 28.81);
        assert_eq!(o["load_15m"], 31.69);
        assert_eq!(o["psi_memory_some_avg10"], 2.12);
        assert_eq!(o["psi_memory_some_avg60"], 7.81);
        assert_eq!(o["psi_memory_full_avg10"], 1.95);
        assert_eq!(o["psi_memory_full_avg60"], 7.18);
        assert_eq!(o["psi_io_some_avg10"], 2.97);
        assert_eq!(o["psi_io_some_avg60"], 9.17);
        // An io file with no `full` line and an unreadable cpu file: absent,
        // never zero.
        for k in [
            "psi_io_full_avg10",
            "psi_io_full_avg60",
            "psi_cpu_some_avg10",
            "psi_cpu_some_avg60",
            "psi_cpu_full_avg10",
            "psi_cpu_full_avg60",
        ] {
            assert!(!o.contains_key(k), "{k} must be absent");
        }
        assert_eq!(o["oom_kill_total"], 6);
        assert_eq!(o["boot_id"], "0f0e0d0c-0b0a-4908-8706-050403020100");
        assert_eq!(
            o["measured"],
            serde_json::json!({
                "boot_id": "measured",
                "load_15m": "measured",
                "load_1m": "measured",
                "load_5m": "measured",
                "oom_kill_total": "measured",
                "psi_cpu": "unavailable",
                "psi_io": "measured",
                "psi_memory": "measured"
            })
        );

        // Windows: every axis `not_supported`, no value at all.
        let mut w = ResourceSample::empty(Lane::Host, None);
        w.set_host_axes(&crate::fleet::host_axes::windows_axes());
        let v = serde_json::to_value(&w).unwrap();
        let o = v.as_object().unwrap();
        assert!(!o.contains_key("load_1m"));
        assert!(!o.contains_key("psi_memory_some_avg60"));
        assert_eq!(o["measured"]["psi_memory"], "not_supported");
        assert_eq!(o["measured"]["load_1m"], "not_supported");
    }

    #[test]
    fn the_wsl_lane_names_only_the_load_axes_it_attempted() {
        let mut s = ResourceSample::empty(Lane::Wsl, Some("Ubuntu-24.04".into()));
        s.set_wsl_load(crate::fleet::host_axes::parse_loadavg(
            "1.00 2.00 3.00 4/500 99\n",
        ));
        assert_eq!(s.load_15m, Some(3.0));
        assert_eq!(
            serde_json::to_value(&s.measured).unwrap(),
            serde_json::json!({"load_1m":"measured","load_5m":"measured","load_15m":"measured"})
        );
        let mut u = ResourceSample::empty(Lane::Wsl, None);
        u.set_wsl_load(None);
        assert_eq!(u.load_1m, None);
        assert_eq!(u.measured.unwrap()["load_1m"], "unavailable");
    }

    #[test]
    fn distro_listing_survives_the_bom_and_blank_lines() {
        assert_eq!(
            first_distro("\u{feff}Ubuntu-24.04\r\ndocker-desktop\r\n"),
            Some("Ubuntu-24.04".to_string())
        );
        assert_eq!(first_distro("\r\n\r\n"), None);
        assert_eq!(first_distro(""), None);
    }

    #[test]
    fn batch_envelope_carries_the_device_and_every_lane_together() {
        let body = ResourceSampleReq {
            device_id: "dev-1".to_string(),
            tenant_id: None,
            sampled_at: "2026-08-06T00:00:00Z".to_string(),
            samples: vec![
                ResourceSample::empty(Lane::Host, None),
                ResourceSample::empty(Lane::Wsl, Some("Ubuntu-24.04".to_string())),
            ],
        };
        let v = serde_json::to_value(&body).expect("serializes");
        assert_eq!(v["device_id"], "dev-1");
        assert!(v.get("tenant_id").is_none(), "absent, not null");
        let lanes: Vec<&str> = v["samples"]
            .as_array()
            .unwrap()
            .iter()
            .map(|s| s["lane"].as_str().unwrap())
            .collect();
        assert_eq!(
            lanes,
            vec!["host", "wsl"],
            "both lanes ride one POST so a lane can never land without its \
             sibling — the '9 GB free WSL beside a 900 MB host' reading"
        );
    }

    /// The whole point of Phase 3, in one assertion: the row the 2026-08-27
    /// incident would have produced.
    ///
    /// 190,840 tasks against a `threads-max` of 192,146 is 99.3% — while the
    /// same box reported 73.3 GB free commit and `vmmemWSL` at ~21% of its
    /// ceiling, and `/admin/coord/devops` was green on every lane. The
    /// publisher's half of "would the dashboard have shown it?" is that both
    /// numbers reach coord, in one row, correctly labelled.
    #[test]
    fn the_incident_row_reaches_coord_with_a_ratio_of_zero_point_nine_nine() {
        let text = "\
MemTotal:       25165824 kB
MemAvailable:   19922944 kB
192146
1.20 1.31 1.44 91/190840 3312551
";
        let mut s = parse_meminfo(text, "Ubuntu-24.04".to_string()).expect("parses");
        s.set_saturation(parse_proc_saturation(text));

        assert_eq!(s.threads_used, Some(190_840));
        assert_eq!(s.threads_max, Some(192_146));
        assert_eq!(s.saturation_source.as_deref(), Some("proc"));
        // The pids pair stays NULL: this lane has no cgroup ceiling, and coord
        // reads the threads pair first anyway.
        assert_eq!(s.pids_used, None);
        assert_eq!(s.pids_max, None);

        let ratio = s.threads_used.unwrap() as f64 / s.threads_max.unwrap() as f64;
        assert!(
            ratio > 0.99,
            "the incident reading must land above coord's 0.80 saturation floor, \
             not below it: {ratio}"
        );
        // …while every memory field on the same row reads healthy, which is
        // precisely why an independent axis was needed.
        assert!(s.mem_available_bytes.unwrap() * 100 / s.mem_total_bytes.unwrap() > 50);
    }

    /// Half a pair must publish NOTHING — the single most important property of
    /// this publisher, and the one that is invisible until it deploys.
    ///
    /// coord grades the saturation axis the moment a row carries any of the
    /// four columns, and an ungradeable pair renders `Unknown`, which outranks
    /// `Warn` and `Ok` in its worst-of `headroom`. A publisher that emitted a
    /// count with no ceiling would therefore pin EVERY row it wrote to
    /// `unknown` — destroying memory and disk verdicts that were perfectly
    /// good — in exchange for a number nothing can divide.
    #[test]
    fn half_a_pair_publishes_nothing_at_all() {
        let meminfo = "MemTotal: 1024 kB\n";

        // A count with no ceiling (no `/proc/sys/kernel/threads-max` on this
        // kernel, or `cat` could not read it).
        let count_only = format!("{meminfo}0.10 0.20 0.30 2/4242 999\n");
        assert_eq!(parse_proc_saturation(&count_only), None);

        // A ceiling with no count (`/proc/loadavg` missing or truncated).
        let ceiling_only = format!("{meminfo}192146\n");
        assert_eq!(parse_proc_saturation(&ceiling_only), None);

        // And neither — the ordinary pre-Phase-3 shape, which coord's
        // `is_unmeasured` skip is built for.
        assert_eq!(parse_proc_saturation(meminfo), None);

        // Every rejection leaves all five wire fields absent, never zeroed.
        for text in [&count_only, &ceiling_only, &meminfo.to_string()] {
            let mut s = parse_meminfo(text, "d".to_string()).expect("parses");
            s.set_saturation(parse_proc_saturation(text));
            assert_eq!(s.threads_used, None);
            assert_eq!(s.threads_max, None);
            assert_eq!(s.pids_used, None);
            assert_eq!(s.pids_max, None);
            assert_eq!(s.saturation_source, None);
        }
    }

    /// A zero ceiling is not a ceiling: coord's ratio divides by it.
    #[test]
    fn a_zero_ceiling_is_rejected_rather_than_divided_by() {
        let text = "MemTotal: 1024 kB\n0\n0.10 0.20 0.30 2/4242 999\n";
        assert_eq!(parse_proc_saturation(text), None);
        assert_eq!(
            Saturation::threads(Some(10), Some(0), SaturationSource::Proc),
            None
        );
        assert_eq!(
            Saturation::pids(Some(10), Some(0), SaturationSource::JobObject),
            None
        );
    }

    /// cgroup **v2** spells "no limit" as the literal string `max`, and that
    /// must publish NOTHING.
    ///
    /// This is the incident's own reading one level down: `docker inspect`
    /// showed `PidsLimit=<nil>` while the container consumed the whole kernel
    /// task table. A sentinel would render an unbounded cgroup as *saturated*
    /// and a 0 would divide by zero — "nothing bounds this scope" is a real
    /// fact and NULL is how the schema spells it.
    #[test]
    fn cgroup_v2_unbounded_max_publishes_nothing() {
        assert_eq!(parse_cgroup_value("max\n"), None);
        assert_eq!(
            parse_cgroup_saturation(None, Some("max\n"), None, Some("57\n")),
            None,
            "an unbounded ceiling is not a ceiling, however good the count is"
        );
        // …and it is not mistaken for a parse failure that could fall through
        // to the OTHER hierarchy: v1 says unbounded, so v2's 100 is about a
        // hierarchy that does not bound this lane.
        assert_eq!(
            parse_cgroup_saturation(Some("max\n"), Some("100\n"), Some("57\n"), Some("57\n")),
            None,
            "the v1→v2 fallback is keyed on whether the path ANSWERED, not on \
             whether its value parsed"
        );
    }

    /// The cgroup **v1 → v2 path** fallback, in both directions, and the label
    /// it publishes.
    #[test]
    fn the_cgroup_arm_falls_back_from_the_v1_paths_to_the_v2_paths() {
        // v1 absent (a pure cgroup-v2 host): v2 answers.
        let v2_only = parse_cgroup_saturation(None, Some("4096\n"), None, Some("57\n"))
            .expect("a bounded v2 hierarchy is a complete pair");
        assert_eq!(v2_only.ratio(), 57.0 / 4096.0);
        let mut s = ResourceSample::empty(Lane::Host, None);
        s.set_saturation(Some(v2_only));
        assert_eq!(s.pids_used, Some(57));
        assert_eq!(s.pids_max, Some(4096));
        assert_eq!(s.saturation_source.as_deref(), Some("cgroup"));
        assert_eq!(s.threads_used, None, "one pair per lane, never both");

        // Both present (a hybrid mount): v1 leads, the same order
        // `process_health.rs:510` reads them in.
        let v1_wins =
            parse_cgroup_saturation(Some("200\n"), Some("4096\n"), Some("100\n"), Some("57\n"))
                .expect("complete pair");
        assert_eq!(v1_wins.ratio(), 0.5);

        // An empty read is "did not answer", not "answered with nothing".
        let blank_v1 = parse_cgroup_saturation(Some("\n"), Some("4096\n"), Some(""), Some("57\n"))
            .expect("complete pair");
        assert_eq!(blank_v1.ratio(), 57.0 / 4096.0);
    }

    /// A missing or unreadable cgroup file is NULL, never 0 — and half a pair
    /// still publishes nothing.
    #[test]
    fn an_unreadable_cgroup_file_is_null_never_zero() {
        assert_eq!(parse_cgroup_saturation(None, None, None, None), None);
        assert_eq!(
            parse_cgroup_saturation(None, None, Some("57\n"), None),
            None,
            "a count with no ceiling is half a pair"
        );
        assert_eq!(
            parse_cgroup_saturation(Some("4096\n"), None, None, None),
            None,
            "a ceiling with no count is half a pair"
        );
        // Garbage in a file that exists is still UNKNOWN, not a measurement.
        assert_eq!(parse_cgroup_value("not-a-number\n"), None);
        assert_eq!(parse_cgroup_value(""), None);
        assert_eq!(parse_cgroup_value("-1\n"), None);
        // A zero ceiling is rejected here too — coord's ratio divides by it.
        assert_eq!(
            parse_cgroup_saturation(Some("0\n"), None, Some("0\n"), None),
            None
        );
    }

    /// The parser reads by SHAPE, so a file missing from the middle of the
    /// `cat` costs its own reading and nothing else — which is why the probe's
    /// exit status is no longer a gate on the whole lane.
    #[test]
    fn the_lane_survives_a_missing_file_in_the_middle_of_the_probe() {
        // meminfo + loadavg, with `threads-max` absent: memory still lands.
        let text = "\
MemTotal:       16375488 kB
MemAvailable:   15335424 kB
0.52 0.58 0.59 3/1234 5678
";
        let mut s = parse_meminfo(text, "Ubuntu".to_string()).expect("the lane survives");
        s.set_saturation(parse_proc_saturation(text));
        assert_eq!(s.mem_total_bytes, Some(16_375_488 * 1024));
        assert_eq!(s.threads_used, None, "and the axis alone goes dark");
    }

    /// The `job_object` arm fills the PID pair, not the thread pair, and says
    /// so on the wire.
    #[test]
    fn the_job_object_arm_fills_the_pid_pair_and_labels_itself() {
        let mut s = ResourceSample::empty(Lane::Host, None);
        s.set_saturation(Saturation::pids(
            Some(37),
            Some(512),
            SaturationSource::JobObject,
        ));
        assert_eq!(s.pids_used, Some(37));
        assert_eq!(s.pids_max, Some(512));
        assert_eq!(s.threads_used, None, "Windows publishes no thread ceiling");
        assert_eq!(s.threads_max, None);
        assert_eq!(s.saturation_source.as_deref(), Some("job_object"));
    }

    /// The wire vocabulary must stay inside coord's `KNOWN_SATURATION_SOURCES`.
    ///
    /// The column is free TEXT with no CHECK — an unrecognised value is
    /// *stored*, never rejected — so nothing but this test stands between a
    /// renamed variant and a provenance label no consumer can interpret.
    #[test]
    fn saturation_sources_stay_inside_coords_vocabulary() {
        for source in [
            SaturationSource::Cgroup,
            SaturationSource::Proc,
            SaturationSource::JobObject,
        ] {
            assert!(
                ["cgroup", "proc", "job_object"].contains(&source.as_str()),
                "{source:?} emits {:?}, which coord's KNOWN_SATURATION_SOURCES \
                 does not list",
                source.as_str()
            );
        }
    }

    /// Unmeasured saturation must be ABSENT from the wire, not sent as 0.
    #[test]
    fn unmeasured_saturation_is_omitted_from_the_wire() {
        let s = ResourceSample::empty(Lane::Wsl, Some("Ubuntu".to_string()));
        let v = serde_json::to_value(&s).expect("serializes");
        let obj = v.as_object().expect("object");
        for key in [
            "threads_max",
            "threads_used",
            "pids_max",
            "pids_used",
            "saturation_source",
        ] {
            assert!(
                !obj.contains_key(key),
                "{key} must be absent when unmeasured — a 0 here renders as \
                 perfectly idle on the axis built to catch a box at 99.3%"
            );
        }
    }

    /// **One fork.** The saturation reading rides the `cat` the lane already
    /// ran; a second `wsl.exe` probe to publish a fork-exhaustion metric would
    /// make this module a contributor to the next incident rather than its
    /// detector — the 2026-08-27 event accumulated 512 stuck `wsl.exe` (98k
    /// handles, 23% of all system handles) from the monitoring path alone.
    ///
    /// Structural, because the behaviour needs a live WSL VM to exercise.
    #[test]
    #[expect(
        clippy::string_slice,
        reason = "legacy str byte slice — migrate to str::get / char_indices / str_utils::truncate_str; plan 2026-09-14-runner-str-byte-slice-class-has-no-lint-gate"
    )]
    fn the_wsl_lane_still_takes_exactly_one_fork() {
        const SRC: &str = include_str!("resource_sample.rs");
        let prod = SRC
            .split_once("\n#[cfg(test)]")
            .map(|(a, _)| a)
            .unwrap_or(SRC);
        let start = prod
            .find("async fn collect_wsl_lane()")
            .expect("the WSL lane collector must exist");
        let body = &prod[start..];
        let end = body[1..]
            .find("\n#[cfg(")
            .map(|i| i + 1)
            .unwrap_or(body.len());
        let body = &body[..end];
        // Both doors fork: `wsl_probe` is `wsl_probe_within` at the default
        // bound, and the lane takes the bounded one so the census can widen it.
        assert_eq!(
            body.matches("wsl_probe(").count() + body.matches("wsl_probe_within(").count(),
            1,
            "collect_wsl_lane must fork `wsl.exe` exactly once — every file it \
             reads rides WSL_PROC_FILES on that one `cat`"
        );
        assert!(
            body.contains("WSL_PROC_FILES"),
            "the file list must be the shared constant, not a second literal"
        );
    }

    /// **The disk axis must be wired in.** Structural, and it is the only
    /// Linux-runnable proof the wire-up exists — the behaviour itself needs a
    /// live WSL VM and a Windows registry. Sliced exactly like
    /// [`the_wsl_lane_still_takes_exactly_one_fork`], and for the same reason:
    /// a call written inside a test must not satisfy a pin production code
    /// fails.
    #[test]
    #[expect(
        clippy::string_slice,
        reason = "legacy str byte slice — migrate to str::get / char_indices / str_utils::truncate_str; plan 2026-09-14-runner-str-byte-slice-class-has-no-lint-gate"
    )]
    fn the_wsl_lane_publishes_a_disk_axis() {
        const SRC: &str = include_str!("resource_sample.rs");
        let prod = SRC
            .split_once("\n#[cfg(test)]")
            .map(|(a, _)| a)
            .unwrap_or(SRC);
        let start = prod
            .find("async fn collect_wsl_lane()")
            .expect("the WSL lane collector must exist");
        let body = &prod[start..];
        let end = body[1..]
            .find("\n#[cfg(")
            .map(|i| i + 1)
            .unwrap_or(body.len());
        assert!(
            body[..end].contains("attach_wsl_disk("),
            "collect_wsl_lane must populate the disk axis — coord seeds its \
             verdict from disk and `Unknown` outranks `Warn`/`Ok`, so without \
             a reading this lane's headroom is pinned to {{unknown, breach}} \
             and can never report a healthy day"
        );
    }

    /// The `\\?\` prefix is the difference between a graded volume and a
    /// silent `unknown`: `probe_volume_for` matches `root.starts_with(mount)`
    /// against mounts `sysinfo` spells `C:\`, and `\\?\C:\…` starts with
    /// none of them.
    #[test]
    fn a_base_path_resolves_to_something_probe_volume_for_can_match() {
        use std::path::PathBuf;

        assert_eq!(
            wsl_base_path_probe_root(r"C:\Users\op\AppData\Local\Docker\wsl\main"),
            Some(PathBuf::from(r"C:\Users\op\AppData\Local\Docker\wsl\main")),
            "a plain base path passes through untouched"
        );
        assert_eq!(
            wsl_base_path_probe_root(r"\\?\D:\wsl\Ubuntu-24.04"),
            Some(PathBuf::from(r"D:\wsl\Ubuntu-24.04")),
            "the extended-length prefix must come off or the mount match fails"
        );
        assert_eq!(
            wsl_base_path_probe_root("  C:\\wsl  "),
            Some(PathBuf::from(r"C:\wsl")),
            "surrounding whitespace is the registry's, not a different volume"
        );
    }

    /// Every unresolvable base path is `None`, never a substitute volume. The
    /// row then grades `unknown`, which is the honest answer — and never `0`,
    /// which `enumerate_mounts` calls out one level down as the lie ("an EMPTY
    /// result is a failed/blind probe, not 'this machine has no disks'").
    #[test]
    fn an_unresolvable_base_path_is_none_never_a_substitute_volume() {
        assert_eq!(wsl_base_path_probe_root(""), None);
        assert_eq!(wsl_base_path_probe_root("   "), None);
        assert_eq!(
            wsl_base_path_probe_root(r"\\fileserver\share\wsl"),
            None,
            "a UNC share lives on another machine — grading it would publish a \
             number about the wrong box"
        );
        assert_eq!(
            wsl_base_path_probe_root(r"\\?\UNC\fileserver\share\wsl"),
            None,
            "the UNC form also starts with the extended-length prefix, so \
             stripping only the shorter one would leave a remote share \
             masquerading as local"
        );
    }

    /// [`parse_meminfo`] stays PURE: it publishes no disk reading, so no
    /// parser test can accidentally certify the disk axis. The volume probe
    /// lives at the call site, where the distro name and the filesystem both
    /// are.
    #[test]
    fn parse_meminfo_publishes_no_disk_axis() {
        let s = parse_meminfo("MemTotal:       16384000 kB\n", "Ubuntu".to_string())
            .expect("MemTotal is the lane's existence test");
        assert_eq!(s.disk_mount, None);
        assert_eq!(s.disk_total_bytes, None);
        assert_eq!(s.disk_free_bytes, None);
    }

    /// Production source of `fleet.rs`, with its test module split off so a
    /// call site written inside a test cannot satisfy a pin that production
    /// code fails.
    fn fleet_prod_src() -> &'static str {
        const SRC: &str = include_str!("../fleet.rs");
        SRC.split_once("\n#[cfg(test)]")
            .map(|(before, _)| before)
            .unwrap_or(SRC)
    }

    /// §A2, the load-bearing one: **a secondary must publish no samples.**
    ///
    /// Every runner instance on a box shares one `~/.qontinui/machine.json`,
    /// hence one `device_id`, so a `test-*` runner's samples are
    /// indistinguishable from the primary's — and coord's allocator reads them.
    /// The 2026-07-28 outage is the same shape one column over: a temp runner
    /// wrote `max_concurrent_builds = 0` over the primary's row and coord's
    /// shadow lane elected no device for six days.
    ///
    /// The sampler therefore has **no gate of its own**. It is driven from
    /// `spawn_budget_republisher`, which returns before spawning anything when
    /// this instance does not own shared machine-wide state. This test pins that
    /// structurally — the ownership check must come *before* the sampler in
    /// that function — because the behaviour cannot be exercised directly: the
    /// predicate reads `QONTINUI_PORT`, which other harness threads mutate, so
    /// an env-driven assertion here would flake (as
    /// `instance::primary_keeps_the_unscoped_path` records).
    ///
    /// Keyed on `owns_shared_root_state()`, the ownership helper, rather than
    /// on the name of the wrapper predicate — the wrapper is being renamed by
    /// PR #951 as it grows to cover the heartbeat, the tree publisher and the
    /// worktree census, and a pin that breaks on a rename pins the wrong thing.
    #[test]
    #[expect(
        clippy::string_slice,
        reason = "legacy str byte slice — migrate to str::get / char_indices / str_utils::truncate_str; plan 2026-09-14-runner-str-byte-slice-class-has-no-lint-gate"
    )]
    fn a_secondary_never_reaches_the_sampler() {
        let src = fleet_prod_src();
        let fn_start = src
            .find("pub fn spawn_budget_republisher(")
            .expect("the sampler's host function must exist");
        let body = &src[fn_start..];
        // Bound the search to this function: the next top-level item.
        let end = body[1..]
            .find("\npub ")
            .map(|i| i + 1)
            .unwrap_or(body.len());
        let body = &body[..end];

        let gate = body
            .find("owns_shared_root_state()")
            .expect("spawn_budget_republisher must consult shared-state ownership");
        let sampler = body
            .find("resource_sample::publish_once()")
            .expect("the sampler must be driven from the already-gated republisher");
        assert!(
            gate < sampler,
            "the ownership gate must precede the sampler, or a secondary would \
             publish samples over the primary's device row"
        );

        assert_eq!(
            src.matches("resource_sample::publish_once()").count(),
            1,
            "exactly one production call site — a second one would need its own \
             gate, and the lesson of 2026-07-28 is that a rule keyed in one \
             place is the one that survives"
        );
    }

    /// The sampler must not have grown a timer of its own (plan §A2 corrected:
    /// the periodic publisher already exists; adding a second one is the defect).
    #[test]
    fn the_sampler_has_no_timer_of_its_own() {
        const SRC: &str = include_str!("resource_sample.rs");
        let prod = SRC
            .split_once("\n#[cfg(test)]")
            .map(|(a, _)| a)
            .unwrap_or(SRC);
        assert!(
            !prod.contains("tokio::spawn"),
            "the sampler rides `spawn_budget_republisher`'s loop — a task of its \
             own would escape that function's secondary-instance gate"
        );
    }

    /// Both spawn-pressure fields default to UNKNOWN — the same property the
    /// `ci_jobs_running` assertion above pins for its counter group.
    #[test]
    fn the_spawn_pressure_pair_defaults_to_unknown_never_zero() {
        for lane in [Lane::Host, Lane::Wsl, Lane::Threads] {
            let s = ResourceSample::empty(lane, None);
            assert_eq!(s.thread_count, None);
            assert_eq!(s.active_terminal_sessions, None);
        }
    }

    /// The wire names, pinned character-for-character.
    ///
    /// **The single most-defended silent-loss mode of this whole pipeline.**
    /// coord's ingest collects anything it does not recognise into
    /// `unknown_fields` and persists the row anyway, so a misspelt key here
    /// costs no error, no warning and no failed POST — the two `INTEGER`
    /// columns `lasac_01` added would simply stay NULL forever while the
    /// publisher looked healthy. Nothing but this test stands between a rename
    /// and that outcome.
    ///
    /// The types are pinned in the same breath: coord reads both columns as
    /// `Option<i32>` (the `build_slots_*` / `ci_jobs_running` `INTEGER` group),
    /// and an `i64` read off an `INTEGER` column is a runtime type error in
    /// tokio-postgres, not a widening. A JSON integer carries no width, so the
    /// only place that constraint can be enforced is the Rust field type —
    /// asserted here by round-tripping through `i32`'s exact bounds.
    #[test]
    fn the_spawn_pressure_pair_uses_coords_exact_wire_names_and_widths() {
        let mut s = ResourceSample::empty(Lane::Host, None);
        s.thread_count = Some(540);
        s.active_terminal_sessions = Some(130);
        let v = serde_json::to_value(&s).expect("serializes");
        let obj = v.as_object().expect("object");

        // The 2026-08-29 reading, under the names coord's ingest binds.
        assert_eq!(obj.get("thread_count").and_then(|v| v.as_i64()), Some(540));
        assert_eq!(
            obj.get("active_terminal_sessions").and_then(|v| v.as_i64()),
            Some(130)
        );
        // Near-misses that would land in `unknown_fields` and persist NULL.
        for typo in [
            "threads_count",
            "thread_counts",
            "threadCount",
            "active_terminal_session",
            "terminal_sessions",
            "activeTerminalSessions",
        ] {
            assert!(
                !obj.contains_key(typo),
                "{typo} is not a column coord binds — it would be swallowed by \
                 `unknown_fields` and the real column would stay NULL forever"
            );
        }

        // `Option<i32>`, not `Option<i64>`: the extremes must round-trip
        // exactly. This fails to compile the moment either field widens.
        let mut extremes = ResourceSample::empty(Lane::Host, None);
        extremes.thread_count = Some(i32::MAX);
        extremes.active_terminal_sessions = Some(i32::MIN);
        let v = serde_json::to_value(&extremes).expect("serializes");
        assert_eq!(v["thread_count"], serde_json::json!(i32::MAX));
        assert_eq!(v["active_terminal_sessions"], serde_json::json!(i32::MIN));
    }

    /// Unmeasured means ABSENT from the wire, not 0 — the sibling of
    /// `unmeasured_saturation_is_omitted_from_the_wire`, and the reason it
    /// matters more here: a `0` thread count or a `0` session count renders the
    /// most loaded device in the fleet as the idlest, and coord's `NULLS LAST`
    /// ranking would promote it to the front of the dispatch queue.
    #[test]
    fn an_unmeasured_spawn_pressure_field_is_absent_from_the_wire() {
        let s = ResourceSample::empty(Lane::Host, None);
        let v = serde_json::to_value(&s).expect("serializes");
        let obj = v.as_object().expect("object");
        for key in ["thread_count", "active_terminal_sessions"] {
            assert!(
                !obj.contains_key(key),
                "{key} must be absent when unmeasured — a 0 here reads as a \
                 perfectly idle runner on the axis built to catch a wedged one"
            );
        }
    }

    /// The pair is **host-lane only**: it describes this process and this
    /// device, so no other lane may carry it.
    ///
    /// The `wsl` lane is a different kernel with a different task table and
    /// holds none of this runner's PTYs; `Lane::Threads` is never published as a
    /// sample lane at all. Attaching a process-scoped number to either would
    /// attribute it to a pool that does not own it, and a per-lane row could not
    /// tell the difference afterwards.
    #[test]
    fn only_the_host_lane_carries_the_spawn_pressure_pair() {
        // Every non-host lane the publisher can construct.
        let wsl = parse_meminfo("MemTotal: 1024 kB\n", "Ubuntu-24.04".to_string()).expect("parses");
        assert_eq!(wsl.lane, "wsl");
        assert_eq!(wsl.thread_count, None);
        assert_eq!(wsl.active_terminal_sessions, None);

        let host = collect_host_lane();
        assert_eq!(host.lane, "host");
        // The thread sensor is readable on both platforms this fleet runs
        // (`/proc/self/task` on Linux, a ToolHelp snapshot on Windows), so the
        // host lane must actually carry a number — an always-None field would
        // pass every other assertion here while publishing nothing. Asserted on
        // presence, not on equality with a second reading: the harness spawns
        // and reaps threads between any two calls, so a value comparison would
        // be a flake generator (same argument as
        // `commit_probe_reports_a_coherent_pair_or_nothing`).
        assert!(
            host.thread_count.is_some_and(|n| n > 0),
            "the host lane must carry a live process thread count"
        );
        // The session count forwards the accessor verbatim, including its
        // `None`. Under `cargo test` there is no Tauri runtime and no managed
        // `TerminalManager`, and that case is UNKNOWN — never `Some(0)`, which
        // would claim the device is idle.
        assert_eq!(host.active_terminal_sessions, live_terminal_session_count());
        assert_eq!(
            live_terminal_session_count(),
            None,
            "no Tauri runtime is UNKNOWN, not zero sessions"
        );
    }

    /// The launch capacity coord admits against is the runner PROCESS's own
    /// admission, so only the host lane carries it, and it carries it on every
    /// tick (plan `2026-11-14-coord-spawn-admission-uses-the-runners-own-launch-ceiling`
    /// Phase 2 step 4).
    ///
    /// Mutation: drop the `set_launch_capacity` call from `collect_host_lane`
    /// (the host asserts fail), or call it from `parse_meminfo` (the WSL ones do).
    #[test]
    fn the_host_lane_publishes_the_launch_fields_and_wsl_does_not() {
        let wsl = parse_meminfo("MemTotal: 1024 kB\n", "Ubuntu-24.04".to_string()).expect("parses");
        assert_eq!(wsl.lane, "wsl");
        assert_eq!(wsl.launch_headroom, None);
        assert_eq!(wsl.launch_verdict, None);
        assert_eq!(wsl.thread_graded, None);
        assert_eq!(wsl.thread_warn_ceiling, None);
        assert_eq!(wsl.thread_critical_ceiling, None);
        let wsl_json = serde_json::to_value(&wsl).expect("serializes");
        for key in [
            "launch_headroom",
            "launch_verdict",
            "thread_graded",
            "thread_warn_ceiling",
            "thread_critical_ceiling",
        ] {
            assert!(
                wsl_json.get(key).is_none(),
                "the wsl lane must not carry {key}"
            );
        }

        let host = collect_host_lane();
        let verdict = host
            .launch_verdict
            .clone()
            .expect("the host lane must publish a launch verdict on every tick");
        assert!(
            [
                "proceed",
                "warn",
                "critical",
                "guard_disabled",
                "unreadable"
            ]
            .contains(&verdict.as_str()),
            "{verdict}"
        );
        if verdict == "guard_disabled" {
            // A disabled guard enforces nothing: no number, never a 0.
            assert_eq!(host.launch_headroom, None);
            assert_eq!(host.thread_warn_ceiling, None);
        } else {
            let headroom = host
                .launch_headroom
                .expect("an enabled guard publishes headroom");
            let cap = i32::try_from(crate::launch_capacity::LAUNCH_HEADROOM_CAP).expect("small");
            assert!((0..=cap).contains(&headroom), "{headroom}");
            let (warn, critical) = (
                host.thread_warn_ceiling.expect("warn ceiling"),
                host.thread_critical_ceiling.expect("critical ceiling"),
            );
            assert!(warn > 0 && critical >= warn, "{warn} / {critical}");
        }
        // The wire names coord's ingest DTO keys on.
        let host_json = serde_json::to_value(&host).expect("serializes");
        assert_eq!(host_json["launch_verdict"], verdict.as_str());

        // The setter maps every field, and a disabled guard serializes no number.
        let mut probe = ResourceSample::empty(Lane::Host, None);
        probe.set_launch_capacity(&crate::launch_capacity::LaunchCapacity {
            verdict: crate::launch_capacity::LaunchVerdict::Warn,
            headroom: Some(0),
            graded: Some(380),
            warn: Some(376),
            critical: Some(usize::MAX),
        });
        let v = serde_json::to_value(&probe).expect("serializes");
        assert_eq!(v["launch_headroom"], 0);
        assert_eq!(v["launch_verdict"], "warn");
        assert_eq!(v["thread_graded"], 380);
        assert_eq!(v["thread_warn_ceiling"], 376);
        assert_eq!(
            v["thread_critical_ceiling"],
            i32::MAX,
            "saturates, never wraps"
        );
        probe.set_launch_capacity(&crate::launch_capacity::LaunchCapacity {
            verdict: crate::launch_capacity::LaunchVerdict::GuardDisabled,
            headroom: None,
            graded: None,
            warn: None,
            critical: None,
        });
        let v = serde_json::to_value(&probe).expect("serializes");
        assert!(v.get("launch_headroom").is_none());
        assert_eq!(v["launch_verdict"], "guard_disabled");
    }

    /// The host lane's `blocking_lanes` breakdown must actually reflect
    /// [`tracked_blocking_by_thread`] — an always-`None` or always-empty field
    /// would pass a shape check while publishing nothing useful during an
    /// incident, exactly the failure mode
    /// `only_the_host_lane_carries_the_spawn_pressure_pair` above guards
    /// against for `thread_count`.
    ///
    /// Puts one tracked body in flight on a thread this fixture names, so the
    /// expected lane key is this fixture's own name (or, once the binary has
    /// used up every named lane, the overflow lane) rather than whatever the
    /// test harness happened to call the running thread — same technique
    /// `wedge_diagnostics`'s own
    /// `assert_a_body_is_charged_to_its_spawner` fixture uses. `spawn_blocking_tracked`
    /// charges the GLOBAL lane table (there is no way to hand it a private
    /// one from outside `wedge_diagnostics`), so this asserts presence and the
    /// fixture's own count rather than an exact whole-map equality against a
    /// second, separately-timed read — the same "asserted on presence, not
    /// equality" call the spawn-pressure test above makes, and for the same
    /// reason: the global table is shared with whatever else this test binary
    /// is doing concurrently.
    #[test]
    fn the_host_lane_carries_the_blocking_lane_breakdown() {
        const SPAWNER: &str = "resource-sample-blocking-fixture";
        let (entered_tx, entered_rx) = std::sync::mpsc::channel::<()>();
        let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
        let fixture = std::thread::Builder::new()
            .name(SPAWNER.to_string())
            .spawn(move || {
                let rt = tokio::runtime::Builder::new_multi_thread()
                    .worker_threads(1)
                    .enable_all()
                    .build()
                    .expect("runtime");
                let _guard = rt.enter();
                let jh = spawn_blocking_tracked(move || {
                    let _ = entered_tx.send(());
                    let _ = release_rx.recv();
                });
                rt.block_on(jh).expect("join the tracked body");
            })
            .expect("spawn the named fixture thread");

        entered_rx
            .recv_timeout(Duration::from_secs(10))
            .expect("the tracked body must start running");

        // A non-host lane must never see this — same placement argument as
        // `only_the_host_lane_carries_the_spawn_pressure_pair`.
        let wsl = parse_meminfo("MemTotal: 1024 kB\n", "Ubuntu-24.04".to_string()).expect("parses");
        assert_eq!(wsl.blocking_lanes, None);

        // WHICH lane the body was charged to is a property of the whole test
        // binary, not of this module: lanes are keyed by distinct thread name,
        // first-come and never released, so once `MAX_BLOCKING_LANES` distinct
        // thread names in this binary have charged a tracked body, this
        // fixture's body lands in the overflow lane. Asserting the named lane
        // unconditionally reddened qontinui/qontinui-runner#2707, which added
        // tracked-body call sites that tests in this binary exercise — the
        // #1447 shape `wedge_diagnostics`'s `LaneTable` doc describes. So read
        // the lane from the source of truth `collect_host_lane` reads, then
        // require the published map to carry the fixture in THAT lane. The
        // overflow branch can only check presence; that `collect_host_lane`
        // publishes the live table at all is pinned by source in
        // `the_host_lane_publishes_the_live_blocking_lane_table`.
        let live = tracked_blocking_by_thread();
        let charged_to = if live.contains_key(SPAWNER) {
            SPAWNER
        } else {
            OVERFLOW_LANE_NAME
        };
        eprintln!("blocking-lane fixture charged to {charged_to}");
        assert!(
            live.get(charged_to).copied().is_some_and(|n| n >= 1),
            "the fixture's body must still be tracked while it is in flight: {live:?}"
        );

        let host = collect_host_lane();
        let published = host
            .blocking_lanes
            .as_ref()
            .expect("the host lane must publish a blocking_lanes map");
        if charged_to == SPAWNER {
            // A free lane: the fixture owns it alone, so the count is exact.
            assert_eq!(
                published.get(SPAWNER).copied(),
                Some(1),
                "the fixture's own in-flight body did not appear in the published \
                 breakdown: {published:?}"
            );
        } else {
            // Lanes exhausted: the overflow lane is shared with every other
            // overflowed body still in flight, so only presence is exact.
            assert!(
                published
                    .get(OVERFLOW_LANE_NAME)
                    .copied()
                    .is_some_and(|n| n >= 1),
                "the fixture's body overflowed, but the published breakdown has no \
                 {OVERFLOW_LANE_NAME} entry: {published:?}"
            );
        }

        let _ = release_tx.send(());
        fixture.join().expect("fixture thread");
    }

    /// The socket census's wire names, pinned for the same reason the
    /// spawn-pressure pair's are: coord's ingest DTO tolerates
    /// `unknown_fields`, so a misspelt key here costs no error, no warning and
    /// no failed POST — the columns would simply stay NULL forever while the
    /// publisher looked healthy. `thread_count` and `active_terminal_sessions`
    /// are the standing proof that "the runner sends it" is not evidence it
    /// lands anywhere.
    ///
    /// A sibling change binds these exact six names in coord's ingest and in
    /// the migration that adds the columns. Nothing but this test stands
    /// between a rename here and a silently frozen axis there.
    #[test]
    fn the_socket_census_uses_coords_exact_wire_names() {
        let mut s = ResourceSample::empty(Lane::Host, None);
        s.sock_probe_port = Some(9876);
        s.sock_close_wait_local = Some(1);
        s.sock_close_wait_remote = Some(2);
        s.sock_established_local = Some(3);
        s.sock_time_wait_local = Some(4);
        s.sock_source = Some("ss".to_string());
        let v = serde_json::to_value(&s).expect("serializes");
        let obj = v.as_object().expect("object");

        assert_eq!(
            obj.get("sock_probe_port").and_then(|v| v.as_u64()),
            Some(9876)
        );
        assert_eq!(
            obj.get("sock_close_wait_local").and_then(|v| v.as_u64()),
            Some(1)
        );
        assert_eq!(
            obj.get("sock_close_wait_remote").and_then(|v| v.as_u64()),
            Some(2)
        );
        assert_eq!(
            obj.get("sock_established_local").and_then(|v| v.as_u64()),
            Some(3)
        );
        assert_eq!(
            obj.get("sock_time_wait_local").and_then(|v| v.as_u64()),
            Some(4)
        );
        assert_eq!(obj.get("sock_source").and_then(|v| v.as_str()), Some("ss"));

        // Near-misses that would land in `unknown_fields` and persist NULL.
        for typo in [
            "socket_probe_port",
            "sock_port",
            "sockCloseWaitLocal",
            "sock_close_wait",
            "close_wait_local",
            "sock_closewait_remote",
            "sock_established",
            "sock_time_wait",
            "sock_census_source",
        ] {
            assert!(
                !obj.contains_key(typo),
                "{typo} is not a column coord binds — it would be swallowed by \
                 `unknown_fields` and the real column would stay NULL forever"
            );
        }
    }

    /// Coord binds these exact three names (web `slice_tel_01`); a rename lands
    /// in `unknown_fields` and the real column stays NULL forever. Unmeasured
    /// is ABSENT from the wire, never 0 or an empty object.
    #[test]
    fn the_slice_telemetry_uses_the_migrations_exact_wire_names() {
        let mut s = ResourceSample::empty(Lane::Host, None);
        let v = serde_json::to_value(&s).expect("serializes");
        for key in ["cgroup_slices", "psi", "slice_source"] {
            assert!(
                !v.as_object().unwrap().contains_key(key),
                "{key} must be absent when unmeasured"
            );
        }
        s.cgroup_slices = Some(serde_json::json!({"ci-runners.slice": {"memory_current": 1}}));
        s.psi = Some(serde_json::json!({"system": {}}));
        s.slice_source = Some("linux_cgroup_v2".to_string());
        let v = serde_json::to_value(&s).expect("serializes");
        let obj = v.as_object().unwrap();
        assert!(obj["cgroup_slices"]["ci-runners.slice"].is_object());
        assert!(obj["psi"].is_object());
        assert_eq!(obj["slice_source"], "linux_cgroup_v2");
    }

    /// Only the host lane takes the slice reading; off Linux it says
    /// `not_supported` rather than publishing values.
    #[test]
    fn only_the_host_lane_takes_a_slice_reading() {
        let wsl = parse_meminfo("MemTotal: 1024 kB\n", "Ubuntu-24.04".to_string()).expect("parses");
        assert_eq!(wsl.slice_source, None);
        assert_eq!(wsl.cgroup_slices, None);
        let host = collect_host_lane();
        let source = host
            .slice_source
            .as_deref()
            .expect("the host lane always states a slice source");
        assert!(matches!(source, "linux_cgroup_v2" | "not_supported"));
        #[cfg(not(target_os = "linux"))]
        {
            assert_eq!(source, "not_supported");
            assert_eq!(host.cgroup_slices, None);
            assert_eq!(host.psi, None);
        }
    }

    /// The source vocabulary on the wire is exactly the three strings coord's
    /// column accepts, and it has ONE home — the census enum. A second literal
    /// here is how a renamed source becomes a value coord silently never
    /// matches.
    #[test]
    fn the_socket_source_vocabulary_has_one_home() {
        use crate::fleet::socket_census::CensusSource;
        assert_eq!(CensusSource::Ss.as_str(), "ss");
        assert_eq!(CensusSource::Netstat.as_str(), "netstat");
        assert_eq!(CensusSource::Unavailable.as_str(), "unavailable");
    }

    /// Unmeasured means ABSENT from the wire, not 0.
    ///
    /// A `0` in `sock_close_wait_local` is the single most dangerous value this
    /// axis can carry: it renders a runner whose accept path is starved as one
    /// with a perfectly clean socket table, on the only instrument that can see
    /// the difference. That conflation — an unmeasured count read as a measured
    /// zero — is the whole reason the plan this field comes from exists.
    #[test]
    fn an_unmeasured_socket_field_is_absent_from_the_wire() {
        let s = ResourceSample::empty(Lane::Host, None);
        let v = serde_json::to_value(&s).expect("serializes");
        let obj = v.as_object().expect("object");
        for key in [
            "sock_probe_port",
            "sock_close_wait_local",
            "sock_close_wait_remote",
            "sock_established_local",
            "sock_time_wait_local",
            "sock_source",
        ] {
            assert!(
                !obj.contains_key(key),
                "{key} must be absent when unmeasured — a 0 here reads as a \
                 clean socket table on a starved accept path"
            );
        }
    }

    /// The census is **host-lane only**, and a failed census is still a
    /// statement.
    ///
    /// Two distinct absences must stay distinguishable on the wire:
    ///
    /// * the `wsl` lane publishes NO socket fields at all — a different network
    ///   namespace whose table holds none of this runner's sockets, so "never
    ///   asked" is the honest reading;
    /// * the host lane always publishes `sock_probe_port` and `sock_source`,
    ///   even when the probe failed (`"unavailable"`), so "asked and got no
    ///   answer" is legible as such rather than as silence.
    ///
    /// The counters themselves are asserted structurally: `ss` may or may not
    /// be installed on a given CI image, so a value assertion here would be a
    /// flake. What must hold on every image is the INVARIANT — counters are
    /// populated together with a real source, or not at all.
    #[test]
    fn only_the_host_lane_takes_a_socket_census_and_a_failed_one_still_speaks() {
        let wsl = parse_meminfo("MemTotal: 1024 kB\n", "Ubuntu-24.04".to_string()).expect("parses");
        assert_eq!(wsl.lane, "wsl");
        assert_eq!(wsl.sock_probe_port, None);
        assert_eq!(wsl.sock_close_wait_local, None);
        assert_eq!(wsl.sock_close_wait_remote, None);
        assert_eq!(wsl.sock_established_local, None);
        assert_eq!(wsl.sock_time_wait_local, None);
        assert_eq!(
            wsl.sock_source, None,
            "a lane that never probes says nothing — not \"unavailable\", which \
             would claim it tried"
        );

        let host = collect_host_lane();
        assert_eq!(host.lane, "host");
        assert!(
            host.sock_probe_port.is_some_and(|p| p > 0),
            "the host lane must name the port it censused"
        );
        let source = host
            .sock_source
            .as_deref()
            .expect("the host lane always reports a source");
        assert!(
            matches!(source, "ss" | "netstat" | "unavailable"),
            "unexpected census source {source:?}"
        );

        // The invariant: all four counters move together with a real source.
        let measured = [
            host.sock_close_wait_local,
            host.sock_close_wait_remote,
            host.sock_established_local,
            host.sock_time_wait_local,
        ];
        if source == "unavailable" {
            assert!(
                measured.iter().all(|c| c.is_none()),
                "an unavailable census must publish no counts — a 0 here is a \
                 fabricated measurement"
            );
        } else {
            assert!(
                measured.iter().all(|c| c.is_some()),
                "a census from {source} must carry all four counts, or it is \
                 half a reading"
            );
        }
    }

    /// The `usize -> i32` narrowing saturates rather than wrapping.
    ///
    /// A wrapped count is worse than no count: on a 64-bit host a thread figure
    /// past `i32::MAX` would land NEGATIVE, and a negative reading grades `ok`
    /// against any ceiling at all — on a box that just exhausted its thread
    /// table. (Which ceiling a consumer applies is now machine-dependent; the
    /// narrowing hazard is the same either way.) The value is absurd in
    /// practice, which is exactly why nothing else would catch it.
    #[test]
    fn the_usize_to_i32_narrowing_saturates_rather_than_wrapping() {
        let narrow = |n: usize| n.min(i32::MAX as usize) as i32;
        assert_eq!(narrow(540), 540);
        assert_eq!(narrow(i32::MAX as usize), i32::MAX);
        assert_eq!(narrow(i32::MAX as usize + 1), i32::MAX);
        assert_eq!(narrow(usize::MAX), i32::MAX);
        // `as` alone would have wrapped these to negatives.
        assert!(narrow(usize::MAX) > 0);
        assert!(narrow(i32::MAX as usize + 1) > 0);
        // And it is the same idiom the host lane actually uses — a second,
        // divergent narrowing at the call site would defeat this test, so pin
        // the call site's shape too. Both spawn-pressure probes must clamp;
        // neither may reach for a bare `as i32`.
        let body = collect_host_lane_src();
        assert!(body.contains("thread_count_reading()"));
        assert_eq!(
            body.matches("as i32").count(),
            body.matches("min(i32::MAX").count(),
            "every `as i32` in the host lane must be preceded by its clamp — a \
             bare narrowing is how a count becomes a negative, and a negative \
             reads `ok` against every ceiling this sample can carry"
        );
    }

    /// The launch capacity on a host sample is judged against the SAME memory
    /// reading the sample publishes: `collect_host_lane` takes exactly one
    /// `memory_status()` and never reaches for a second, independent reading
    /// through `lane_verdicts()` or an `AdmissionReading::live()` /
    /// `launch_capacity::live()`-style call. A lexical guard.
    ///
    /// Mutation: call `crate::launch_capacity::live()` (or
    /// `resource_guard::lane_verdicts()`) from `collect_host_lane`, or take a
    /// second `memory_status()`.
    #[test]
    fn the_host_lane_judges_launch_capacity_on_the_memory_reading_it_publishes() {
        let body = collect_host_lane_src();
        assert_eq!(
            body.matches("memory_status()").count(),
            1,
            "collect_host_lane must take exactly ONE memory reading"
        );
        for second_reading in [
            "lane_verdicts()",
            "spawn_gate_reading()",
            "available_commit_bytes()",
            "available_phys_bytes()",
            "exhaustion_memory_reading(",
        ] {
            assert!(
                !body.contains(second_reading),
                "collect_host_lane must not take a second memory reading through {second_reading}"
            );
        }
        assert!(
            !body.contains("::live()"),
            "collect_host_lane must not take a second reading through a ::live() constructor"
        );
        assert!(
            body.contains("launch_capacity::live_with_memory("),
            "the launch capacity must be built from the passed-in reading"
        );
    }

    /// Source pin beside `the_host_lane_carries_the_blocking_lane_breakdown`,
    /// whose overflow branch can only check that the shared overflow lane is
    /// present: the host lane's `blocking_lanes` must be built from the LIVE
    /// tracked-body table, not a cached or synthesized map.
    #[test]
    fn the_host_lane_publishes_the_live_blocking_lane_table() {
        let body = collect_host_lane_src();
        assert!(
            body.contains("s.blocking_lanes = Some(\n        tracked_blocking_by_thread()"),
            "collect_host_lane must publish blocking_lanes from tracked_blocking_by_thread()"
        );
    }

    /// The dynamic GPU axes ride the HOST lane under coord's `gpu` key with
    /// coord's exact entry shape; `not_supported` is the exact string; an
    /// unmeasured reading is absent from the wire (never `0`, never `[]`);
    /// and no other lane ever serializes `gpu` (coord nulls it there and
    /// counts a decline). Plan 2026-10-01 Decision 3 / amendment 2026-10-23.
    #[test]
    fn the_gpu_axes_ride_the_host_lane_only_under_coords_key() {
        use crate::fleet::gpu_sample::{GpuAxes, GpuWire};
        let reading = || {
            Some(GpuWire::Gpus(vec![
                GpuAxes {
                    index: 0,
                    util_pct: Some(0.0),
                    mem_used_bytes: Some(3561 * 1024 * 1024),
                    power_w: Some(25.43),
                    temp_c: Some(45.0),
                },
                GpuAxes {
                    index: 1,
                    util_pct: None,
                    mem_used_bytes: None,
                    power_w: None,
                    temp_c: None,
                },
            ]))
        };

        let mut host = ResourceSample::empty(Lane::Host, None);
        host.set_gpu(reading());
        let v = serde_json::to_value(&host).unwrap();
        let gpu = v["gpu"].as_array().expect("an array under `gpu`");
        assert_eq!(gpu.len(), 2);
        for e in gpu {
            let mut keys: Vec<&str> = e.as_object().unwrap().keys().map(String::as_str).collect();
            keys.sort_unstable();
            assert_eq!(
                keys,
                ["index", "mem_used_bytes", "power_w", "temp_c", "util_pct"]
            );
            assert!(e["index"].is_u64(), "index is a JSON integer: {e}");
        }
        assert!(
            gpu[0]["mem_used_bytes"].is_u64(),
            "bytes are a JSON integer"
        );
        assert_eq!(gpu[0]["mem_used_bytes"], 3_733_979_136_u64);
        assert_eq!(gpu[0]["util_pct"], 0.0, "an idle GPU is a measured zero");
        for k in ["util_pct", "mem_used_bytes", "power_w", "temp_c"] {
            assert!(gpu[1][k].is_null(), "{k} must stay null, never 0: {v}");
        }

        host.set_gpu(Some(GpuWire::NotSupported));
        let v = serde_json::to_value(&host).unwrap();
        assert_eq!(v["gpu"], "not_supported");

        host.set_gpu(None);
        let v = serde_json::to_value(&host).unwrap();
        assert!(
            !v.as_object().unwrap().contains_key("gpu"),
            "an unmeasured GPU reading is absent from the wire, never 0 or []"
        );

        // The `wsl` lane never carries `gpu`, even when handed a reading.
        let mut wsl = parse_meminfo("MemTotal: 2048 kB\n", "Ubuntu".into()).expect("lane");
        assert!(!serde_json::to_value(&wsl)
            .unwrap()
            .as_object()
            .unwrap()
            .contains_key("gpu"));
        wsl.set_gpu(reading());
        assert_eq!(wsl.gpu, None);
        assert!(!serde_json::to_value(&wsl)
            .unwrap()
            .as_object()
            .unwrap()
            .contains_key("gpu"));
    }

    /// coord's `validate_measured` refuses an axis outside its
    /// `MEASURED_AXES` (`crates/coord/src/device_resource_samples.rs`), and
    /// `validate_item` then drops the WHOLE row. That list carries no `gpu`
    /// (nor does coord#3473), so the host lane must not name one — the GPU
    /// reading's absence is carried by the `gpu` value itself. Revisit both
    /// sides together: extend this list only when coord's does.
    #[test]
    fn the_host_lane_manifest_names_only_axes_coord_accepts() {
        const COORD_MEASURED_AXES: &[&str] = &[
            "load_1m",
            "load_5m",
            "load_15m",
            "psi_memory",
            "psi_cpu",
            "psi_io",
            "oom_kill_total",
            "boot_id",
        ];
        let accepted = |s: &ResourceSample| {
            for axis in s.measured.iter().flat_map(|m| m.keys()) {
                assert!(
                    COORD_MEASURED_AXES.contains(&axis.as_str()),
                    "coord would drop the whole row for measured axis {axis:?}"
                );
            }
        };
        let mut s = ResourceSample::empty(Lane::Host, None);
        s.set_host_axes(&crate::fleet::host_axes::windows_axes());
        s.set_gpu(Some(crate::fleet::gpu_sample::GpuWire::NotSupported));
        accepted(&s);
        assert!(!s.measured.as_ref().unwrap().contains_key("gpu"));
        // The real host lane, GPU reading included.
        accepted(&collect_host_lane());
    }

    /// The GPU reading forks `nvidia-smi`, so it must be taken inside
    /// `collect_host_lane` — which `collect` runs on the blocking pool — and
    /// never from the `wsl` lane's collector, which runs on the async worker.
    #[test]
    fn the_gpu_reading_is_taken_on_the_blocking_host_lane_only() {
        assert!(
            collect_host_lane_src().contains("s.set_gpu(crate::fleet::gpu_sample::host_gpu());"),
            "the host lane must take the dynamic GPU reading"
        );
        const SRC: &str = include_str!("resource_sample.rs");
        let prod = SRC.split_once("\n#[cfg(test)]").map_or(SRC, |(a, _)| a);
        let (_, collect) = prod
            .split_once("pub(crate) async fn collect()")
            .expect("collect is defined");
        let (collect, _) = collect.split_once("\n}\n").expect("collect ends");
        assert!(
            collect.contains("spawn_blocking_tracked(collect_host_lane)"),
            "the host lane (and its nvidia-smi fork) must run on the blocking pool"
        );
        assert_eq!(
            prod.matches("gpu_sample::host_gpu()").count(),
            1,
            "the GPU reading has exactly one call site, in collect_host_lane"
        );
    }

    /// The POPULATION seam of the dynamic GPU axes: the host-lane sample that
    /// `collect` publishes carries coord's `gpu` key. The test enters through
    /// `collect_host_lane` itself, the function `collect` runs on the blocking
    /// pool, and reads only the serialized wire value. So a GPU reading that is
    /// built but never written onto the published sample fails here.
    ///
    /// What the host owes depends on the box, so each arm is exact:
    /// * census kill switch engaged, or a runner inside a WSL guest: no `gpu`;
    /// * no `nvidia-smi` on PATH nor at WSL's fallback: exactly
    ///   `"not_supported"`;
    /// * `nvidia-smi` installed: a 1..=16-entry array, or absent when the run
    ///   failed (UNKNOWN is legal; `0` and `[]` never are).
    ///
    /// Retried briefly, because the reading is single-flight: a concurrent test
    /// inside `collect_host_lane` can leave one call's key off.
    ///
    /// Mutation: drop the GPU write from `collect_host_lane`. On a host with no
    /// NVIDIA tooling the `"not_supported"` arm then fails.
    ///
    /// `owned` reads only the local switch and the WSL check: the tenant
    /// control `workload_census_enabled`, which `host_gpu` also honours
    /// (through `workload_census::census_enabled`), is written only by the
    /// fleet-policy poll loop, which no test runs, so it is always on here.
    #[test]
    fn the_published_host_lane_sample_carries_coords_gpu_key() {
        let owned = std::env::var("QONTINUI_WORKLOAD_CENSUS")
            .ok()
            .is_none_or(|v| v.trim() != "0")
            && crate::fleet::computer::identity::host_kind() != "wsl_guest";
        let mut dirs: Vec<std::path::PathBuf> = std::env::var_os("PATH")
            .map(|p| std::env::split_paths(&p).collect())
            .unwrap_or_default();
        if cfg!(target_os = "linux") {
            dirs.push("/usr/lib/wsl/lib".into());
        }
        let bin = if cfg!(windows) {
            "nvidia-smi.exe"
        } else {
            "nvidia-smi"
        };
        let installed = dirs.iter().any(|d| d.join(bin).is_file());

        let gpu_of = || {
            serde_json::to_value(collect_host_lane())
                .expect("the host lane serializes")
                .get("gpu")
                .cloned()
        };
        let mut gpu = gpu_of();
        for _ in 0..40 {
            // Retry only where `None` is illegal: an owned reading on a host
            // with no nvidia-smi. Elsewhere `None` is already an answer.
            if gpu.is_some() || !owned || installed {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(50));
            gpu = gpu_of();
        }

        if !owned {
            assert_eq!(
                gpu, None,
                "a disowned GPU reading (kill switch or WSL guest) sends no `gpu`"
            );
            return;
        }
        match gpu {
            None => assert!(
                installed,
                "with no nvidia-smi installed the host lane must send \"not_supported\", \
                 never leave `gpu` off"
            ),
            Some(serde_json::Value::String(s)) => {
                assert_eq!(s, "not_supported");
                assert!(
                    !installed,
                    "an installed nvidia-smi yields a reading or UNKNOWN, never not_supported"
                );
            }
            Some(serde_json::Value::Array(a)) => {
                assert!(installed, "a GPU array needs an installed nvidia-smi");
                assert!(
                    (1..=16).contains(&a.len()),
                    "1..=16 entries, never []: {a:?}"
                );
                for e in &a {
                    assert!(e["index"].is_u64(), "index is a JSON integer: {e}");
                }
            }
            Some(other) => panic!("`gpu` must be an array or \"not_supported\": {other}"),
        }
    }

    /// The production body of [`collect_host_lane`], for the structural pins
    /// above and below. Split off the test module first, so a call site written
    /// inside a test cannot satisfy a pin that production code fails — the same
    /// discipline as [`fleet_prod_src`].
    #[expect(
        clippy::string_slice,
        reason = "legacy str byte slice — migrate to str::get / char_indices / str_utils::truncate_str; plan 2026-09-14-runner-str-byte-slice-class-has-no-lint-gate"
    )]
    fn collect_host_lane_src() -> &'static str {
        const SRC: &str = include_str!("resource_sample.rs");
        let prod = SRC
            .split_once("\n#[cfg(test)]")
            .map(|(a, _)| a)
            .unwrap_or(SRC);
        let start = prod
            .find("fn collect_host_lane()")
            .expect("the host lane collector must exist");
        let body = &prod[start..];
        let end = body.find("\n}\n").map(|i| i + 3).unwrap_or(body.len());
        &body[..end]
    }

    /// `top_consumers: None` must OMIT the key (UNKNOWN), never serialize it as
    /// `null` or as an empty object; `Some` must serialize it.
    #[test]
    fn top_consumers_none_omits_the_key_and_some_publishes_it() {
        let mut s = ResourceSample::empty(Lane::Host, None);
        let v = serde_json::to_value(&s).unwrap();
        assert!(
            v.as_object().unwrap().get("top_consumers").is_none(),
            "None must omit the key entirely: {v}"
        );
        s.top_consumers = crate::fleet::top_consumers::finish(Some((vec![], 2, 2)), 5);
        let v = serde_json::to_value(&s).unwrap();
        assert_eq!(v["top_consumers"]["scanned"], 2);
        assert_eq!(v["top_consumers"]["entries"], serde_json::json!([]));
    }

    /// The production source of `fleet::top_consumers`, test module split off
    /// for the same reason as [`collect_host_lane_src`].
    fn top_consumers_prod_src() -> &'static str {
        const SRC: &str = include_str!("top_consumers.rs");
        SRC.split_once("\n#[cfg(test)]")
            .map(|(a, _)| a)
            .unwrap_or(SRC)
    }

    /// **The top-consumers reading never spawns a child** (plan
    /// `2026-11-05-devops-a-host-commit-climb-to-99-7-percent-names-no-consumer-and-reads-ok-two-minutes-out`,
    /// D1). It matters most on a host near commit exhaustion, which is exactly
    /// the host that cannot be relied on to spawn one (`0xc0000142`) — so a
    /// `tasklist` / `ps` fork here would fail precisely when the reading is
    /// needed. Structural: refuses `Command::` and `spawn(` in the host-lane
    /// body and in the whole reader module, and pins that the host lane
    /// actually calls the reader.
    #[test]
    fn the_top_consumers_reading_spawns_no_child_process() {
        let host = collect_host_lane_src();
        assert!(
            host.contains("top_consumers::collect()"),
            "collect_host_lane must publish top_consumers"
        );
        for (what, src) in [
            ("collect_host_lane", host),
            ("fleet::top_consumers", top_consumers_prod_src()),
        ] {
            for needle in ["Command::", "Command::new", "spawn("] {
                assert!(
                    !src.contains(needle),
                    "{what} must not contain `{needle}` — the commit-consumer \
                     reading is a ToolHelp snapshot / /proc walk, never a child process"
                );
            }
        }
        // And it never reads a command line: argv carries secrets.
        let reader = top_consumers_prod_src();
        for needle in ["/cmdline", "/environ", "GetCommandLine", "PEB"] {
            assert!(
                !reader.contains(needle),
                "fleet::top_consumers must not read `{needle}` — name is the image name only"
            );
        }
    }

    /// The spawn gate must NOT have grown either reading.
    ///
    /// [`spawn_gate_reading`] is deliberately the smallest reading that answers
    /// its question, and it is called SYNCHRONOUSLY on a tokio worker on the way
    /// to opening a PTY. The Windows thread snapshot walks every thread on the
    /// box; the session count takes the `TerminalManager` mutex that the spawn
    /// path itself is about to take. Both are affordable on a 30 s publish loop
    /// and neither belongs before a PTY. (The gate does consult a thread
    /// reading — through `resource_guard::evaluate_threads`, taken at the
    /// instant it decides, not smuggled through the publisher's reading.)
    #[test]
    #[expect(
        clippy::string_slice,
        reason = "legacy str byte slice — migrate to str::get / char_indices / str_utils::truncate_str; plan 2026-09-14-runner-str-byte-slice-class-has-no-lint-gate"
    )]
    fn the_spawn_gate_reading_did_not_grow_the_spawn_pressure_probes() {
        const SRC: &str = include_str!("resource_sample.rs");
        let prod = SRC
            .split_once("\n#[cfg(test)]")
            .map(|(a, _)| a)
            .unwrap_or(SRC);
        let start = prod
            .find("pub(crate) fn spawn_gate_reading()")
            .expect("the gate's reading must exist");
        let body = &prod[start..];
        let end = body.find("\n}\n").map(|i| i + 3).unwrap_or(body.len());
        let body = &body[..end];
        assert!(
            !body.contains("thread_count_reading"),
            "the pre-PTY gate must not walk a thread snapshot"
        );
        assert!(
            !body.contains("live_terminal_session_count"),
            "the pre-PTY gate must not take the TerminalManager mutex"
        );
    }

    /// §A3: the exported floor probe and the snapshot's
    /// `commit_available_bytes` are the same reading, taken once — and, since
    /// Phase 1 of `2026-08-08-memory-floors-watch-commit-and-physical`, so are
    /// the physical pair and `available_phys_bytes`.
    ///
    /// Asserted on the *shape* rather than by comparing two calls: free memory
    /// moves between any two reads, so a value comparison would be a flake
    /// generator. What must hold is that each pair is coherent — either the
    /// machine reports both numbers or neither, and used can never exceed the
    /// ceiling. A `commit_available > commit_total` (or
    /// `phys_available > phys_total`) row would make every downstream ratio
    /// nonsense.
    #[test]
    fn memory_probe_reports_coherent_pairs_or_nothing() {
        match memory_status() {
            Some(m) => {
                assert!(m.commit_total > 0, "a commit ceiling of 0 is not a reading");
                assert!(
                    m.commit_available <= m.commit_total,
                    "free commit {} exceeds the commit limit {}",
                    m.commit_available,
                    m.commit_total
                );
                assert!(m.phys_total > 0, "a physical ceiling of 0 is not a reading");
                assert!(
                    m.phys_available <= m.phys_total,
                    "free physical {} exceeds installed RAM {}",
                    m.phys_available,
                    m.phys_total
                );
                assert!(available_commit_bytes().is_some());
                assert!(available_phys_bytes().is_some());
            }
            None => {
                assert!(
                    available_commit_bytes().is_none(),
                    "the floor probe must go dark exactly when the snapshot does \
                     — a lane that fails open while the dashboard shows a number \
                     is the divergence §A3 exists to end"
                );
                assert!(
                    available_phys_bytes().is_none(),
                    "the physical probe must go dark with its sibling — they are \
                     one reading, not two"
                );
            }
        }
    }

    /// One OS call, both readings — pinned on the source so the property cannot
    /// be lost to a refactor.
    ///
    /// The whole reason Phase 1 is behaviour-neutral and free is that
    /// `GlobalMemoryStatusEx` fills the physical pair into the same buffer as
    /// the commit pair. If either accessor, or the spawn gate, grew a *second*
    /// call to `memory_status()`, the "no extra syscall" argument in
    /// `spawn_gate_reading`'s doc would quietly stop being true — and on the
    /// pre-PTY path that argument is the reason the reading is allowed at all.
    #[test]
    #[expect(
        clippy::string_slice,
        reason = "legacy str byte slice — migrate to str::get / char_indices / str_utils::truncate_str; plan 2026-09-14-runner-str-byte-slice-class-has-no-lint-gate"
    )]
    fn one_os_call_yields_both_readings() {
        const SRC: &str = include_str!("resource_sample.rs");
        let prod = SRC
            .split_once("\n#[cfg(test)]")
            .map(|(a, _)| a)
            .unwrap_or(SRC);
        let body_of = |sig: &str| -> &str {
            let start = prod.find(sig).unwrap_or_else(|| panic!("{sig} must exist"));
            let rest = &prod[start..];
            let end = rest.find("\n}\n").map(|i| i + 3).unwrap_or(rest.len());
            &rest[..end]
        };
        for sig in [
            "pub(crate) fn spawn_gate_reading()",
            "pub(crate) fn available_commit_bytes()",
            "pub(crate) fn available_phys_bytes()",
        ] {
            assert_eq!(
                body_of(sig).matches("memory_status()").count(),
                1,
                "{sig} must take exactly ONE memory reading — a second call is \
                 a second syscall, and on the spawn path that is the cost the \
                 gate's own doc argues it does not pay"
            );
        }
        // `memory_status` is the recording wrapper (it hands each reading to
        // the allocation-failure breadcrumb's cache — plan
        // `2026-09-23-resource-guard-floors-are-constants-and-the-runners-own-git-spawns-are-ungated`
        // Phase 0): it must make exactly ONE read, so wrapping added no
        // syscall.
        assert_eq!(
            body_of("fn memory_status()")
                .matches("read_memory_status()")
                .count(),
            1,
            "memory_status must take exactly ONE OS reading"
        );
        // And the probe itself makes exactly one OS call per platform arm.
        let probe = body_of("fn read_memory_status()");
        assert_eq!(
            probe.matches("GlobalMemoryStatusEx(").count(),
            1,
            "the Windows arm must call GlobalMemoryStatusEx once and read all \
             four fields out of the one buffer"
        );
        assert!(
            probe.contains("ullTotalPhys") && probe.contains("ullAvailPhys"),
            "the physical pair must be read out of the buffer we already filled \
             — discarding it is the defect this plan closes"
        );
        // The publisher shares that single reading rather than refreshing
        // sysinfo a second time for the same two numbers.
        let host = collect_host_lane_src();
        assert!(
            host.contains("memory_status()"),
            "the host lane must fill mem_* and commit_* from the shared reading"
        );
    }

    /// The kernel readings' wire names are EXACTLY coord's column names, each
    /// is its own top-level key (flattened, not nested), and a `None` is
    /// omitted rather than sent as `null` or 0. Plan
    /// `2026-10-19-fleet-is-blind-to-kernel-object-leaks-and-os-process-creation-latency`
    /// D2 / Phase 4.
    #[test]
    fn the_kernel_readings_serialize_under_their_column_names_and_none_is_omitted() {
        const KERNEL_KEYS: [&str; 16] = [
            "kernel_paged_bytes",
            "kernel_nonpaged_bytes",
            "kernel_handle_count",
            "kernel_token_objects",
            "kernel_process_objects",
            "os_process_count",
            "os_booted_at",
            "kernel_pool_top_tags",
            "kernel_pool_tags_at",
            "spawn_probe_p50_ms",
            "spawn_probe_max_ms",
            "spawn_probe_count",
            "spawn_probe_timeouts",
            "spawn_probe_errors",
            "spawn_probe_error_code",
            "kernel_source",
        ];

        // Before the os-health thread's first tick: not one kernel key.
        let empty = serde_json::to_value(ResourceSample::empty(Lane::Host, None)).unwrap();
        let obj = empty.as_object().unwrap();
        for k in KERNEL_KEYS {
            assert!(!obj.contains_key(k), "{k} must be omitted when None");
        }
        assert!(
            !obj.contains_key("os_health"),
            "the group must be flattened"
        );

        // The incident snapshot: every key, top-level, with its value.
        let mut s = ResourceSample::empty(Lane::Host, None);
        s.os_health = crate::os_health::OsHealthSampleFields::from_snapshot(Some(
            &crate::os_health::incident_snapshot_for_tests(),
        ));
        let v = serde_json::to_value(&s).unwrap();
        let obj = v.as_object().unwrap();
        for k in KERNEL_KEYS {
            assert!(obj.contains_key(k), "{k} missing from {v}");
        }
        assert_eq!(v["kernel_paged_bytes"], 24_282_075_136_i64);
        assert_eq!(v["kernel_nonpaged_bytes"], 15_075_627_008_i64);
        assert_eq!(v["kernel_handle_count"], 406_585);
        assert_eq!(v["kernel_token_objects"], 4_365_962);
        assert_eq!(v["kernel_process_objects"], 2_930);
        assert_eq!(v["os_process_count"], 1_442);
        assert_eq!(v["os_booted_at"], "2026-10-15T06:12:00Z");
        assert_eq!(
            v["kernel_pool_top_tags"][0],
            serde_json::json!({"tag": "File", "bytes": 9_693_669_888_i64, "outstanding_allocs": 24_238_128})
        );
        assert_eq!(v["kernel_pool_top_tags"][2]["tag"], "D2d ");
        assert_eq!(v["kernel_pool_tags_at"], "2026-10-19T08:20:52Z");
        assert_eq!(v["spawn_probe_p50_ms"], 2_400);
        assert_eq!(v["spawn_probe_max_ms"], 30_000);
        assert_eq!(v["spawn_probe_count"], 10);
        assert_eq!(v["spawn_probe_timeouts"], 1);
        assert_eq!(v["spawn_probe_errors"], 1);
        assert_eq!(v["spawn_probe_error_code"], 1450);
        assert_eq!(
            v["kernel_source"],
            "windows:getperformanceinfo+objecttypes+pooltags+spawn-probe"
        );
        // The pre-existing columns are untouched by the flatten.
        assert_eq!(v["lane"], "host");
        assert_eq!(v["source"], "runner");

        // A measured zero is published; an unmeasured reading is not.
        let mut snap = crate::os_health::incident_snapshot_for_tests();
        snap.kernel_token_objects = None;
        if let Some(p) = snap.spawn_probe.as_mut() {
            p.timeouts = 0;
            p.error_code = None;
        }
        s.os_health = crate::os_health::OsHealthSampleFields::from_snapshot(Some(&snap));
        let v = serde_json::to_value(&s).unwrap();
        assert!(v.get("kernel_token_objects").is_none());
        assert!(v.get("spawn_probe_error_code").is_none());
        assert_eq!(v["spawn_probe_timeouts"], 0);
    }

    /// THE PUBLISH-PATH ARMING TEST (plan
    /// `2026-10-19-fleet-is-blind-to-kernel-object-leaks-and-os-process-creation-latency`
    /// Phase 4). It enters through `collect_host_lane()` — the function
    /// `publish_once` → `collect` runs for every primary's host-lane row — with
    /// the incident snapshot in the PROCESS-GLOBAL `os-health` cell, and
    /// serializes the POST body exactly as `publish_once` builds it. Every
    /// kernel column must arrive as a top-level key of `samples[0]`, with the
    /// incident's values. An empty cell must put none of them on the wire.
    #[test]
    fn the_host_lane_publishes_the_os_health_cell_as_top_level_column_keys() {
        const KERNEL_KEYS: [&str; 16] = [
            "kernel_paged_bytes",
            "kernel_nonpaged_bytes",
            "kernel_handle_count",
            "kernel_token_objects",
            "kernel_process_objects",
            "os_process_count",
            "os_booted_at",
            "kernel_pool_top_tags",
            "kernel_pool_tags_at",
            "spawn_probe_p50_ms",
            "spawn_probe_max_ms",
            "spawn_probe_count",
            "spawn_probe_timeouts",
            "spawn_probe_errors",
            "spawn_probe_error_code",
            "kernel_source",
        ];
        let wire = |host: ResourceSample| {
            serde_json::to_value(ResourceSampleReq {
                device_id: "dev".into(),
                tenant_id: None,
                sampled_at: chrono::Utc::now().to_rfc3339(),
                samples: vec![host],
            })
            .unwrap()
        };

        let mut snap = crate::os_health::incident_snapshot_for_tests();
        // Read just now, so the stale gate passes it through.
        snap.read_at = chrono::Utc::now();
        let v = {
            let _cell = crate::os_health::store_for_tests(Some(snap));
            wire(collect_host_lane())
        };
        let row = v["samples"][0].as_object().expect("one host-lane row");
        assert_eq!(row["lane"], "host");
        for k in KERNEL_KEYS {
            assert!(
                row.contains_key(k),
                "{k} missing from the host-lane row: {v}"
            );
        }
        assert!(
            !row.contains_key("os_health"),
            "the group must be flattened"
        );
        assert_eq!(row["kernel_token_objects"], 4_365_962);
        assert_eq!(row["kernel_process_objects"], 2_930);
        assert_eq!(row["kernel_paged_bytes"], 24_282_075_136_i64);
        assert_eq!(row["kernel_pool_top_tags"][1]["tag"], "Toke");
        assert_eq!(row["spawn_probe_p50_ms"], 2_400);
        assert_eq!(row["spawn_probe_error_code"], 1450);
        assert_eq!(
            row["kernel_source"],
            "windows:getperformanceinfo+objecttypes+pooltags+spawn-probe"
        );

        // An empty cell (before the first tick): no kernel key at all.
        let v = {
            let _cell = crate::os_health::store_for_tests(None);
            wire(collect_host_lane())
        };
        let row = v["samples"][0].as_object().unwrap();
        for k in KERNEL_KEYS {
            assert!(
                !row.contains_key(k),
                "{k} present with an empty os-health cell: {v}"
            );
        }
    }

    /// The workload census is wired into both lanes under coord's exact key,
    /// and an unmeasured census is absent from the wire — never `[]`.
    #[test]
    fn the_workload_census_rides_the_sample_under_coords_key() {
        let empty = ResourceSample::empty(Lane::Wsl, Some("d".to_string()));
        let v = serde_json::to_value(&empty).expect("serializes");
        assert!(
            !v.as_object().expect("object").contains_key("workloads"),
            "no census is NULL in coord, never an empty array"
        );

        let mut s = ResourceSample::empty(Lane::Host, None);
        s.workloads = Some(vec![WorkloadEntry {
            class: workload_census::WorkloadClass::CargoBuild.as_str(),
            cpu_pct: None,
            rss_bytes: Some(1),
            gpu_mem_bytes: None,
            proc_count: Some(1),
            root_count: None,
        }]);
        let v = serde_json::to_value(&s).expect("serializes");
        assert_eq!(v["workloads"][0]["class"], "cargo_build");
        assert!(v["workloads"][0]["cpu_pct"].is_null());

        assert!(
            collect_host_lane_src().contains("workload_census::host_workloads()"),
            "the host lane must take the census"
        );
    }

    /// The census words ride the WSL lane's ONE probe, and its output is split
    /// off before the procfs parsers read the rest.
    #[test]
    fn the_wsl_lane_takes_its_census_on_the_same_fork() {
        const SRC: &str = include_str!("resource_sample.rs");
        let prod = SRC
            .split_once("\n#[cfg(test)]")
            .map(|(a, _)| a)
            .unwrap_or(SRC);
        // The first (cfg(windows)) collector, up to the next cfg-gated item —
        // split, not byte-sliced, so the string_slice ratchet does not grow.
        let (_, after) = prod
            .split_once("async fn collect_wsl_lane()")
            .expect("the WSL lane collector must exist");
        let lane = after.split_once("\n#[cfg(").map_or(after, |(lane, _)| lane);
        // Code only: a comment naming a call must not satisfy a pin on it.
        let body: String = lane
            .lines()
            .filter(|l| !l.trim_start().starts_with("//"))
            .collect::<Vec<_>>()
            .join("\n");
        assert!(body.contains("GUEST_PROBE_WORDS"));
        assert!(body.contains("split_guest_output("));
        assert!(body.contains("guest_workloads("));
        assert!(
            body.contains("limit += workload_census::GUEST_CENSUS_BUDGET"),
            "the probe's bound must grow by the census's in-guest budget, or a slow \
             census times out the memory and saturation readings with it"
        );

        // The procfs parsers read the same lines with the census appended.
        let probe = "MemTotal: 2048 kB\nMemAvailable: 1024 kB\n192146\n0.5 0.4 0.3 2/900 77\n\
             @@qontinui-workload-census@@\n4096\ncpu  1 2 3 4 5 6 7 8 0 0\n\
             1 (init) S 0 1 1 0 -1 0 0 0 0 0 5 5 0 0 20 0 1 0 1 1000 10\n";
        let (procfs, census) = workload_census::split_guest_output(probe);
        let sample = parse_meminfo(procfs, "d".to_string()).expect("lane");
        assert_eq!(sample.mem_total_bytes, Some(2048 * 1024));
        assert!(parse_proc_saturation(procfs).is_some());
        assert!(
            crate::fleet::host_axes::parse_loadavg(procfs).is_some(),
            "the lane's load axes read the same procfs half"
        );
        assert!(
            !procfs.contains("@@qontinui-workload-census@@"),
            "no census line may reach a procfs parser"
        );
        assert!(census.is_some());
        assert!(
            body.contains("parse_loadavg(procfs)"),
            "the load parser must read the procfs half, not the whole probe output"
        );
    }
}

/// The spawn-gate fields (plan
/// `2026-12-03-coord-admission-reads-runner-load-and-the-tenant-in-flight-cap-stops-starving-repair-lanes`
/// Phase 2.1) and the live dispatched-session census (Phase 2.3).
#[cfg(test)]
mod spawn_gate_tests {
    use super::*;
    use crate::coord_drain_state::{snapshot_fixture, CoordDrainState};
    use chrono::TimeZone;

    fn at(secs: i64) -> chrono::DateTime<chrono::Utc> {
        chrono::Utc.timestamp_opt(secs, 0).single().expect("valid")
    }

    #[test]
    fn unknown_publishes_unknown_with_its_cause_and_since() {
        let since = at(1_764_000_000);
        let mut snap = snapshot_fixture(&CoordDrainState::Unknown {
            since,
            cause: "3 consecutive failed drain read(s)".into(),
        });
        snap.deferred_count = 7;
        let f = SpawnGateFields::of(&snap);
        assert_eq!(f.state, "unknown");
        assert_eq!(
            f.cause.as_deref(),
            Some("3 consecutive failed drain read(s)")
        );
        assert_eq!(f.since.as_deref(), Some(since.to_rfc3339().as_str()));
        assert_eq!(f.deferred_autonomous_count, 7);
    }

    #[test]
    fn clear_publishes_clear_with_no_cause() {
        let f = SpawnGateFields::of(&snapshot_fixture(&CoordDrainState::Clear));
        assert_eq!(f.state, "clear");
        assert_eq!(f.cause, None);
        assert_eq!(f.since, None);
        assert_eq!(f.deferred_autonomous_count, 0);
    }

    #[test]
    fn not_enrolled_publishes_not_enrolled() {
        let f = SpawnGateFields::of(&snapshot_fixture(&CoordDrainState::NotEnrolled {
            why: "no coord device id",
        }));
        assert_eq!(f.state, "not_enrolled");
        assert_eq!(f.cause.as_deref(), Some("no coord device id"));
    }

    #[test]
    fn drained_publishes_drained_with_the_operator_reason() {
        let mut snap = snapshot_fixture(&CoordDrainState::Drained {
            until: None,
            reason: Some("rebuild".into()),
        });
        // The fixture computes `autonomous_spawns_allowed` from the state.
        assert!(!snap.autonomous_spawns_allowed);
        let f = SpawnGateFields::of(&snap);
        assert_eq!(f.state, "drained");
        assert_eq!(f.cause.as_deref(), Some("rebuild"));
        // An expired drain the gate already allows is not published as drained.
        snap.autonomous_spawns_allowed = true;
        assert_eq!(SpawnGateFields::of(&snap).state, "clear");
    }

    #[test]
    fn boot_read_pending_is_unknown_never_clear() {
        for state in [
            CoordDrainState::Clear,
            CoordDrainState::Unknown {
                since: at(1_764_000_000),
                cause: "not read yet".into(),
            },
        ] {
            let mut snap = snapshot_fixture(&state);
            snap.boot_read_pending = true;
            let f = SpawnGateFields::of(&snap);
            assert_eq!(f.state, "unknown");
            assert_eq!(f.cause.as_deref(), Some("boot_read_pending"));
        }
    }

    #[test]
    fn a_closing_role_is_role_closed() {
        let mut snap = snapshot_fixture(&CoordDrainState::Clear);
        snap.agent_lane_closed_by_role = true;
        snap.autonomous_spawns_allowed = false;
        snap.dispatch_role = Some("ci_node");
        let f = SpawnGateFields::of(&snap);
        assert_eq!(f.state, "role_closed");
        assert_eq!(f.cause.as_deref(), Some("dispatch_role:ci_node"));
    }

    #[test]
    fn role_closed_since_does_not_advance_as_the_role_is_read_again() {
        let mut snap = snapshot_fixture(&CoordDrainState::Clear);
        snap.agent_lane_closed_by_role = true;
        snap.autonomous_spawns_allowed = false;
        snap.dispatch_role = Some("bench");
        snap.dispatch_role_observed_at = Some(at(1_764_000_000));
        let first = SpawnGateFields::of(&snap);
        // Coord serves the same closing role again, a minute later.
        snap.dispatch_role_observed_at = Some(at(1_764_000_060));
        let second = SpawnGateFields::of(&snap);
        assert_eq!(first.state, "role_closed");
        assert_eq!(second.state, "role_closed");
        assert_eq!(first.since, second.since, "a re-read does not move since");
        assert_eq!(first.since, None);
    }

    #[test]
    fn a_clear_drain_the_gate_still_refuses_is_unknown() {
        // No dispatch role served or persisted: the gate pauses autonomous
        // spawns while the drain itself reads clear.
        let mut snap = snapshot_fixture(&CoordDrainState::Clear);
        snap.autonomous_spawns_allowed = false;
        let f = SpawnGateFields::of(&snap);
        assert_eq!(f.state, "unknown");
        assert_eq!(f.cause.as_deref(), Some("dispatch_role_unknown"));
    }

    #[test]
    fn the_cause_is_bounded_on_a_char_boundary() {
        // 'é' is two bytes: a byte cut at 200 would split one.
        let long: String = "é".repeat(SPAWN_GATE_CAUSE_MAX_CHARS + 50);
        let f = SpawnGateFields::of(&snapshot_fixture(&CoordDrainState::Unknown {
            since: at(0),
            cause: long,
        }));
        let cause = f.cause.expect("a cause");
        assert_eq!(cause.chars().count(), SPAWN_GATE_CAUSE_MAX_CHARS);
        assert!(cause.chars().all(|c| c == 'é'));
        assert_eq!(bound_chars("short", SPAWN_GATE_CAUSE_MAX_CHARS), "short");
        assert_eq!(bound_chars("abc", 0), "");
    }

    #[test]
    fn the_host_lane_carries_the_gate_and_wsl_omits_all_of_it() {
        // `collect_host_lane` resolves settings; hold the isolated ambient so
        // that read never lands in a directory another test owns.
        let _amb = crate::test_env::isolated_ambient();
        let wsl = parse_meminfo("MemTotal: 1024 kB\n", "Ubuntu-24.04".to_string()).expect("parses");
        assert_eq!(wsl.lane, "wsl");
        let wsl_json = serde_json::to_value(&wsl).expect("serializes");
        for key in [
            "spawn_gate_state",
            "spawn_gate_since",
            "spawn_gate_cause",
            "deferred_autonomous_count",
            "live_dispatched_sessions",
        ] {
            assert!(
                wsl_json.get(key).is_none(),
                "the wsl lane must not carry {key}"
            );
        }

        let host = collect_host_lane();
        let state = host
            .spawn_gate_state
            .as_deref()
            .expect("host lane carries the gate");
        assert!(
            ["clear", "drained", "unknown", "role_closed", "not_enrolled"].contains(&state),
            "{state} is outside the published vocabulary"
        );
        assert!(host.deferred_autonomous_count.is_some());
        // No Tauri runtime under `cargo test`: the census is UNKNOWN and the
        // key is omitted, never `{"total": 0}`.
        assert_eq!(host.live_dispatched_sessions, None);
        let host_json = serde_json::to_value(&host).expect("serializes");
        assert!(host_json.get("live_dispatched_sessions").is_none());
        assert_eq!(host_json["spawn_gate_state"], state);
    }
}
