//! Workload class census (plan
//! `2026-10-01-fleet-capacity-page-finds-the-bottleneck-and-the-idle-hardware`,
//! Decision 2 and Phase 2).
//!
//! The resource sample says how much CPU and memory a machine is spending; this
//! says **on what**. Every process on the lane is put into exactly one class of
//! a small, closed, versioned vocabulary ([`WorkloadClass`]), and the sample
//! carries one aggregate per non-empty class — `{class, cpu_pct, rss_bytes,
//! gpu_mem_bytes, proc_count, root_count}`, the shape coord's ingest contract
//! stores in `coord.device_resource_samples.workloads`. That ingest is the
//! coord successor of qontinui-coord#3473 and is not on coord's main yet:
//! until it lands, coord does not store the field.
//!
//! ## What never leaves the host
//!
//! Command lines on this fleet carry tokens — a staged bearer header was once
//! published from a tempfile path — so **argv, environment and cwd are never
//! read by this module at all**, not merely filtered out of the output. The
//! classifier's input is [`ProcView`]: an executable name, the executable names
//! of its ancestors, and (Linux) the systemd unit it runs in. That type has no
//! field an argument could be put into, so "argv leaked into a class" is not a
//! bug this module can have.
//!
//! The guarantee is about what is READ, so it is kept per platform by what
//! each collector calls:
//!
//! * **Linux (host lane and the WSL guest)** reads `/proc/<pid>/stat` (whose
//!   only string is the kernel's `comm`), `/proc/<pid>/cgroup`, `/proc/stat`,
//!   the `/proc` line of `/proc/self/mounts` and the `cpu.stat` of cgroups
//!   named like GitHub Actions runner units — never `cmdline` or `environ`.
//! * **macOS** asks `libproc` for each process's `PROC_PIDTBSDINFO` (pid,
//!   parent, start time and the kernel's executable name) and
//!   `PROC_PIDTASKINFO` (CPU times and resident size) — two fixed-size kernel
//!   structs with no argument in them. It never refreshes a `sysinfo` process
//!   table: `sysinfo` reads every process's `KERN_PROCARGS2` (argv AND
//!   environment) on each refresh whatever refresh kind it is given.
//! * **Windows** uses one `sysinfo` table refreshed with CPU and memory only;
//!   there `sysinfo` takes names from the system process snapshot, and `cmd`,
//!   `environ`, `cwd` and the image path are never loaded.
//! * **Any other host** takes no census: there is no collector this module
//!   trusts to leave argv unread.
//!
//! The only strings that leave the host are the class names below.
//!
//! ## A class is a name
//!
//! A process is classed by names — its executable name, its ancestors', and
//! the unit it runs in — and any process chooses its own name, as any user
//! names its own cgroups: a process named `cargo` counts as a build, and one
//! named `Runner.Worker` (or under one) as a CI job. The census says what the
//! machine's processes are called, not what they are; it is no trust
//! boundary. Two things are not names: a GitHub Actions runner unit is one
//! only as a system unit ([`unit_placement`]), and no text the census reads
//! is ever taken for one of its own markers or headers
//! ([`GUEST_CENSUS_SCRIPT`]).
//!
//! ## UNKNOWN is a value
//!
//! * A CPU share needs two observations. The first tick after start (or after
//!   the census is switched back on) has none, so every entry's `cpu_pct` is
//!   `null` for that tick — never `0`, which would render a saturated box idle.
//! * `gpu_mem_bytes` is `null` unless the caller hands in a per-process VRAM
//!   measurement ([`VramByPid`]); no measurement is UNKNOWN, not zero VRAM.
//!   A measurement that does not cover every process leaves `null` on each
//!   class with a member it does not list, never a `0`. On the host lane the
//!   measurement is `nvidia-smi --query-compute-apps`, so `gpu_mem_bytes` is
//!   the class's COMPUTE VRAM: graphics-only VRAM (a browser, a webview) is
//!   not attributed, and shows only in the sample's per-GPU `gpu` total.
//! * A CPU share over an interval longer than [`MAX_INTERVAL_PERIODS`] of the
//!   sampler's longest ticks ([`max_cpu_interval`]) — ticks skipped for want
//!   of a credential, a failed probe, an unreadable table — is UNKNOWN: such a
//!   tick is a first tick, so a share averaged over the whole gap is never
//!   published as this tick's.
//! * `root_count` is `null` for every class that has no notion of a root.
//! * A census that is switched off, or could not be taken whole, is no census:
//!   the sample publishes no `workloads` at all (coord's ingest stores NULL), never an
//!   empty array, which would read as "measured, and nothing is running".
//!
//! ## A `/proc` that hides processes
//!
//! A `/proc` mounted with `hidepid` hides another user's process from the
//! census in one of two ways, measured on Linux 6.12 in a user + pid
//! namespace with a second uid:
//!
//! * `hidepid=1` (`noaccess`, systemd's `ProtectProc=noaccess`): the pid is
//!   still listed, but reading its `stat` fails with `EPERM` (`Operation not
//!   permitted`) — and a shell glob such as `/proc/[0-9]*/stat` never yields
//!   its path at all (under `dash`, `bash` and `busybox sh` alike).
//! * `hidepid=2` (`invisible`, `ProtectProc=invisible`): the pid is not
//!   listed at all, and a read by path fails with `ENOENT`, which is
//!   indistinguishable from a process that exited. `ptraceable` hides the
//!   same way a process the reader may not trace (not measured).
//!
//! Either way the table would be partial without saying so, so neither lane
//! infers it from the reads: each reads the options of the `proc` mount at
//! `/proc` (`/proc/self/mounts`, [`proc_mount_hidepid`]) and refuses the
//! census — UNKNOWN, logged rate-limited, never every tick — whenever
//! `hidepid` is set. That is conservative: root, or a member of the mount's
//! `gid=` group, sees every process and is refused all the same.
//!
//! ## What a CPU share means
//!
//! `cpu_pct` is the class's share of the **whole lane's** CPU capacity over
//! the tick, 0–100 — the classes of one sample therefore sum to at most 100
//! and compare directly with the sample's own `cpu_busy_permille / 10`.
//!
//! On Linux and macOS a share is a difference of CUMULATIVE CPU time, so
//! nothing a process did inside the tick is lost to sampling: a process seen
//! for the first time started inside the interval, and ALL of its CPU time is
//! counted (a 2-second `rustc` between two 30-second ticks is attributed in
//! full). The one blind spot of per-process accounting — a process that
//! started AND exited between two ticks — is closed for GitHub Actions runner
//! units (Linux) by their cgroup's `cpu.stat` `usage_usec`, which keeps the
//! time of exited children; the unit's class gets the larger of the two
//! figures. A runner unit's surplus is a job's when the unit had a
//! `Runner.Worker` on the previous tick (the job ended inside the interval) or
//! when it exceeds what an idle listener could account for.
//!
//! A machine whose clock of record restarts — the WSL VM rebooting under a
//! running runner — is detected by `/proc/stat`: a `btime` that moved by more
//! than [`BOOT_TIME_TOLERANCE_SECS`] (it is derived from the wall clock, so an
//! NTP step nudges it by a second or so without any reboot) or a jiffy total
//! that went backwards. Every baseline is then dropped and the next tick is a
//! first tick again, never a share computed across two boots.
//!
//! Windows takes `sysinfo`'s per-process rate, which reads zero for a
//! process's first observation, so short-lived processes there go
//! unattributed. The gap between the classes and `cpu_busy_permille / 10` is
//! that unattributed load; `other` is always reported when any process falls
//! into it, so load that IS observed but unexplained is never hidden.
//! `sysinfo` also reads zero — not a measurement — for a process it could not
//! open (its CPU times are left unset), so the census retries that open and
//! reports such a process's CPU as UNKNOWN, making its class's `cpu_pct`
//! `null` exactly as an unreadable macOS process does (below).
//!
//! On macOS a non-root runner may not read another user's task info (root
//! daemons included): such a process is still identified and counted, but its
//! CPU time and resident size are UNKNOWN. A class holding even one such
//! process publishes `cpu_pct: null` and `rss_bytes: null` — never a figure
//! that silently covers only the processes the runner happened to be allowed
//! to read. An unreadable process also leaves no CPU baseline, so it is never
//! later credited its whole lifetime as if it had just started. An unreaped
//! zombie is not unreadable: xnu refuses its task info only because it has no
//! task left, so it counts as `0` resident bytes, and as `0` CPU over any
//! interval it spent wholly dead. The interval it died in is UNKNOWN: the CPU
//! it used between the previous reading and its exit can no longer be read.
//!
//! `rss_bytes` sums resident set sizes, so pages shared between processes of a
//! class (or across classes) are counted once per process. It is a pressure
//! indicator, not an exact partition of physical memory. It is `null` where
//! the class could not be measured whole — a member whose memory is unreadable
//! (macOS, above), or the `claude_session` placeholder below, which is also
//! the one case where `proc_count` is `null`.
//!
//! ## What a count means
//!
//! `proc_count` counts the class's user-space processes (Linux kernel threads
//! are excluded; their CPU time still counts toward `other`). `root_count` is
//! what reconciles a class against a session or job ledger: one per Claude
//! Code process with no Claude Code ancestor (`claude_session`), and one per
//! `Runner.Worker` (`gh_actions_job`).
//!
//! A Claude Code process is recognised by its executable name, `claude`. On
//! Linux the npm install renames itself (Node sets the kernel's `comm` from
//! `process.title`), but on Windows and macOS it stays the system `node`, and
//! nothing short of its argv says it is Claude Code — so those lanes
//! recognise only the native `claude` binary. A Windows or macOS census that
//! saw no native root therefore publishes `claude_session` with a `null`
//! `root_count` and `cpu_pct` (never an absent class, which would read as no
//! session); an npm session's load lands in its parent's class, and the
//! session ledger is the authority on how many run there.

use std::collections::{HashMap, HashSet, VecDeque};
use std::time::{Duration, Instant};

use serde::Serialize;

/// Version of the [`WorkloadClass`] vocabulary. Bump it whenever a class is
/// added, removed or renamed — coord's ingest contract (the coord successor of
/// qontinui-coord#3473) drops classes it does not know, so a consumer
/// comparing two windows needs to know which vocabulary each used.
pub(crate) const WORKLOAD_CLASS_VOCAB_VERSION: u32 = 1;

/// Upper bound on entries in one lane's census — the bound past which coord's
/// ingest contract (the coord successor of qontinui-coord#3473) truncates.
/// Holds by construction (one entry per class); the assertion below
/// turns a vocabulary that outgrows it into a compile error.
pub(crate) const MAX_WORKLOAD_ENTRIES: usize = 16;

const _: () = assert!(WorkloadClass::ALL.len() <= MAX_WORKLOAD_ENTRIES);

/// Kill switch: `QONTINUI_WORKLOAD_CENSUS=0` stops the census on this machine.
const KILL_SWITCH_ENV: &str = "QONTINUI_WORKLOAD_CENSUS";

/// Deepest ancestor chain walked for one process. Real trees are a dozen deep;
/// the bound exists so a `ppid` cycle in a racy snapshot cannot loop forever.
const MAX_CHAIN_DEPTH: usize = 64;

/// How many recent host-census durations the p95 is computed over.
const DURATION_WINDOW: usize = 64;

/// The longest interval a CPU share is computed over, in sample periods
/// ([`crate::fleet::resource_sample::sample_interval_secs`]). A tick that is
/// skipped (no credential, a failed probe, an unreadable table) leaves the
/// previous reading as the baseline, so the next share would be an average
/// over the whole gap, published as if it were this tick's. Past this bound
/// the next tick is a first tick instead: `cpu_pct: null`, UNKNOWN.
const MAX_INTERVAL_PERIODS: u32 = 3;

/// The longest one tick of the sampling loop can take on this host, counting
/// only what the sampler bounds: its longest jittered sleep (the period plus
/// 20 %, [`crate::fleet::resource_sample::jittered_sleep`]) plus its own work
/// ([`crate::fleet::resource_sample::tick_work_bound`]).
fn longest_sampler_tick() -> Duration {
    let period = Duration::from_secs(crate::fleet::resource_sample::sample_interval_secs());
    // Saturating: the period is operator-configurable, and an absurd one must
    // not panic the sampler.
    (period.saturating_mul(6) / 5).saturating_add(crate::fleet::resource_sample::tick_work_bound())
}

/// [`MAX_INTERVAL_PERIODS`] of [`longest_sampler_tick`], so an interval that
/// spans two skipped ticks is still measured — up to what the sampler itself
/// bounds. The loop's other work per tick (the pressure-stop flush, the
/// computer reporter, the CI-capacity refresh and the budget re-publish,
/// [`crate::fleet::spawn_budget_republisher`]) is not counted: this module
/// names no bound for it, so a gap it stretches past this bound is published
/// as a first tick, UNKNOWN — the safe direction, never a share averaged over
/// the gap.
fn max_cpu_interval() -> Duration {
    longest_sampler_tick().saturating_mul(MAX_INTERVAL_PERIODS)
}

/// Whether a baseline read at `prev` is too old to diff a reading taken at
/// `now` against ([`max_cpu_interval`]). PURE.
fn baseline_stale(prev: Instant, now: Instant, max: Duration) -> bool {
    now.saturating_duration_since(prev) > max
}

/// The host census's cost budget: p95 over [`DURATION_WINDOW`] ticks.
const DURATION_BUDGET: Duration = Duration::from_millis(50);

/// Least time between two over-budget warnings while the p95 stays over.
const OVER_BUDGET_WARN_EVERY: Duration = Duration::from_secs(30 * 60);

/// The closed workload vocabulary, version [`WORKLOAD_CLASS_VOCAB_VERSION`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub(crate) enum WorkloadClass {
    /// A Claude Code session and everything it runs that has no class of its
    /// own (shells, node tooling, test runners).
    ClaudeSession,
    /// A GitHub Actions runner that is executing a job, and everything the job
    /// runs — a `cargo` under a job is CI load, not a local build.
    GhActionsJob,
    /// A GitHub Actions runner service with no job: listener overhead only.
    GhActionsRunnerIdle,
    /// `cargo`, `rustc` and everything a build spawns (linkers, build scripts).
    CargoBuild,
    /// The Qontinui runner process and its unclassified children.
    QontinuiRunner,
    /// The dev supervisor.
    Supervisor,
    /// Docker / containerd daemons, shims and container processes.
    Docker,
    /// The WSL VM as the Windows host sees it (`vmmem`, `wsl*.exe`). The `wsl`
    /// lane breaks the same load down from inside; never sum the two.
    WslVm,
    /// Local model servers (llama.cpp, ollama), identified by executable name.
    GpuInference,
    /// Web browsers, including automation-driven headless ones.
    Browser,
    /// Everything else. Always reported when non-empty.
    Other,
}

impl WorkloadClass {
    /// Every class, in the order a census lists them.
    pub(crate) const ALL: [WorkloadClass; 11] = [
        WorkloadClass::ClaudeSession,
        WorkloadClass::GhActionsJob,
        WorkloadClass::GhActionsRunnerIdle,
        WorkloadClass::CargoBuild,
        WorkloadClass::QontinuiRunner,
        WorkloadClass::Supervisor,
        WorkloadClass::Docker,
        WorkloadClass::WslVm,
        WorkloadClass::GpuInference,
        WorkloadClass::Browser,
        WorkloadClass::Other,
    ];

    /// The wire name — the one home of the vocabulary's spelling.
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            WorkloadClass::ClaudeSession => "claude_session",
            WorkloadClass::GhActionsJob => "gh_actions_job",
            WorkloadClass::GhActionsRunnerIdle => "gh_actions_runner_idle",
            WorkloadClass::CargoBuild => "cargo_build",
            WorkloadClass::QontinuiRunner => "qontinui_runner",
            WorkloadClass::Supervisor => "supervisor",
            WorkloadClass::Docker => "docker",
            WorkloadClass::WslVm => "wsl_vm",
            WorkloadClass::GpuInference => "gpu_inference",
            WorkloadClass::Browser => "browser",
            WorkloadClass::Other => "other",
        }
    }

    /// Whether the class has roots to count ([`WorkloadEntry::root_count`]).
    fn has_roots(self) -> bool {
        matches!(
            self,
            WorkloadClass::ClaudeSession | WorkloadClass::GhActionsJob
        )
    }
}

/// One class's aggregate in a sample. Field names are coord's ingest contract
/// (`coord.device_resource_samples.workloads`, the coord successor of
/// qontinui-coord#3473) — do not rename.
#[derive(Debug, Clone, Serialize, PartialEq)]
pub(crate) struct WorkloadEntry {
    pub(crate) class: &'static str,
    /// Share of the lane's total CPU capacity, 0–100. `null` on a tick with no
    /// previous observation to diff against, or when one of the class's
    /// processes had no readable CPU time over the interval.
    pub(crate) cpu_pct: Option<f64>,
    /// Resident set sizes summed over the class. `null` = not measured: the
    /// census could not tell which processes belong to the class, or could
    /// not read the memory of one of them.
    pub(crate) rss_bytes: Option<u64>,
    /// Per-process VRAM summed over the class. `null` = not measured: no
    /// VRAM reading was handed in, or the reading did not cover one of the
    /// class's processes ([`VramByPid::complete`]).
    pub(crate) gpu_mem_bytes: Option<u64>,
    /// User-space processes in the class (kernel threads excluded), readable
    /// or not. `null` only on the `claude_session` placeholder a Windows or
    /// macOS census publishes when it could not count sessions at all.
    pub(crate) proc_count: Option<u32>,
    /// The class's roots — one per Claude Code process with no Claude Code
    /// ancestor (`claude_session`), one per `Runner.Worker` (`gh_actions_job`)
    /// — so the class reconciles against the session and CI-job ledgers.
    /// `null` for every other class: it has no root to count.
    pub(crate) root_count: Option<u32>,
}

/// Whether this machine should take a census this tick: the local kill switch
/// is not set AND the tenant's `workload_census_enabled` control is not `false`.
/// The tenant control is honoured once coord serves it — it arrives with the
/// coord successor of qontinui-coord#3473; until then no answer carries it,
/// which is no opinion, and only the kill switch turns the census off.
pub(crate) fn census_enabled() -> bool {
    !kill_switch_engaged(std::env::var(KILL_SWITCH_ENV).ok().as_deref())
        && crate::mcp::fleet_policy_poller::fleet_workload_census_enabled()
}

/// Exactly `0` (whitespace-trimmed) engages the kill switch; unset or any other
/// value leaves the census on — it ships enabled.
fn kill_switch_engaged(value: Option<&str>) -> bool {
    value.is_some_and(|v| v.trim() == "0")
}

// ---------------------------------------------------------------------------
// Classifier — pure
// ---------------------------------------------------------------------------

/// The classifier's whole input for one process. There is deliberately no
/// field for arguments, environment or working directory.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ProcView<'a> {
    /// Normalized executable name ([`normalize_exe_name`]).
    pub(crate) exe: &'a str,
    /// Normalized executable names of the ancestors, nearest first.
    pub(crate) parent_chain: Vec<&'a str>,
    /// The systemd unit (`*.service` / `*.scope`) the process runs in, Linux
    /// only: a runner unit's cgroup path, any other unit's name
    /// ([`unit_placement`]).
    pub(crate) unit: Option<&'a str>,
    /// Whether the GitHub Actions runner this process belongs to — by unit, or
    /// by its nearest `Runner.Listener` ancestor — currently has a
    /// `Runner.Worker`, i.e. is running a job. Derived from the same process
    /// table by [`census`]; meaningless (and ignored) outside a runner.
    pub(crate) ci_worker_present: bool,
}

const ACTIONS_WORKER: &str = "runner.worker";
const ACTIONS_LISTENER: &str = "runner.listener";
const CLAUDE: &str = "claude";

/// Lowercase, without a trailing `.exe` — so `Runner.Worker.exe` on Windows and
/// `Runner.Worker` on Linux are one name.
pub(crate) fn normalize_exe_name(raw: &str) -> String {
    let lower = raw.trim().to_ascii_lowercase();
    match lower.strip_suffix(".exe") {
        Some(stem) => stem.to_string(),
        None => lower,
    }
}

/// Whether `unit` names a GitHub Actions runner's systemd unit,
/// `actions.runner.<scope>.<name>.service` — by itself, or as the last
/// segment of the cgroup path a runner unit is identified by
/// ([`unit_placement`]).
fn is_actions_runner_unit(unit: &str) -> bool {
    let name = unit.rsplit('/').next().unwrap_or(unit);
    name.starts_with("actions.runner.") && name.ends_with(".service")
}

/// Whether a cgroup path segment is a systemd unit (a service or a scope).
fn is_unit_segment(seg: &str) -> bool {
    seg.ends_with(".service") || seg.ends_with(".scope")
}

/// The GitHub Actions runner unit a cgroup path lies in, as the path to it,
/// when that unit is a SYSTEM unit: the path's first `.service` / `.scope`
/// segment, with nothing but `.slice` segments above it. PURE.
///
/// Any user can make a unit with a runner's name — `systemd-run --user
/// --unit=actions.runner.x.service` makes
/// `/user.slice/user-1000.slice/user@1000.service/app.slice/actions.runner.x.service`
/// (measured, owned by uid 1000) — but only below a unit of its own: a unit's
/// subtree is delegated to whatever it runs (a user's `user@<uid>.service`
/// manager, a container's scope), and only the system manager places a unit
/// directly in a slice. Every runner this was measured against is such a unit
/// (`/ci.slice/ci-runners.slice/actions.runner.….service`, 38 of them, owned
/// by root). Ownership is not the test: a runner unit with `Delegate=yes` and
/// `User=` is handed to that user, and a rootful container's cgroups belong to
/// root.
///
/// So a runner that is NOT a system unit of the lane counts by lineage alone
/// — a process under its `Runner.Listener` — and loses what its unit gives a
/// system-unit runner: the processes reparented out of that lineage (to the
/// unit's init, or a container's), and its `cpu.stat` surplus, the time of
/// children that exited between ticks. That is a runner in a user manager
/// (`systemctl --user`: placed in `user@<uid>.service`), in an nspawn
/// container or under systemd in Docker (placed in the container's unit —
/// for Docker's scope, its reparented processes count as `docker`), or in an
/// LXD container (`/lxc.payload.<name>/…`: no unit at all). On the WSL guest
/// lane the runner's cgroup path has not been measured — the Windows box's
/// guest runner is not reachable from where this was written — so its unit
/// figures rest on that runner being a system unit, as the runner's stock
/// `svc.sh install` makes it (a unit file in `/etc/systemd/system`, placed in
/// `system.slice`).
fn runner_unit_path(path: &str) -> Option<&str> {
    let mut start = 0;
    for seg in path.split('/') {
        let end = start + seg.len();
        if is_unit_segment(seg) {
            return path.get(..end).filter(|_| is_actions_runner_unit(seg));
        }
        if !(seg.is_empty() || seg.ends_with(".slice")) {
            return None;
        }
        start = end + 1;
    }
    None
}

/// The class an executable name identifies on its own, if any.
///
/// Linux reports the kernel's `comm`, truncated to 15 bytes — hence prefixes
/// such as `qontinui-superv` and `containerd-shim`.
fn class_of_exe(exe: &str) -> Option<WorkloadClass> {
    use WorkloadClass::*;
    let class = match exe {
        CLAUDE => ClaudeSession,
        "cargo" | "rustc" | "rustdoc" | "clippy-driver" | "sccache" => CargoBuild,
        e if e.starts_with("cargo-") => CargoBuild,
        "qontinui-runner" => QontinuiRunner,
        e if e.starts_with("qontinui-superv") => Supervisor,
        "dockerd" | "docker" | "rootlesskit" | "slirp4netns" | "vpnkit" => Docker,
        e if e.starts_with("containerd")
            || e.starts_with("com.docker.")
            || e.starts_with("docker-")
            || e.starts_with("docker desktop") =>
        {
            Docker
        }
        "vmmem" | "vmmemwsl" | "wsl" | "wslhost" | "wslservice" | "wslrelay" => WslVm,
        "llama-server" | "llama-swap" | "llama-cli" => GpuInference,
        e if e.starts_with("ollama") => GpuInference,
        "chrome" | "chromium" | "chromium-browser" | "google-chrome" | "google chrome"
        | "headless_shell" | "firefox" | "firefox-bin" | "firefox-esr" | "msedge" | "brave"
        | "brave browser" | "safari" | "opera" | "vivaldi" => Browser,
        e if e.starts_with("chrome_") => Browser,
        _ => return None,
    };
    Some(class)
}

/// The class a systemd unit implies for a process no name in its chain
/// classified — typically a daemon re-parented to `init` inside its service.
fn class_of_unit(unit: &str) -> Option<WorkloadClass> {
    use WorkloadClass::*;
    if unit == "docker.service"
        || unit == "containerd.service"
        || (unit.starts_with("docker-") && unit.ends_with(".scope"))
    {
        return Some(Docker);
    }
    if unit == "qontinui-runner.service" {
        return Some(QontinuiRunner);
    }
    if unit.starts_with("qontinui-supervisor") {
        return Some(Supervisor);
    }
    None
}

/// Classify one process. PURE.
///
/// Precedence, and why:
/// 1. **CI owns everything inside it.** A process in an
///    `actions.runner.*.service` unit, or under a `Runner.Listener` /
///    `Runner.Worker`, is `gh_actions_job` when that runner has a worker and
///    `gh_actions_runner_idle` when it does not — the build a job runs is CI
///    load, which is the question the capacity page asks of it. That includes
///    a container whose `containerd-shim` runs under the job or in its unit
///    (rootless Docker, Podman). A container the system `dockerd` started on a
///    job's behalf has a shim parented to `containerd` and sits in its own
///    `docker-<id>.scope`: nothing short of the Docker API or argv ties it to
///    the job, so it stays `docker`.
/// 2. **A name that identifies itself** (`claude`, `cargo`, `dockerd`, …).
/// 3. **The nearest classified ancestor** — a shell a Claude session runs is
///    that session's load; a linker under `cargo` is the build's.
/// 4. **The systemd unit**, for processes whose chain names nothing.
/// 5. `other`.
pub(crate) fn classify(p: &ProcView<'_>) -> WorkloadClass {
    let lineage = || std::iter::once(p.exe).chain(p.parent_chain.iter().copied());
    let in_runner_unit = p.unit.is_some_and(is_actions_runner_unit);
    let under_worker = lineage().any(|n| n == ACTIONS_WORKER);
    let under_listener = lineage().any(|n| n == ACTIONS_LISTENER);
    if under_worker || ((in_runner_unit || under_listener) && p.ci_worker_present) {
        return WorkloadClass::GhActionsJob;
    }
    if in_runner_unit || under_listener {
        return WorkloadClass::GhActionsRunnerIdle;
    }
    lineage()
        .find_map(class_of_exe)
        .or_else(|| p.unit.and_then(class_of_unit))
        .unwrap_or(WorkloadClass::Other)
}

/// Whether a process is one of its class's roots ([`WorkloadEntry::root_count`]).
fn is_root(class: WorkloadClass, p: &ProcView<'_>) -> bool {
    match class {
        WorkloadClass::ClaudeSession => p.exe == CLAUDE && !p.parent_chain.contains(&CLAUDE),
        WorkloadClass::GhActionsJob => p.exe == ACTIONS_WORKER,
        _ => false,
    }
}

// ---------------------------------------------------------------------------
// Census — pure aggregation over a process table
// ---------------------------------------------------------------------------

/// One row of a process table, as either lane's collector reads it. Same rule
/// as [`ProcView`]: nothing here can hold an argument.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct ProcRecord {
    pub(crate) pid: u32,
    pub(crate) ppid: Option<u32>,
    /// Normalized executable name ([`normalize_exe_name`]).
    pub(crate) name: String,
    pub(crate) unit: Option<String>,
    /// This process's share of the lane's CPU capacity over the tick, 0–100;
    /// `None` when it could not be read. Ignored when the census is told the
    /// tick has no CPU delta.
    pub(crate) cpu_pct: Option<f64>,
    /// `None` when the process's resident size could not be read.
    pub(crate) rss_bytes: Option<u64>,
    /// A Linux kernel thread: its CPU counts, but it is no workload process.
    pub(crate) kernel_thread: bool,
}

/// The most CPU, as a share of the lane, an idle runner unit's exited children
/// are taken to explain. An idle `Runner.Listener` long-polls and spawns
/// almost nothing; a unit surplus above this ran a job that exited inside the
/// interval, even when no `Runner.Worker` was alive at either end of it.
const LISTENER_OVERHEAD_PCT: f64 = 0.5;

/// What runner unit cgroups add to one tick (Linux only; empty elsewhere).
#[derive(Debug, Default)]
pub(crate) struct UnitCpu {
    /// Runner unit → its cgroup's own CPU share over the tick, 0–100.
    pub(crate) share: HashMap<String, f64>,
    /// Runner units that had a `Runner.Worker` on the PREVIOUS tick.
    pub(crate) busy_before: HashSet<String>,
}

/// The runner units that have a `Runner.Worker` in this table.
fn busy_runner_units(records: &[ProcRecord]) -> HashSet<String> {
    records
        .iter()
        .filter(|r| r.name == ACTIONS_WORKER)
        .filter_map(|r| r.unit.clone().filter(|u| is_actions_runner_unit(u)))
        .collect()
}

/// A per-process VRAM reading: the seam through which a GPU sampler hands the
/// host census ([`HostCensus::take`]) what each process holds.
///
/// `complete` says whether the reading covers EVERY process on the lane. When
/// it does, a pid absent from `by_pid` holds no VRAM, and each class sums to a
/// measured figure, `0` included. When it does not (a sampler that could
/// attribute only some allocations, or read only some devices), an absent pid
/// is UNKNOWN: a class with such a member publishes `gpu_mem_bytes: null`,
/// never a `0` that reads as "measured, and none".
///
/// **`gpu_mem_bytes` is COMPUTE VRAM.** The host lane builds this from
/// `gpu_sample::per_process::measure_vram_by_pid` (`nvidia-smi
/// --query-compute-apps`), which lists every process holding a COMPUTE
/// context and no process holding VRAM only through a graphics context (a
/// browser, a webview, a VM's display). So that reading is `complete` for
/// compute VRAM, and a class's figure is its members' compute VRAM: a
/// `0` means "no compute context", not "no VRAM at all". The per-GPU total,
/// graphics included, is the sample's `gpu[].mem_used_bytes`.
///
/// A driver that does not attribute `used_memory` (measured on a Windows
/// WDDM host: `[N/A]` on every row) yields no reading at all, so such a host
/// publishes `gpu_mem_bytes: null` on every class whenever a compute process
/// runs — a standing UNKNOWN, never a wrong `0`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct VramByPid {
    /// pid -> VRAM bytes the process holds.
    pub(crate) by_pid: HashMap<u32, u64>,
    /// Whether a pid absent from `by_pid` is known to hold none.
    pub(crate) complete: bool,
}

/// One class's running totals. A member whose CPU, memory or VRAM could not be
/// read makes that figure UNKNOWN for the whole class: a sum over the readable
/// members only would publish a partial figure as if it were the class's.
#[derive(Debug, Default)]
struct ClassTotal {
    cpu: f64,
    cpu_unknown: bool,
    rss: u64,
    rss_unknown: bool,
    vram: u64,
    vram_unknown: bool,
    procs: u32,
    roots: u32,
}

impl ClassTotal {
    /// Add one member's CPU share and resident size; `None` is unreadable.
    fn add(&mut self, cpu_pct: Option<f64>, rss_bytes: Option<u64>) {
        match cpu_pct {
            Some(c) => self.cpu += c,
            None => self.cpu_unknown = true,
        }
        match rss_bytes {
            Some(r) => self.rss = self.rss.saturating_add(r),
            None => self.rss_unknown = true,
        }
    }

    /// The class's share, rounded to hundredths — `None` on a tick with no CPU
    /// delta, or when any member's CPU was unreadable.
    fn cpu_pct(&self, cpu_known: bool) -> Option<f64> {
        (cpu_known && !self.cpu_unknown)
            .then(|| (self.cpu.clamp(0.0, 100.0) * 100.0).round() / 100.0)
    }

    /// The class's resident total — `None` when any member's was unreadable.
    fn rss_bytes(&self) -> Option<u64> {
        (!self.rss_unknown).then_some(self.rss)
    }

    /// Add one member's VRAM from a reading: what it lists for the pid, `0`
    /// when a complete reading does not list it, UNKNOWN when a partial one
    /// does not.
    fn add_vram(&mut self, vram: &VramByPid, pid: u32) {
        match vram.by_pid.get(&pid) {
            Some(bytes) => self.vram = self.vram.saturating_add(*bytes),
            None if vram.complete => {}
            None => self.vram_unknown = true,
        }
    }

    /// The class's VRAM total — `None` without a reading, or when the reading
    /// did not cover one of the class's members.
    fn gpu_mem_bytes(&self, vram: Option<&VramByPid>) -> Option<u64> {
        vram.and_then(|_| (!self.vram_unknown).then_some(self.vram))
    }
}

/// Aggregate a process table into one entry per non-empty class. PURE.
///
/// `cpu_known = false` publishes `cpu_pct: null` on every entry (first tick).
/// A class with a member whose CPU (memory) is unreadable publishes
/// `cpu_pct` (`rss_bytes`) `null` — see [`ClassTotal`].
/// `vram` is a per-process VRAM reading, or `None` when none was taken — then
/// every entry's `gpu_mem_bytes` is `null`; a partial reading nulls each class
/// with a member it does not list — see [`VramByPid`].
/// `unit_cpu` carries each runner unit cgroup's own share over the tick (it
/// includes children that exited inside the tick) — see [`UnitCpu`].
/// A unit whose live processes all fall in one class raises that class by
/// whatever the unit's figure exceeds its processes' sum; a unit whose
/// processes span classes, or one of whose processes has no readable CPU, is
/// ignored, since its surplus cannot be placed or measured.
pub(crate) fn census(
    records: &[ProcRecord],
    cpu_known: bool,
    vram: Option<&VramByPid>,
    unit_cpu: &UnitCpu,
) -> Vec<WorkloadEntry> {
    let by_pid: HashMap<u32, &ProcRecord> = records.iter().map(|r| (r.pid, r)).collect();

    // Which runners have a job: by unit, and by listener (the worker is the
    // listener's child), so both the Linux cgroup path and the name-only path
    // (Windows, macOS, a runner started by hand) agree.
    let busy_units = busy_runner_units(records);
    let mut busy_listeners: HashSet<u32> = HashSet::new();
    for r in records.iter().filter(|r| r.name == ACTIONS_WORKER) {
        if let Some(parent) = r.ppid.and_then(|pp| by_pid.get(&pp)) {
            if parent.name == ACTIONS_LISTENER {
                busy_listeners.insert(parent.pid);
            }
        }
    }

    let mut acc: HashMap<WorkloadClass, ClassTotal> = HashMap::new();
    /// A unit's live processes: their CPU sum, and their one class — `None`
    /// once two classes, or a process with unreadable CPU, have been seen.
    struct UnitAcc {
        cpu: f64,
        class: Option<WorkloadClass>,
    }
    let mut units: HashMap<&str, UnitAcc> = HashMap::new();

    for r in records {
        let mut chain: Vec<&str> = Vec::new();
        let mut listener: Option<u32> = (r.name == ACTIONS_LISTENER).then_some(r.pid);
        let mut seen: HashSet<u32> = HashSet::from([r.pid]);
        let mut cursor = r.ppid;
        while let Some(pp) = cursor {
            if chain.len() >= MAX_CHAIN_DEPTH || !seen.insert(pp) {
                break;
            }
            let Some(parent) = by_pid.get(&pp) else {
                break;
            };
            if listener.is_none() && parent.name == ACTIONS_LISTENER {
                listener = Some(parent.pid);
            }
            chain.push(parent.name.as_str());
            cursor = parent.ppid;
        }
        let unit = r.unit.as_deref();
        let view = ProcView {
            exe: r.name.as_str(),
            parent_chain: chain,
            unit,
            ci_worker_present: unit.is_some_and(|u| busy_units.contains(u))
                || listener.is_some_and(|l| busy_listeners.contains(&l)),
        };
        let class = classify(&view);
        let a = acc.entry(class).or_default();
        a.add(r.cpu_pct, r.rss_bytes);
        if !r.kernel_thread {
            a.procs = a.procs.saturating_add(1);
        }
        if is_root(class, &view) {
            a.roots = a.roots.saturating_add(1);
        }
        if let Some(v) = vram {
            a.add_vram(v, r.pid);
        }
        if let Some(u) = unit.filter(|u| unit_cpu.share.contains_key(*u)) {
            let ua = units.entry(u).or_insert(UnitAcc {
                cpu: 0.0,
                class: Some(class),
            });
            ua.cpu += r.cpu_pct.unwrap_or(0.0);
            if ua.class != Some(class) || r.cpu_pct.is_none() {
                ua.class = None;
            }
        }
    }

    for (unit, ua) in &units {
        let (Some(class), Some(share)) = (ua.class, unit_cpu.share.get(*unit)) else {
            continue;
        };
        let surplus = (share - ua.cpu).max(0.0);
        if surplus <= 0.0 {
            continue;
        }
        // The live processes say "idle" at the END of the interval; a worker
        // that ran on the previous tick, or more CPU than a listener spends,
        // says a job ran inside it and exited before this reading.
        let class = if class == WorkloadClass::GhActionsRunnerIdle
            && (unit_cpu.busy_before.contains(*unit) || surplus > LISTENER_OVERHEAD_PCT)
        {
            WorkloadClass::GhActionsJob
        } else {
            class
        };
        acc.entry(class).or_default().cpu += surplus;
    }

    WorkloadClass::ALL
        .iter()
        .filter_map(|class| {
            let a = acc.get(class)?;
            Some(WorkloadEntry {
                class: class.as_str(),
                cpu_pct: a.cpu_pct(cpu_known),
                rss_bytes: a.rss_bytes(),
                gpu_mem_bytes: a.gpu_mem_bytes(vram),
                proc_count: Some(a.procs),
                root_count: class.has_roots().then_some(a.roots),
            })
        })
        .collect()
}

/// Where a `/proc/<pid>/cgroup` body places a process, from the unified (v2)
/// hierarchy's path or else the v1 `name=systemd` one: the unit, plus — v2
/// only — that unit's cgroup path (the prefix of the process's path ending at
/// the unit), where its `cpu.stat` lives. `None` when no unit places it.
///
/// A process anywhere inside a GitHub Actions runner unit is placed in THAT
/// unit, and the unit is identified by its cgroup path rather than its name
/// ([`runner_unit_path`]): CI owns everything inside it, and a path is what
/// no other unit can share. Any other process is placed in the innermost
/// `*.service` / `*.scope` segment of its path that does not borrow a runner's
/// name — a runner-named cgroup anywhere but a system unit is someone's own
/// unit, not a runner, and lends the process nothing.
///
/// Each line is `<id>:<controllers>:<path>`, and a hierarchy is chosen by its
/// fields — id `0` with no controllers, or the controllers `name=systemd` —
/// never by text inside a line: a path is any user's to shape inside its own
/// subtree, and may hold `:name=systemd:` itself ([`GUEST_CENSUS_SCRIPT`]).
pub(crate) fn unit_placement(text: &str) -> Option<(String, Option<String>)> {
    let hierarchy = |id: Option<&str>, controllers: &str| {
        text.lines().find_map(|l| {
            let mut f = l.splitn(3, ':');
            let (i, c, path) = (f.next()?, f.next()?, f.next()?);
            (id.is_none_or(|id| id == i) && c == controllers).then_some(path)
        })
    };
    let (path, v2) = match hierarchy(Some("0"), "") {
        Some(p) => (p, true),
        None => (hierarchy(None, "name=systemd")?, false),
    };
    let path = path.trim();
    if let Some(runner) = runner_unit_path(path) {
        return Some((runner.to_string(), v2.then(|| runner.to_string())));
    }
    let segs: Vec<&str> = path.split('/').collect();
    let idx = segs
        .iter()
        .rposition(|seg| is_unit_segment(seg) && !is_actions_runner_unit(seg))?;
    let unit = segs.get(idx)?.to_string();
    let unit_path = v2.then(|| segs.get(..=idx).map(|s| s.join("/"))).flatten();
    Some((unit, unit_path))
}

/// The systemd unit a `/proc/<pid>/cgroup` body places a process in
/// ([`unit_placement`] without the path): a runner unit's cgroup path, any
/// other unit's name.
pub(crate) fn unit_from_cgroup(text: &str) -> Option<String> {
    unit_placement(text).map(|(unit, _)| unit)
}

/// `usage_usec` from a cgroup v2 `cpu.stat` body.
fn parse_usage_usec(text: &str) -> Option<u64> {
    text.lines()
        .find_map(|l| l.strip_prefix("usage_usec "))
        .and_then(|v| v.trim().parse().ok())
}

// ---------------------------------------------------------------------------
// Cumulative CPU-time accounting — the Linux and macOS host lanes and the WSL guest
// ---------------------------------------------------------------------------

/// `PF_KTHREAD` in `/proc/<pid>/stat`'s `flags` field.
const PF_KTHREAD: u64 = 0x0020_0000;

/// One process as `/proc/<pid>/stat` describes it (macOS fills the same
/// fields from `libproc`).
#[derive(Debug, Clone, PartialEq, Eq)]
struct ProcStat {
    pid: u32,
    ppid: u32,
    /// The kernel's executable name — never argv.
    comm: String,
    /// With `pid`, what tells a reused pid from the process before it. `None`
    /// when the process could be identified but not dated (macOS, another
    /// user's process): it then has no CPU accounting at all, since nothing
    /// tells its next reading from a reused pid's.
    start_time: Option<u64>,
    /// User + system CPU time, cumulative over the process's life (its own
    /// threads; not its reaped children): jiffies on Linux, microseconds on
    /// macOS. `None` when unreadable.
    cpu_ticks: Option<u64>,
    /// `None` when unreadable.
    rss_pages: Option<u64>,
    kernel_thread: bool,
    /// An unreaped zombie (macOS `SZOMB`): it has no task left, so its CPU
    /// time can be neither read nor added to — `0` over an interval it was
    /// already a zombie at the start of, UNKNOWN over the one it died in.
    /// Always `false` on Linux, where a zombie's `stat` still carries its CPU
    /// time.
    zombie: bool,
}

/// Parse one `/proc/<pid>/stat` line. `comm` may contain spaces and
/// parentheses, so it is the text between the FIRST `(` and the LAST `)`.
fn parse_proc_stat(line: &str) -> Option<ProcStat> {
    let (pid, rest) = line.split_once(" (")?;
    let (comm, fields) = rest.rsplit_once(") ")?;
    let f: Vec<&str> = fields.split_whitespace().collect();
    // proc(5) field numbers minus 3: state is field 3, ppid 4, flags 9,
    // utime 14, stime 15, starttime 22, rss 24.
    let num = |i: usize| f.get(i).and_then(|v| v.parse::<u64>().ok());
    Some(ProcStat {
        pid: pid.trim().parse().ok()?,
        ppid: u32::try_from(num(1)?).ok()?,
        comm: comm.to_string(),
        cpu_ticks: Some(num(11)?.saturating_add(num(12)?)),
        start_time: Some(num(19)?),
        rss_pages: Some(num(21)?),
        kernel_thread: num(6).is_some_and(|flags| flags & PF_KTHREAD != 0),
        zombie: false,
    })
}

/// `ESRCH` (`asm-generic/errno-base.h`): what reading `/proc/<pid>/stat`
/// returns when the process exits between the open and the read.
const ESRCH: i32 = 3;

/// The `hidepid` mode of the `proc` mount at `/proc`, from mount-table lines
/// (`/proc/self/mounts`' format: device, mount point, type, options): `Ok(None)`
/// when it hides no process (no `hidepid`, or `0` / `off`), `Ok(Some(mode))`
/// when it hides other users' processes, `Err` when no line is that mount — the
/// census then cannot know what it would miss. Mounts stacked on `/proc` list
/// in mount order and the last is the one a read sees. Lines of any other
/// shape are ignored, so `lines` must hold nothing a process wrote: the guest
/// passes its section's header, never the process table, where a `comm`
/// holding a newline can spell a mount line ([`GUEST_CENSUS_SCRIPT`]). PURE.
fn proc_mount_hidepid(lines: &str) -> Result<Option<&str>, &'static str> {
    let options = lines
        .lines()
        .rev()
        .find_map(|l| {
            let mut fields = l.split_whitespace();
            let (_, point, kind, options) = (
                fields.next()?,
                fields.next()?,
                fields.next()?,
                fields.next()?,
            );
            (point == "/proc" && kind == "proc").then_some(options)
        })
        .ok_or("no proc mount at /proc in the mount table")?;
    Ok(options
        .split(',')
        .find_map(|o| o.strip_prefix("hidepid="))
        .filter(|mode| !matches!(*mode, "0" | "off")))
}

/// A census refusal for a `/proc` that hides processes (the module docs, "A
/// `/proc` that hides processes"), or `Ok` when it hides none.
fn refuse_hidden_processes(lines: &str) -> Result<(), String> {
    match proc_mount_hidepid(lines)? {
        None => Ok(()),
        Some(mode) => Err(format!(
            "/proc is mounted hidepid={mode}, which hides other users' processes from the census"
        )),
    }
}

/// What one `/proc/<pid>/stat` read makes of its process. PURE.
///
/// `Ok(Some(line))` is the line, decoded lossily: `comm` is the kernel's bytes,
/// not necessarily UTF-8, and a strict decode would drop that process from
/// every tick. `Ok(None)` is a process that exited between the listing and
/// the read (`NotFound`, `ESRCH`). `Err` is any other failure — `EPERM` or
/// `EACCES`, `EMFILE` or `EIO`, say. Dropping that process would make it
/// "first seen" on the next tick, crediting its whole lifetime's CPU to one
/// interval, so the caller gives up the whole tick instead.
///
/// What `hidepid` does to this read: the module docs, "A `/proc` that hides
/// processes".
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
fn proc_stat_line(read: std::io::Result<Vec<u8>>) -> std::io::Result<Option<String>> {
    match read {
        Ok(bytes) => Ok(Some(String::from_utf8_lossy(&bytes).into_owned())),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound || e.raw_os_error() == Some(ESRCH) => {
            Ok(None)
        }
        Err(e) => Err(e),
    }
}

/// Every process of one `/proc` listing, from its `(pid, stat read)` pairs, in
/// order. `Err` names the first read that failed for a reason other than the
/// process's exit ([`proc_stat_line`]): the table is then partial, and a
/// partial table is no census, as on macOS. A line that does not parse is
/// skipped. PURE.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
fn proc_stats_whole(
    reads: impl IntoIterator<Item = (u32, std::io::Result<Vec<u8>>)>,
) -> Result<Vec<ProcStat>, String> {
    let mut stats = Vec::new();
    for (pid, read) in reads {
        match proc_stat_line(read) {
            Ok(Some(line)) => stats.extend(parse_proc_stat(line.trim_end())),
            Ok(None) => {}
            Err(e) => {
                return Err(format!(
                    "reading /proc/{pid}/stat failed: {:?} ({e})",
                    e.kind()
                ))
            }
        }
    }
    Ok(stats)
}

/// Least time between two census refusal warnings while refusals last (the
/// over-budget warning's cadence, [`OVER_BUDGET_WARN_EVERY`]).
const REFUSAL_WARN_EVERY: Duration = OVER_BUDGET_WARN_EVERY;

/// What a census tick asks of the log ([`RefusalWarning`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[must_use]
enum RefusalLog {
    /// Nothing to say.
    Quiet,
    /// Warn that the census refused this tick, and why.
    Warn,
    /// Say once that the census reads the process table again — and, when
    /// `quiet` is not zero, that a refusal within `quiet` of now is not
    /// logged ([`recovery_note`]).
    Recovered { quiet: Duration },
}

/// What a recovery line adds about the refusals it will not report: those
/// within `quiet` of it (the rest of the warning's interval) are not logged,
/// so a recovery is never the log's last word on a census that refuses again
/// unless it says so. Empty when nothing is withheld.
fn recovery_note(quiet: Duration) -> String {
    if quiet.is_zero() {
        return String::new();
    }
    format!(
        "; a refusal in the next {} min is not logged",
        quiet.as_secs().div_ceil(60).max(1)
    )
}

/// When a census refusal is worth a log line, on the host lane and the WSL
/// guest alike: a tick that could not read the process table whole publishes
/// no census, and under a `/proc` mounted with `hidepid` (the module docs, "A
/// `/proc` that hides processes") that is EVERY tick. So a refusal warns only
/// when no refusal has warned in the last [`REFUSAL_WARN_EVERY`], and a whole
/// read says the census reads again only when a refusal warned since the last
/// whole read. The interval is kept across whole reads, so refusals that come
/// and go — a read killed on some ticks of a loaded guest — log at most one
/// warning and one recovery per interval, as a lasting refusal does. Never
/// every tick. A refusal inside the interval after a recovery is therefore
/// not logged, and the recovery line says so, naming how long
/// ([`RefusalLog::Recovered`]): what the log last says is never a recovery
/// that a later refusal silently contradicts.
#[derive(Debug, Default)]
struct RefusalWarning {
    /// When a refusal last warned; never cleared, so the interval outlives a
    /// whole read.
    last_warned: Option<std::time::Instant>,
    /// Whether a refusal has warned since the last whole read.
    warned_since_whole: bool,
}

impl RefusalWarning {
    /// A tick refused at `now`: [`RefusalLog::Warn`] or [`RefusalLog::Quiet`].
    fn refused(&mut self, now: std::time::Instant) -> RefusalLog {
        let due = self
            .last_warned
            .is_none_or(|t| now.saturating_duration_since(t) >= REFUSAL_WARN_EVERY);
        if !due {
            return RefusalLog::Quiet;
        }
        self.last_warned = Some(now);
        self.warned_since_whole = true;
        RefusalLog::Warn
    }

    /// A tick read whole at `now`: [`RefusalLog::Recovered`] when a refusal
    /// warned since the last whole read — carrying how long from `now` a
    /// refusal would not warn — else [`RefusalLog::Quiet`].
    fn read_whole(&mut self, now: std::time::Instant) -> RefusalLog {
        if !std::mem::take(&mut self.warned_since_whole) {
            return RefusalLog::Quiet;
        }
        let quiet = self.last_warned.map_or(Duration::ZERO, |t| {
            REFUSAL_WARN_EVERY.saturating_sub(now.saturating_duration_since(t))
        });
        RefusalLog::Recovered { quiet }
    }
}

/// xnu's `p_stat` for a zombie (`bsd/sys/proc.h`, `#define SZOMB 5`). Spelled
/// here rather than taken from `libc` so [`macos_task_reading`] is testable
/// off macOS; `macos_proc_stat` pins it to `libc::SZOMB` at compile time.
const SZOMB: u32 = 5;

/// What a macOS process's `PROC_PIDTASKINFO` reading makes of its CPU time
/// and resident size, as `(cpu_ticks, rss_bytes, zombie)`. PURE.
///
/// `status` is the process's `p_stat` (both BSD flavors carry it); `task` is
/// `(cumulative CPU microseconds, resident bytes)` when the task flavor
/// answered. xnu answers the BSD flavors for an unreaped zombie but refuses
/// its task flavor — it has no task left — so a zombie is NOT unreadable: it
/// holds no memory and accrues no CPU. Treating it as unreadable would null
/// its whole class's figures every tick until its parent reaps it.
fn macos_task_reading(status: u32, task: Option<(u64, u64)>) -> (Option<u64>, Option<u64>, bool) {
    if status == SZOMB {
        return (None, Some(0), true);
    }
    match task {
        Some((cpu_us, rss)) => (Some(cpu_us), Some(rss), false),
        // Another user's process: UNKNOWN, never zero.
        None => (None, None, false),
    }
}

/// Total jiffies across all CPUs from `/proc/stat`'s aggregate `cpu` line
/// (user through steal; guest time is already inside user).
fn parse_total_jiffies(line: &str) -> Option<u64> {
    let rest = line.strip_prefix("cpu ")?;
    let v: Vec<u64> = rest
        .split_whitespace()
        .take(8)
        .map(|x| x.parse().ok())
        .collect::<Option<_>>()?;
    (v.len() == 8).then(|| v.iter().sum())
}

/// `btime` (boot time, seconds since the epoch) from a `/proc/stat` line.
fn parse_btime(line: &str) -> Option<u64> {
    line.trim().strip_prefix("btime ")?.trim().parse().ok()
}

/// How far `btime` may move between two readings of one boot. The kernel
/// derives it from the wall clock minus uptime, so a clock step (NTP, a
/// resumed VM resyncing) shifts it by a second or so with no reboot; a reboot
/// moves it by the whole uptime the previous boot had.
const BOOT_TIME_TOLERANCE_SECS: u64 = 5;

/// Whether the counters restarted between two readings: a `btime` that
/// appeared, vanished or moved by more than [`BOOT_TIME_TOLERANCE_SECS`], or a
/// jiffy total that went backwards (a reboot soon after the previous boot
/// moves `btime` little, but always restarts the total). PURE.
fn counters_restarted(
    prev_boot: Option<u64>,
    prev_total: u64,
    boot: Option<u64>,
    total: u64,
) -> bool {
    let boot_moved = match (prev_boot, boot) {
        (Some(a), Some(b)) => a.abs_diff(b) > BOOT_TIME_TOLERANCE_SECS,
        (None, None) => false,
        _ => true,
    };
    boot_moved || total < prev_total
}

/// One reading of a lane's process table in cumulative CPU time: procfs on
/// Linux and in the WSL guest, `libproc` on macOS.
#[derive(Debug, Clone)]
struct CpuTimeTick {
    /// When the reading was taken. A baseline older than
    /// [`max_cpu_interval`] is not diffed against — see
    /// [`MAX_INTERVAL_PERIODS`].
    read_at: Instant,
    /// Bytes per unit of [`ProcStat::rss_pages`].
    page_size: u64,
    /// `USER_HZ`, which converts a cgroup's microseconds into jiffies. `None`
    /// (unreadable) forgoes the unit-cgroup figures, never the census.
    clk_tck: Option<u64>,
    /// The machine's boot time. A change beyond [`BOOT_TIME_TOLERANCE_SECS`]
    /// between two readings means the counters restarted under us (the WSL VM
    /// rebooted), so no baseline carries over — see [`counters_restarted`].
    boot_time: Option<u64>,
    /// The lane's whole CPU capacity so far, in the unit of
    /// [`ProcStat::cpu_ticks`] — jiffies across all CPUs on Linux.
    total_jiffies: u64,
    stats: Vec<ProcStat>,
    /// pid → systemd unit ([`unit_placement`]).
    units: HashMap<u32, String>,
    /// GitHub Actions runner unit (its cgroup path, [`unit_placement`]) → its
    /// cgroup's cumulative `usage_usec`.
    unit_usage_usec: HashMap<String, u64>,
}

/// The previous reading a tick is diffed against.
#[derive(Debug)]
struct PrevTick {
    /// When it was read ([`CpuTimeTick::read_at`]).
    read_at: Instant,
    boot_time: Option<u64>,
    total_jiffies: u64,
    /// `(pid, start time)` → cumulative CPU ticks, `None` for a process whose
    /// CPU time was unreadable: it was alive, so it is NOT new next tick, and
    /// it has no baseline to diff against.
    ticks: HashMap<(u32, u64), Option<u64>>,
    /// Pids of processes identified but not dated ([`ProcStat::start_time`]
    /// `None`). A dated process under one of them next tick may be that same
    /// process, so it is not taken as new.
    undated: HashSet<u32>,
    /// `(pid, start time)` of the processes that were already zombies in that
    /// reading — the only ones whose next interval is known to be `0`.
    zombies: HashSet<(u32, Option<u64>)>,
    unit_usage_usec: HashMap<String, u64>,
    /// Runner units that had a `Runner.Worker` in that reading.
    busy_units: HashSet<String>,
}

/// One process's CPU ticks over the interval since `prev`. PURE.
///
/// A process absent from the previous reading started inside the interval, so
/// ALL of its CPU time belongs to it. `None` — UNKNOWN, never zero and never a
/// lifetime — when its CPU time is unreadable now, it has no start time to key
/// a baseline by, or it was alive last time without a readable baseline.
///
/// A zombie's CPU time is unreadable, so it is `0` only over an interval it
/// spent wholly dead — it was already a zombie in the previous reading. Any
/// other zombie died inside the interval (or is first seen in it), and what it
/// used between the interval's start and its exit is lost: UNKNOWN, never a
/// measured `0` that understates its class. An undated zombie is matched by
/// pid alone; a zombie holds its pid until reaped.
fn interval_cpu_ticks(prev: &PrevTick, s: &ProcStat) -> Option<u64> {
    if s.zombie {
        return prev.zombies.contains(&(s.pid, s.start_time)).then_some(0);
    }
    let now = s.cpu_ticks?;
    let start = s.start_time?;
    match prev.ticks.get(&(s.pid, start)) {
        Some(before) => before.map(|b| now.saturating_sub(b)),
        None if prev.undated.contains(&s.pid) => None,
        None => Some(now),
    }
}

/// The baseline a dated process leaves for the next tick: its cumulative CPU
/// time, or `None` (alive, no baseline) when that is unreadable. A zombie's CPU
/// time is unreadable but frozen, so it carries forward the baseline it had —
/// and none when it had none, so a later reading of that key is UNKNOWN rather
/// than a whole lifetime poured into one interval. PURE.
fn next_baseline(prev: Option<&PrevTick>, key: (u32, u64), s: &ProcStat) -> Option<u64> {
    if s.zombie {
        prev.and_then(|p| p.ticks.get(&key).copied().flatten())
    } else {
        s.cpu_ticks
    }
}

/// Cumulative-time accounting over successive [`CpuTimeTick`]s.
#[derive(Debug, Default)]
struct CpuTimeCensus {
    prev: Option<PrevTick>,
}

impl CpuTimeCensus {
    /// Aggregate one reading. `None` when it holds no process — the lane then
    /// publishes no census, never a fabricated one.
    fn take(&mut self, tick: CpuTimeTick, vram: Option<&VramByPid>) -> Option<Vec<WorkloadEntry>> {
        if tick.stats.is_empty() {
            return None;
        }
        // A different boot is a different machine as far as every counter is
        // concerned: pids, start times, cgroup usage and the jiffy total all
        // restarted, and a restarted total can exceed the old one. A baseline
        // left over from ticks that were skipped is dropped too: a share over
        // that gap would be an average, not this tick's.
        let max_interval = max_cpu_interval();
        if self.prev.as_ref().is_some_and(|prev| {
            counters_restarted(
                prev.boot_time,
                prev.total_jiffies,
                tick.boot_time,
                tick.total_jiffies,
            ) || baseline_stale(prev.read_at, tick.read_at, max_interval)
        }) {
            self.prev = None;
        }
        // The interval in jiffies of the whole lane, and the reading it starts at.
        let interval = self.prev.as_ref().and_then(|prev| {
            let span = tick
                .total_jiffies
                .checked_sub(prev.total_jiffies)
                .filter(|s| *s > 0)?;
            Some((span as f64, prev))
        });
        let cpu_known = interval.is_some();
        let records: Vec<ProcRecord> = tick
            .stats
            .iter()
            .map(|s| ProcRecord {
                pid: s.pid,
                ppid: (s.ppid != 0).then_some(s.ppid),
                name: normalize_exe_name(&s.comm),
                unit: tick.units.get(&s.pid).cloned(),
                // Without an interval the census ignores CPU altogether.
                cpu_pct: match interval {
                    Some((span, prev)) => {
                        interval_cpu_ticks(prev, s).map(|t| t as f64 / span * 100.0)
                    }
                    None => Some(0.0),
                },
                rss_bytes: s.rss_pages.map(|p| p.saturating_mul(tick.page_size)),
                kernel_thread: s.kernel_thread,
            })
            .collect();
        // A unit first seen this tick has no baseline: its counter spans its
        // whole life, so it is left out rather than poured into one interval.
        let unit_cpu = match (interval, tick.clk_tck) {
            (Some((span, prev)), Some(hz)) => UnitCpu {
                share: tick
                    .unit_usage_usec
                    .iter()
                    .filter_map(|(unit, usage)| {
                        let delta = usage.checked_sub(*prev.unit_usage_usec.get(unit)?)?;
                        let jiffies = delta as f64 * hz as f64 / 1_000_000.0;
                        Some((unit.clone(), jiffies / span * 100.0))
                    })
                    .collect(),
                busy_before: prev.busy_units.clone(),
            },
            _ => UnitCpu::default(),
        };
        let busy_units = busy_runner_units(&records);
        // An unreadable CPU time is kept as `None`, never as a baseline.
        let ticks = tick
            .stats
            .iter()
            .filter_map(|s| {
                let key = (s.pid, s.start_time?);
                Some((key, next_baseline(self.prev.as_ref(), key, s)))
            })
            .collect();
        self.prev = Some(PrevTick {
            read_at: tick.read_at,
            boot_time: tick.boot_time,
            total_jiffies: tick.total_jiffies,
            ticks,
            undated: tick
                .stats
                .iter()
                .filter(|s| s.start_time.is_none())
                .map(|s| s.pid)
                .collect(),
            zombies: tick
                .stats
                .iter()
                .filter(|s| s.zombie)
                .map(|s| (s.pid, s.start_time))
                .collect(),
            unit_usage_usec: tick.unit_usage_usec,
            busy_units,
        });
        Some(census(&records, cpu_known, vram, &unit_cpu))
    }
}

// ---------------------------------------------------------------------------
// Host lane
// ---------------------------------------------------------------------------

/// Recent host-census durations, and the over-budget warning's state.
struct CensusTimer {
    durations: VecDeque<Duration>,
    last_warned: Option<std::time::Instant>,
}

impl CensusTimer {
    fn new() -> Self {
        Self {
            durations: VecDeque::with_capacity(DURATION_WINDOW),
            last_warned: None,
        }
    }

    /// Keep this tick's duration and log it with the window p95. A p95 over
    /// [`DURATION_BUDGET`] is a warning, repeated at most every
    /// [`OVER_BUDGET_WARN_EVERY`] while it lasts.
    fn record(&mut self, took: Duration, procs: usize) {
        if self.durations.len() == DURATION_WINDOW {
            self.durations.pop_front();
        }
        self.durations.push_back(took);
        let p95 = p95(&self.durations);
        if p95 > DURATION_BUDGET {
            let due = self
                .last_warned
                .is_none_or(|t| t.elapsed() >= OVER_BUDGET_WARN_EVERY);
            if due {
                self.last_warned = Some(std::time::Instant::now());
                tracing::warn!(
                    "fleet::workload_census: host census p95 {} ms over {} ticks exceeds its {} ms \
                     budget (this tick: {procs} processes in {} ms)",
                    p95.as_millis(),
                    self.durations.len(),
                    DURATION_BUDGET.as_millis(),
                    took.as_millis()
                );
                return;
            }
        } else {
            self.last_warned = None;
        }
        tracing::debug!(
            "fleet::workload_census: host census of {procs} processes took {} ms (p95 {} ms over {} ticks)",
            took.as_millis(),
            p95.as_millis(),
            self.durations.len()
        );
    }
}

fn p95(window: &VecDeque<Duration>) -> Duration {
    let mut v: Vec<Duration> = window.iter().copied().collect();
    v.sort_unstable();
    let idx = (v.len() * 95).div_ceil(100).saturating_sub(1);
    v.get(idx).copied().unwrap_or_default()
}

/// The host lane's census state on Linux: procfs read directly, so CPU is
/// accounted in cumulative time (see the module docs).
#[cfg(target_os = "linux")]
pub(crate) struct HostCensus {
    cumulative: CpuTimeCensus,
    /// Each live process's unit placement, keyed by pid and start time so a
    /// reused pid is re-read. A placement does not change under a process
    /// that is not moved, so each `/proc/<pid>/cgroup` is read once — once
    /// it has been read successfully.
    placements: HashMap<u32, (Option<u64>, Option<(String, Option<String>)>)>,
    page_size: u64,
    clk_tck: Option<u64>,
    timer: CensusTimer,
    refusal: RefusalWarning,
}

#[cfg(target_os = "linux")]
impl HostCensus {
    pub(crate) fn new() -> Self {
        // SAFETY: `sysconf` takes an integer selector, touches no caller memory
        // and has no preconditions; every return value is handled below.
        let page = unsafe { libc::sysconf(libc::_SC_PAGESIZE) };
        // SAFETY: as above.
        let hz = unsafe { libc::sysconf(libc::_SC_CLK_TCK) };
        Self {
            cumulative: CpuTimeCensus::default(),
            placements: HashMap::new(),
            // `_SC_PAGESIZE` never fails on Linux; the constant only keeps a
            // reading from turning into a zero.
            page_size: u64::try_from(page).ok().filter(|p| *p > 0).unwrap_or(4096),
            clk_tck: u64::try_from(hz).ok().filter(|h| *h > 0),
            timer: CensusTimer::new(),
            refusal: RefusalWarning::default(),
        }
    }

    /// Read the process table and aggregate it. `vram` is the seam for a
    /// per-process VRAM reading ([`VramByPid`]); `None` publishes
    /// `gpu_mem_bytes: null`.
    /// `None` when procfs could not be read whole — said in a warning that is
    /// rate-limited by [`RefusalWarning`], never logged every tick.
    pub(crate) fn take(&mut self, vram: Option<&VramByPid>) -> Option<Vec<WorkloadEntry>> {
        let started = std::time::Instant::now();
        let tick = match self.read_tick() {
            Ok(tick) => {
                if let RefusalLog::Recovered { quiet } = self.refusal.read_whole(started) {
                    tracing::info!(
                        "fleet::workload_census: host census reads the process table again{}",
                        recovery_note(quiet)
                    );
                }
                tick
            }
            Err(why) => {
                if self.refusal.refused(started) == RefusalLog::Warn {
                    tracing::warn!(
                        "fleet::workload_census: host census refused this tick, so the sample \
                         carries no workloads: {why} (repeated at most every {} min while \
                         refusals recur)",
                        REFUSAL_WARN_EVERY.as_secs() / 60
                    );
                }
                return None;
            }
        };
        let procs = tick.stats.len();
        let entries = self.cumulative.take(tick, vram);
        self.timer.record(started.elapsed(), procs);
        entries
    }

    /// One reading of the process table, or why there is none.
    fn read_tick(&mut self) -> Result<CpuTimeTick, String> {
        let read_at = Instant::now();
        let stat = std::fs::read_to_string("/proc/stat")
            .map_err(|e| format!("reading /proc/stat failed: {:?} ({e})", e.kind()))?;
        let total_jiffies = stat
            .lines()
            .next()
            .and_then(parse_total_jiffies)
            .ok_or("/proc/stat has no readable aggregate cpu line")?;
        let boot_time = stat.lines().find_map(parse_btime);
        let mounts = std::fs::read_to_string("/proc/self/mounts")
            .map_err(|e| format!("reading /proc/self/mounts failed: {:?} ({e})", e.kind()))?;
        refuse_hidden_processes(&mounts)?;
        // A listing entry that cannot be read fails the tick, like a stat
        // read that fails for any reason but the process's exit.
        let listing_failed =
            |e: std::io::Error| format!("listing /proc failed: {:?} ({e})", e.kind());
        let mut pids = Vec::new();
        for entry in std::fs::read_dir("/proc").map_err(listing_failed)? {
            if let Some(pid) = entry
                .map_err(listing_failed)?
                .file_name()
                .to_str()
                .and_then(|n| n.parse::<u32>().ok())
            {
                pids.push(pid);
            }
        }
        let stats = proc_stats_whole(
            pids.into_iter()
                .map(|pid| (pid, std::fs::read(format!("/proc/{pid}/stat")))),
        )?;

        let live: HashSet<u32> = stats.iter().map(|s| s.pid).collect();
        self.placements.retain(|pid, _| live.contains(pid));
        let mut units = HashMap::new();
        // A runner unit is its cgroup path (`unit_placement`), so no two
        // share a key, and none is a user's look-alike.
        let mut runner_units: HashSet<String> = HashSet::new();
        for s in &stats {
            let cached = self
                .placements
                .get(&s.pid)
                .filter(|(start, _)| *start == s.start_time)
                .map(|(_, p)| p.clone());
            // Only a read that succeeded is cached: a failed one (a racing
            // exit, a transient error) is retried next tick, never pinned.
            let placement = match cached {
                Some(p) => p,
                None => match std::fs::read_to_string(format!("/proc/{}/cgroup", s.pid)) {
                    Ok(text) => {
                        let p = unit_placement(&text);
                        self.placements.insert(s.pid, (s.start_time, p.clone()));
                        p
                    }
                    Err(_) => None,
                },
            };
            if let Some((unit, path)) = placement {
                if let Some(path) = path.filter(|_| is_actions_runner_unit(&unit)) {
                    runner_units.insert(path);
                }
                units.insert(s.pid, unit);
            }
        }
        // The unified hierarchy is at the root on a pure-v2 host and under
        // `unified/` on a hybrid one; a v1-only host has no `usage_usec`.
        let unit_usage_usec = runner_units
            .into_iter()
            .filter_map(|path| {
                ["/sys/fs/cgroup", "/sys/fs/cgroup/unified"]
                    .iter()
                    .find_map(|root| {
                        let body =
                            std::fs::read_to_string(format!("{root}{path}/cpu.stat")).ok()?;
                        parse_usage_usec(&body)
                    })
                    .map(|usage| (path, usage))
            })
            .collect();

        Ok(CpuTimeTick {
            read_at,
            page_size: self.page_size,
            clk_tck: self.clk_tck,
            boot_time,
            total_jiffies,
            stats,
            units,
            unit_usage_usec,
        })
    }
}

/// The host lane's census state on macOS: `libproc` read directly, so CPU is
/// accounted in cumulative time as on Linux.
///
/// Never a `sysinfo` process refresh: on macOS that reads every process's
/// `KERN_PROCARGS2` — argv and environment — into the runner on every call,
/// whatever `ProcessRefreshKind` asks for. The three `proc_pidinfo` flavors
/// used here return fixed-size kernel structs with no argument in them.
#[cfg(target_os = "macos")]
pub(crate) struct HostCensus {
    cumulative: CpuTimeCensus,
    /// The origin of the lane's capacity clock ([`CpuTimeTick::total_jiffies`]
    /// is CPU-microseconds since this instant).
    epoch: std::time::Instant,
    /// Online CPUs; `None` when `sysconf` would not say, and then there is no
    /// census — a guessed count would scale every share by the wrong factor.
    cpu_count: Option<u64>,
    /// Mach absolute-time units → nanoseconds, as `(numer, denom)`; `None`
    /// when the kernel would not say, and then there is no census.
    timebase: Option<(u64, u64)>,
    timer: CensusTimer,
}

#[cfg(target_os = "macos")]
impl HostCensus {
    pub(crate) fn new() -> Self {
        // SAFETY: `sysconf` takes an integer selector, touches no caller memory
        // and has no preconditions; every return value is handled below.
        let ncpu = unsafe { libc::sysconf(libc::_SC_NPROCESSORS_ONLN) };
        Self {
            cumulative: CpuTimeCensus::default(),
            epoch: std::time::Instant::now(),
            cpu_count: u64::try_from(ncpu).ok().filter(|n| *n > 0),
            timebase: mach_timebase(),
            timer: CensusTimer::new(),
        }
    }

    /// Read the process table and aggregate it. `vram` is the seam for a
    /// per-process VRAM reading ([`VramByPid`]); `None` publishes
    /// `gpu_mem_bytes: null`.
    /// `None` when the table could not be read whole.
    pub(crate) fn take(&mut self, vram: Option<&VramByPid>) -> Option<Vec<WorkloadEntry>> {
        let started = std::time::Instant::now();
        let tick = self.read_tick()?;
        let procs = tick.stats.len();
        let mut entries = self.cumulative.take(tick, vram);
        if let Some(entries) = entries.as_mut() {
            claude_sessions_unknown_without_native_root(entries);
        }
        self.timer.record(started.elapsed(), procs);
        entries
    }

    fn read_tick(&self) -> Option<CpuTimeTick> {
        let (numer, denom) = self.timebase?;
        // The lane's capacity so far, in the unit of a process's CPU time.
        let elapsed_us = u64::try_from(self.epoch.elapsed().as_micros()).ok()?;
        let total = elapsed_us.checked_mul(self.cpu_count?)?;
        let stats: Vec<ProcStat> = macos_all_pids()?
            .into_iter()
            .filter_map(|pid| macos_proc_stat(pid, numer, denom))
            .collect();
        Some(CpuTimeTick {
            read_at: Instant::now(),
            // `rss_pages` carries bytes here.
            page_size: 1,
            clk_tck: None,
            // The capacity clock is this process's own monotonic clock; it
            // cannot restart under the census.
            boot_time: None,
            total_jiffies: total,
            stats,
            units: HashMap::new(),
            unit_usage_usec: HashMap::new(),
        })
    }
}

/// The Mach timebase, `(numer, denom)`: `pti_total_user`/`pti_total_system`
/// are in Mach absolute-time units, which are nanoseconds only on Intel.
#[cfg(target_os = "macos")]
#[allow(deprecated)] // libc points at the `mach2` crate, which this crate does not use.
fn mach_timebase() -> Option<(u64, u64)> {
    // SAFETY: `mach_timebase_info` is two `u32`s; all-zero is a valid value.
    let mut tb: libc::mach_timebase_info = unsafe { std::mem::zeroed() };
    // SAFETY: writes one struct this frame owns, and nothing else.
    let rc = unsafe { libc::mach_timebase_info(&mut tb) };
    (rc == 0 && tb.numer > 0 && tb.denom > 0).then(|| (u64::from(tb.numer), u64::from(tb.denom)))
}

/// Every pid on the host. `None` when the list cannot be read whole — a
/// truncated table would be a silent undercount.
#[cfg(target_os = "macos")]
fn macos_all_pids() -> Option<Vec<libc::pid_t>> {
    // SAFETY: a null buffer of size 0 only asks for the current count.
    let estimate = unsafe { libc::proc_listallpids(std::ptr::null_mut(), 0) };
    let mut capacity = usize::try_from(estimate).ok().filter(|n| *n > 0)?;
    // A list that fills its buffer may have been cut short by processes
    // started since the estimate: grow and ask again.
    for _ in 0..3 {
        capacity = capacity.saturating_add(capacity / 4).saturating_add(64);
        let mut pids: Vec<libc::pid_t> = vec![0; capacity];
        let bytes =
            libc::c_int::try_from(capacity.checked_mul(std::mem::size_of::<libc::pid_t>())?)
                .ok()?;
        // SAFETY: `pids` is writable for `bytes` bytes and outlives the call;
        // the return value is the number of pids written.
        let got = unsafe { libc::proc_listallpids(pids.as_mut_ptr().cast(), bytes) };
        let got = usize::try_from(got).ok().filter(|n| *n > 0)?;
        if got < capacity {
            pids.truncate(got);
            return Some(pids);
        }
    }
    None
}

/// One process from `libproc`: `PROC_PIDTBSDINFO` for its identity and start
/// time, `PROC_PIDTASKINFO` for its CPU time and resident size. `None` only
/// when the process has exited or cannot even be identified.
///
/// Both of those flavors are refused for another user's process unless the
/// runner is root; `PROC_PIDT_SHORTBSDINFO` is exempt from that check (xnu
/// `bsd/kern/proc_info.c`, `proc_pidinfo`, `NO_CHECK_SAME_USER`), so such a
/// process is still identified — pid, parent and a 16-byte name — and
/// counted, with no start time and its CPU time and memory UNKNOWN (`None`),
/// never zero. A zombie is the exception the other way: see
/// [`macos_task_reading`].
#[cfg(target_os = "macos")]
fn macos_proc_stat(pid: libc::pid_t, numer: u64, denom: u64) -> Option<ProcStat> {
    const _: () = assert!(SZOMB == libc::SZOMB, "xnu's SZOMB as libc spells it");
    // SAFETY: `proc_bsdinfo` is a plain C struct; all-zero is a valid value.
    let mut bsd: libc::proc_bsdinfo = unsafe { std::mem::zeroed() };
    let bsd_size = libc::c_int::try_from(std::mem::size_of::<libc::proc_bsdinfo>()).ok()?;
    // SAFETY: the kernel writes at most `bsd_size` bytes into `bsd`, which
    // this frame owns; the return value is the byte count written.
    let got = unsafe {
        libc::proc_pidinfo(
            pid,
            libc::PROC_PIDTBSDINFO,
            0,
            std::ptr::addr_of_mut!(bsd).cast(),
            bsd_size,
        )
    };
    let (own_pid, ppid, comm, start_time, status) = if got == bsd_size {
        // `pbi_name` is the executable's name up to 32 bytes, `pbi_comm` the
        // same cut at 16; neither is ever argv.
        let name = Some(c_chars_to_string(&bsd.pbi_name))
            .filter(|n| !n.is_empty())
            .unwrap_or_else(|| c_chars_to_string(&bsd.pbi_comm));
        let start = bsd
            .pbi_start_tvsec
            .saturating_mul(1_000_000)
            .saturating_add(bsd.pbi_start_tvusec);
        (bsd.pbi_pid, bsd.pbi_ppid, name, Some(start), bsd.pbi_status)
    } else {
        // SAFETY: `proc_bsdshortinfo` is a plain C struct; all-zero is valid.
        let mut short: libc::proc_bsdshortinfo = unsafe { std::mem::zeroed() };
        let short_size =
            libc::c_int::try_from(std::mem::size_of::<libc::proc_bsdshortinfo>()).ok()?;
        // SAFETY: as above, for `proc_bsdshortinfo`.
        let got = unsafe {
            libc::proc_pidinfo(
                pid,
                libc::PROC_PIDT_SHORTBSDINFO,
                0,
                std::ptr::addr_of_mut!(short).cast(),
                short_size,
            )
        };
        if got != short_size {
            return None;
        }
        // `pbsi_comm` is the executable's name cut at 16 bytes, never argv.
        (
            short.pbsi_pid,
            short.pbsi_ppid,
            c_chars_to_string(&short.pbsi_comm),
            None,
            short.pbsi_status,
        )
    };

    // SAFETY: as above, for `proc_taskinfo`.
    let mut task: libc::proc_taskinfo = unsafe { std::mem::zeroed() };
    let task_size = libc::c_int::try_from(std::mem::size_of::<libc::proc_taskinfo>()).ok()?;
    // SAFETY: as above.
    let task_got = unsafe {
        libc::proc_pidinfo(
            pid,
            libc::PROC_PIDTASKINFO,
            0,
            std::ptr::addr_of_mut!(task).cast(),
            task_size,
        )
    };
    let reading = (task_got == task_size).then(|| {
        let mach = u128::from(task.pti_total_user.saturating_add(task.pti_total_system));
        let ns = mach * u128::from(numer) / u128::from(denom);
        (
            u64::try_from(ns / 1_000).unwrap_or(u64::MAX),
            task.pti_resident_size,
        )
    });
    let (cpu_ticks, rss_pages, zombie) = macos_task_reading(status, reading);

    Some(ProcStat {
        pid: own_pid,
        ppid,
        comm,
        start_time,
        cpu_ticks,
        // `rss_pages` carries bytes here.
        rss_pages,
        kernel_thread: false,
        zombie,
    })
}

/// A NUL-terminated fixed-size C name → `String` (lossy).
#[cfg(target_os = "macos")]
fn c_chars_to_string(chars: &[libc::c_char]) -> String {
    let bytes: Vec<u8> = chars
        .iter()
        .take_while(|c| **c != 0)
        .map(|c| c.to_ne_bytes()[0])
        .collect();
    String::from_utf8_lossy(&bytes).into_owned()
}

/// The host lane's census state on Windows: ONE `sysinfo::System` kept across
/// ticks, so the sample interval itself is the CPU diff window.
#[cfg(windows)]
pub(crate) struct HostCensus {
    sys: sysinfo::System,
    /// When `sys` was last refreshed. The first refresh has no CPU delta, and
    /// neither has one after a gap longer than [`max_cpu_interval`]: sysinfo's
    /// per-process rate is then an average over the gap.
    last_refresh: Option<Instant>,
    /// Logical CPUs; `None` when `sysinfo` listed none, and then there is no
    /// census — a guessed count would scale every share by the wrong factor.
    cpu_count: Option<usize>,
    timer: CensusTimer,
}

#[cfg(windows)]
impl HostCensus {
    pub(crate) fn new() -> Self {
        let mut sys = sysinfo::System::new();
        sys.refresh_cpu_list(sysinfo::CpuRefreshKind::new());
        let cpu_count = Some(sys.cpus().len()).filter(|n| *n > 0);
        Self {
            sys,
            last_refresh: None,
            cpu_count,
            timer: CensusTimer::new(),
        }
    }

    /// Refresh the table and aggregate it. `vram` is the seam for a
    /// per-process VRAM reading ([`VramByPid`]); `None` publishes
    /// `gpu_mem_bytes: null`.
    /// `None` when the CPU count is unknown.
    pub(crate) fn take(&mut self, vram: Option<&VramByPid>) -> Option<Vec<WorkloadEntry>> {
        use sysinfo::{ProcessRefreshKind, ProcessesToUpdate};

        let cpu_count = self.cpu_count? as f64;
        let started = Instant::now();
        // CPU and memory only; `cmd`, `environ`, `cwd` and the image path stay
        // at `UpdateKind::Never`, so they are never even read into the table.
        self.sys.refresh_processes_specifics(
            ProcessesToUpdate::All,
            true,
            ProcessRefreshKind::new().with_cpu().with_memory(),
        );
        let cpu_known = self
            .last_refresh
            .is_some_and(|prev| !baseline_stale(prev, started, max_cpu_interval()));
        self.last_refresh = Some(started);

        let records: Vec<ProcRecord> = self
            .sys
            .processes()
            .values()
            .map(|p| ProcRecord {
                pid: p.pid().as_u32(),
                ppid: p.parent().map(|pp| pp.as_u32()),
                name: normalize_exe_name(&p.name().to_string_lossy()),
                unit: None,
                cpu_pct: windows_cpu_readable(p.pid().as_u32())
                    .then(|| f64::from(p.cpu_usage()) / cpu_count),
                rss_bytes: Some(p.memory()),
                kernel_thread: false,
            })
            .collect();

        let mut entries = census(&records, cpu_known, vram, &UnitCpu::default());
        claude_sessions_unknown_without_native_root(&mut entries);
        self.timer.record(started.elapsed(), records.len());
        Some(entries)
    }
}

/// Whether `sysinfo` can have read `pid`'s CPU times this tick.
///
/// sysinfo 0.32 opens each process with `PROCESS_QUERY_INFORMATION |
/// PROCESS_VM_READ`, falling back to `PROCESS_QUERY_LIMITED_INFORMATION`; when
/// both are refused (a protected or another session's process), its
/// `compute_cpu_usage` skips `GetProcessTimes`, leaves the times zero and
/// reports 0 % — a default, not a reading. It exposes no "no handle" flag, so
/// the weaker of its two opens is repeated here: refused means UNKNOWN.
/// Resident size is unaffected: sysinfo takes it from the system snapshot.
///
/// Pid 0, the System Idle Process, is never opened by sysinfo either, but its
/// "CPU" is the machine's idle time, which is no load: it stays a measured 0.
#[cfg(windows)]
fn windows_cpu_readable(pid: u32) -> bool {
    use windows_sys::Win32::Foundation::CloseHandle;
    use windows_sys::Win32::System::Threading::{OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION};

    if pid == 0 {
        return true;
    }
    // SAFETY: `OpenProcess` reads no caller memory and returns null on failure.
    let handle = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };
    if handle.is_null() {
        return false;
    }
    // SAFETY: a non-null handle from `OpenProcess` is ours, closed exactly once.
    unsafe { CloseHandle(handle) };
    true
}

/// A Windows or macOS census that saw no native `claude` root cannot count
/// Claude Code sessions: the npm install runs as `node` there, and only its
/// argv — never read — says what it is. So instead of an absent class, which reads
/// as "measured, no session", it publishes a `claude_session` entry whose
/// `root_count`, `cpu_pct`, `proc_count` and `rss_bytes` are all `null`. With a native root seen, the class
/// is measured as everywhere else. PURE.
#[cfg_attr(not(any(windows, target_os = "macos")), allow(dead_code))]
fn claude_sessions_unknown_without_native_root(entries: &mut Vec<WorkloadEntry>) {
    let class = WorkloadClass::ClaudeSession.as_str();
    if entries
        .iter()
        .any(|e| e.class == class && e.root_count.is_some_and(|n| n > 0))
    {
        return;
    }
    let unknown = WorkloadEntry {
        class,
        cpu_pct: None,
        rss_bytes: None,
        gpu_mem_bytes: None,
        proc_count: None,
        root_count: None,
    };
    match entries.iter_mut().find(|e| e.class == class) {
        Some(e) => {
            e.cpu_pct = None;
            e.root_count = None;
        }
        // `claude_session` is the first class of the vocabulary, so the
        // entries stay in vocabulary order.
        None => entries.insert(0, unknown),
    }
}

/// Any other host takes no census: no collector here is trusted to leave
/// argv unread on it, and no census is UNKNOWN, never an empty one.
#[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
pub(crate) struct HostCensus;

#[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
impl HostCensus {
    pub(crate) fn new() -> Self {
        Self
    }

    pub(crate) fn take(&mut self, _vram: Option<&VramByPid>) -> Option<Vec<WorkloadEntry>> {
        None
    }
}

/// The host census, or `None` when it is switched off or could not be taken.
/// Holds the long-lived state; a census switched off drops it, so switching
/// back on starts with a `null`-CPU tick rather than a CPU figure averaged
/// over the dark period.
///
/// Each enabled tick also takes the per-process COMPUTE VRAM reading
/// ([`VramByPid`]) that fills `gpu_mem_bytes`; a switched-off census takes
/// none (Decision 6: the GPU axes ride the census's off-switches). BLOCKING
/// — both the process table and `nvidia-smi` — so it is called only from
/// `resource_sample::collect_host_lane`, on the blocking pool.
pub(crate) fn host_workloads() -> Option<Vec<WorkloadEntry>> {
    static STATE: std::sync::Mutex<Option<HostCensus>> = std::sync::Mutex::new(None);
    let enabled = census_enabled();
    // Taken before the lock: `nvidia-smi` can block up to its timeout.
    let by_pid = vram_if_enabled(
        enabled,
        crate::fleet::gpu_sample::per_process::measure_vram_by_pid,
    );
    let mut slot = STATE.lock().unwrap_or_else(|e| e.into_inner());
    host_workloads_in(&mut slot, enabled, by_pid)
}

/// The per-process VRAM reading for one tick: `measure` runs only when the
/// census is `enabled` (Decision 6: the GPU axes ride its off-switches).
fn vram_if_enabled(
    enabled: bool,
    measure: impl FnOnce() -> Option<HashMap<u32, u64>>,
) -> Option<HashMap<u32, u64>> {
    if enabled {
        measure()
    } else {
        None
    }
}

/// [`host_workloads`] with its state, switch and VRAM reading explicit.
/// `by_pid` of `None` (no `nvidia-smi`, a failed or unattributed reading, a
/// WSL guest, the kill switch) publishes `gpu_mem_bytes: null` on every
/// class, never `0`. A map is complete for COMPUTE VRAM — see [`VramByPid`].
fn host_workloads_in(
    slot: &mut Option<HostCensus>,
    enabled: bool,
    by_pid: Option<HashMap<u32, u64>>,
) -> Option<Vec<WorkloadEntry>> {
    if !enabled {
        *slot = None;
        return None;
    }
    let vram = vram_reading(by_pid);
    slot.get_or_insert_with(HostCensus::new).take(vram.as_ref())
}

/// The census's view of a `--query-compute-apps` reading: complete, since
/// that query lists every compute process (a pid it omits holds no COMPUTE
/// VRAM). `None` stays `None` — UNKNOWN, never an empty, all-zero reading.
fn vram_reading(by_pid: Option<HashMap<u32, u64>>) -> Option<VramByPid> {
    by_pid.map(|by_pid| VramByPid {
        by_pid,
        complete: true,
    })
}

// ---------------------------------------------------------------------------
// WSL guest — rides the lane's single `wsl.exe` probe
// ---------------------------------------------------------------------------

// The section's literals are macros so the one script below can be spelled
// with `concat!`, and each still has one home.
macro_rules! guest_marker {
    () => {
        "@@qontinui-workload-census@@"
    };
}
macro_rules! guest_procs_marker {
    () => {
        "@@qontinui-workload-census-procs@@"
    };
}
macro_rules! guest_cgroup_marker {
    () => {
        "@@qontinui-workload-census-cgroup@@"
    };
}
macro_rules! guest_unit_marker {
    () => {
        "@@qontinui-workload-census-units@@"
    };
}
macro_rules! guest_rc_marker {
    () => {
        "@@qontinui-workload-census-rc@@"
    };
}
macro_rules! guest_stat_err_marker {
    () => {
        "@@qontinui-workload-census-stat-err@@"
    };
}
macro_rules! guest_stat_secs {
    () => {
        "2"
    };
}
// The process-table read, as one step of the section ([`GUEST_CENSUS_SCRIPT`]
// says why each part is there). `head`'s `stat` files, each behind its
// header, and the step's status go to stdout on fd 3; its stderr alone goes
// to a filter of shell builtins, which keeps the first line that is not a
// process's exit and prints it behind the marker once the read has ended (an
// empty marker when there was none). The live test runs this same text over paths of its own.
macro_rules! guest_stat_step {
    () => {
        concat!(
            "{ { LC_ALL=C timeout -s KILL ",
            guest_stat_secs!(),
            " head -v -c 4096 /proc/[0-9]*/stat 2>&1 1>&3; echo ",
            guest_rc_marker!(),
            " \\$? 1>&3; } | ( IFS=; set -f; f=; while read -r l; do case \\$l in ",
            "*'No such file or directory'*|*'No such process'*) ;; ",
            "*) f=\\${f:-\\$l} ;; esac; done; printf '%s %s' ",
            guest_stat_err_marker!(),
            " \\$f; echo ); } 3>&1"
        )
    };
}
macro_rules! guest_cgroup_secs {
    () => {
        "2"
    };
}
macro_rules! guest_unit_secs {
    () => {
        "1"
    };
}
macro_rules! guest_section_secs {
    () => {
        "6"
    };
}

/// Separates the probe's original procfs output from the census section.
const GUEST_MARKER: &str = guest_marker!();
/// Separates the section's header — page size, `USER_HZ`, `/proc/stat`'s lines
/// and the `proc` mount's — from its process table ([`GUEST_CENSUS_SCRIPT`]).
const GUEST_PROCS_MARKER: &str = guest_procs_marker!();
/// Separates the census's `stat` lines from its `cgroup` files.
const GUEST_CGROUP_MARKER: &str = guest_cgroup_marker!();
/// Separates the `cgroup` files from the runner units' `cpu.stat` files.
const GUEST_UNIT_MARKER: &str = guest_unit_marker!();
/// Prefixes the exit status of each bounded step.
const GUEST_RC_MARKER: &str = guest_rc_marker!();
/// Prefixes the one line the process-table read's stderr filter prints: the
/// first stderr line that is not a process's exit, or nothing
/// ([`guest_stat_read_failure`]).
const GUEST_STAT_ERR_MARKER: &str = guest_stat_err_marker!();

/// In-guest bound on reading every `/proc/<pid>/stat`, seconds.
const GUEST_STAT_SECS: &str = guest_stat_secs!();
/// In-guest bound on reading every `/proc/<pid>/cgroup`, seconds.
const GUEST_CGROUP_SECS: &str = guest_cgroup_secs!();
/// In-guest bound on finding and reading the runner units' `cpu.stat`, seconds.
const GUEST_UNIT_SECS: &str = guest_unit_secs!();
/// Allowance for the section's unbounded steps — starting `sh`, the two
/// `getconf`s, `head`, the two `grep`s and the `echo`s, which read a handful
/// of small files and exit, and the process-table read's stderr filter (a
/// subshell of builtins, which reads until that bounded read ends and then
/// prints one line); seconds.
const GUEST_UNBOUNDED_SLACK_SECS: u64 = 1;
/// In-guest bound on the WHOLE section (`timeout -s KILL` around its `sh`):
/// the sum of the bounded steps plus [`GUEST_UNBOUNDED_SLACK_SECS`], so the
/// unbounded steps are bounded too, seconds.
const GUEST_SECTION_SECS: &str = guest_section_secs!();
/// The longest single bounded step, seconds. `timeout` runs its command in a
/// process group of its own, so a bounded read still running when the whole
/// section is killed survives that kill — holding the probe's stdout open —
/// until its own bound ends it.
const GUEST_LONGEST_STEP_SECS: u64 = 2;

/// The most the census section can add to the probe: the whole-section bound
/// ([`GUEST_SECTION_SECS`]) plus [`GUEST_LONGEST_STEP_SECS`] for a bounded
/// read that outlives it. The probe's own timeout grows by exactly this while
/// the census is on, so a census that runs long is killed in the guest — and
/// published as no census — before it can time out the probe and cost the
/// lane its memory and saturation readings. (A guest with no `timeout` runs
/// no section at all: no marker, no census.)
#[cfg_attr(not(windows), allow(dead_code))]
pub(crate) const GUEST_CENSUS_BUDGET: Duration =
    Duration::from_secs(2 + 2 + 1 + GUEST_UNBOUNDED_SLACK_SECS + GUEST_LONGEST_STEP_SECS);

/// The census section, as ONE `sh -c` script.
///
/// `wsl.exe -d <distro> -- …` is believed to hand the rest of its command line
/// to the distro user's LOGIN shell — not measured on Windows — which may be
/// fish or zsh, where `$?` and an unmatched glob do not mean what they mean in
/// `sh`. So the outer shell sees only `; timeout -s KILL <secs> sh -c
/// "<script>"`: Rust's Windows argument quoting wraps this space-carrying
/// argument in double quotes, which every one of those shells reads the same
/// way — no glob, `;` or `'` inside them is touched — and the one character
/// they all expand there, `$`, is written `\$`, which all of them turn back
/// into `$`. Inside, POSIX `sh` alone interprets the script.
///
/// If that belief is wrong and no shell reads the line, these words reach
/// `cat` as arguments and no marker is printed, so the census is absent
/// (fails safe); `cat` also refuses their `-c`, so that lane publishes no
/// sample that tick rather than a wrong one.
/// The script itself therefore contains no `"` and no other backslash.
///
/// It emits a header — the page size, `USER_HZ`, the aggregate `cpu` line and
/// the `btime` line of `/proc/stat`, and the `proc` mount's lines of
/// `/proc/self/mounts` (so a `/proc` that hides processes refuses the census,
/// [`proc_mount_hidepid`]) — then [`GUEST_PROCS_MARKER`], every
/// `/proc/<pid>/stat` and every `/proc/<pid>/cgroup`, each behind a header
/// naming its pid, and the `cpu.stat` of every cgroup named like a GitHub
/// Actions runner unit whose directory is up to eight levels below
/// `/sys/fs/cgroup` (`-maxdepth 9` counts the file), behind a header naming
/// its path. Never `cmdline` and never `environ`.
///
/// Three reads carry text that something other than the kernel chose, and
/// each is read whole, or at worst refuses; none can be read as structure.
/// Every structural line is matched whole: a marker line is exactly its
/// marker ([`split_at_marker_line`]), a status line exactly `<marker>
/// <status>` ([`rc_line_status`]), the error filter's line the marker alone
/// or the marker and its text ([`stat_err_line`]), a file header exactly
/// `==> <path> <==` ([`file_blocks`]).
///
/// The process table carries each process's `comm`, its `stat`'s only string,
/// which any process sets for itself (`prctl(PR_SET_NAME)`, or a write to its
/// `comm`) to up to 15 bytes of its choosing, newlines included. Run
/// together, as `cat` once ran them, one process's `stat` printed as several
/// lines of its choosing — measured under `dash`, a `comm` of `x\n9 (cargo`
/// printed a line that parsed as a pid 9 named `cargo`, and one of
/// `\nx /proc proc ` a line that read as the last `proc` mount, so a
/// `hidepid=invisible` `/proc` passed as hiding nothing. So the files are read
/// apart: `head -v` prints each behind a `==> /proc/<pid>/stat <==` header,
/// and each file's lines are joined back into its one `stat`
/// ([`guest_stat_files`]), so a `comm` holding a newline is read whole, as
/// itself:
///
/// * A header and a marker count only as whole lines; a header is at least 20
///   bytes and a marker at least 28. The only line a user task's `comm`
///   makes wholly is a run of it between two of its newlines — at most 13
///   bytes — so it spells neither; its file's first line starts with the
///   kernel's pid, and its last ends in the kernel's fields.
/// * A name long enough to spell a whole line of either kind — no user
///   task's is — is still read whole when it spells a marker or a status
///   line: the section is split from the outside in, where no name reaches
///   (the table's marker is the first line of its kind, the later parts'
///   markers and the table's status line the last), so such a line is read
///   past as part of the name. Only a spelled header refuses: it lands inside
///   its own file, ahead of the fields the kernel writes after the name, so
///   the file it cut short cannot read back as one whole `stat` — that takes
///   22 fields, at least 45 bytes from the `)`. A spelled line can at worst
///   refuse, never forge.
/// * A kernel thread's name in `stat` is longer than 15 bytes — a workqueue
///   worker's carries its workqueue's, `kworker/u196:12-ext4-rsv-conversion`
///   (35 bytes) on the box this was measured on, up to 63 — but it is the
///   kernel's: a task renames only itself, and a kernel thread runs no user
///   code. Even so, 63 bytes cannot hold a cut-short file's 45 bytes of
///   fields and a 20-byte header both, so a header it spelled would refuse
///   too.
/// * The section's header ahead of [`GUEST_PROCS_MARKER`] — the page size,
///   `USER_HZ`, `/proc/stat`'s lines and the mount table, which escapes a
///   space or a newline in its fields — is kernel text no process writes, and
///   it alone is where those values are read.
///
/// The `cgroup` read carries each process's cgroup path, and the unit read
/// the paths of runner-named cgroups in `find`'s headers. Their directory
/// names are chosen by whoever may create cgroups there — any user, inside a
/// subtree delegated to it (its `user@<uid>.service`, a `Delegate=yes` unit)
/// — and may hold anything but `/` and a newline, which the kernel refuses
/// in a cgroup's name (`EINVAL`). Measured: `mkdir
/// @@qontinui-workload-census-units@@` inside a `Delegate=yes` user unit,
/// with a process moved into it, put that marker into the `cgroup` read's
/// `0::` line, and a directory named `@@qontinui-workload-census-rc@@ 0`
/// holding an `actions.runner.z.service` cgroup put a status line's text into
/// the unit read's header. Neither is a line of its own: every line of a
/// `cgroup` file opens with its hierarchy's id, and a path is one line behind
/// `==> `. So both are read whole, as paths — a process is placed by the
/// units its path names ([`unit_placement`]), and a runner-named cgroup in a
/// user's subtree is read and set aside ([`runner_unit_path`]) — and neither
/// refuses the census.
///
/// Every multi-file read is `head -v -c <bytes>`, never `tail -v -n +1`.
/// Measured on a `stat` whose process exited between the open and the read
/// (`ESRCH`): GNU `tail -n +1` (coreutils 9.7) gave up the WHOLE read there,
/// status 1, so the table would silently end at the first process to exit
/// under it — the filter drops that error as an exit; GNU `head` reported
/// that one file and read on; BusyBox 1.37's `head` read on too but spells
/// the error `Input/output error`, which the filter keeps, so on a BusyBox
/// guest that race refuses the tick — UNKNOWN, never an undercount. The byte
/// bounds are far above any file these read (a `stat` stays near 1 KiB).
/// BusyBox's `-v` and `-c` come with its `FEATURE_FANCY_HEAD`; a `head`
/// without them fails on its usage, which the process table's filter keeps,
/// and a table with no file header is refused besides ([`guest_stat_files`]);
/// the `cgroup` and unit reads are the same `head`.
///
/// Each read is bounded in the guest by `timeout -s KILL`, and followed by its
/// exit status, which must be the reader's own 0 or 1 ([`guest_read_step`]):
/// a killed read (124 / 137), one that could not run (125–127: no `timeout`,
/// no `head`), one a signal ended (141 for `SIGPIPE`), or one whose status
/// never arrived because the whole section was killed first, makes the
/// section unusable rather than a silent undercount. On a guest where this
/// section does not run, its marker is missing and the lane publishes no
/// census — UNKNOWN, never empty.
///
/// The process-table read's exit status cannot tell a process's exit from a
/// failed read: `head` exits 1 for either. So its stderr is filtered instead,
/// the host lane's rule ([`proc_stat_line`]): the two errors a process
/// exiting under the read produces — `No such file or directory`, `No such
/// process`, spelled so in every locale under `LC_ALL=C` — are dropped, and
/// the first other line is printed behind [`GUEST_STAT_ERR_MARKER`]. Such a
/// line (`EIO`, or `EACCES` / `EPERM` for a path the glob did yield) makes the
/// section unusable: the process it names would vanish from this tick and be
/// "first seen" on the next, which credits its whole lifetime's CPU to one
/// interval. (A `hidepid` mount is caught by its mount line instead: under it
/// the glob never yields the hidden paths, so `head` never fails on them.)
///
/// The filter is shell builtins only (`read`, `case`, `printf`, `echo`), so
/// it cannot fail for want of a binary — a missing filter binary would
/// otherwise lose the very lines it exists to keep, or cut the read short.
/// The `stat` files go straight to stdout on fd 3, so only the read's stderr
/// crosses the filter; the filter prints its one marker line only after the
/// read has ended (its pipe's end of file), so nothing it prints can land
/// inside a file; and the shell waits for the whole pipeline before
/// the next step, so the marker line lands before the `cgroup` marker.
const GUEST_CENSUS_SCRIPT: &str =
    concat!(
    "echo ", guest_marker!(), "; ",
    "getconf PAGESIZE; getconf CLK_TCK; head -n 1 /proc/stat; grep btime /proc/stat; ",
    "grep ' /proc proc ' /proc/self/mounts; ",
    "echo ", guest_procs_marker!(), "; ",
    guest_stat_step!(), "; ",
    "echo ", guest_cgroup_marker!(), "; ",
    "timeout -s KILL ", guest_cgroup_secs!(), " head -v -c 65536 /proc/[0-9]*/cgroup 2>/dev/null; ",
    "echo ", guest_rc_marker!(), " \\$?; ",
    "echo ", guest_unit_marker!(), "; ",
    "timeout -s KILL ", guest_unit_secs!(),
    " find /sys/fs/cgroup -maxdepth 9 -name cpu.stat -path '*/actions.runner.*.service/cpu.stat'",
    " -exec head -v -c 65536 {} + 2>/dev/null; ",
    "echo ", guest_rc_marker!(), " \\$?"
);

/// Shell words appended to the `wsl` lane's one probe when the census is on:
/// the census section ([`GUEST_CENSUS_SCRIPT`]) as one `sh -c` under the
/// whole-section bound ([`GUEST_SECTION_SECS`]), after the probe's own `cat`.
#[cfg_attr(not(windows), allow(dead_code))]
pub(crate) const GUEST_PROBE_WORDS: &[&str] = &[
    ";",
    "timeout",
    "-s",
    "KILL",
    GUEST_SECTION_SECS,
    "sh",
    "-c",
    GUEST_CENSUS_SCRIPT,
];

/// Split the probe's stdout into the original procfs part (which the lane's
/// memory and saturation parsers read exactly as before) and the census
/// section, if one was emitted: the text after [`GUEST_MARKER`]'s line.
pub(crate) fn split_guest_output(text: &str) -> (&str, Option<&str>) {
    match split_at_marker_line(text, GUEST_MARKER, MarkerLine::First) {
        Some((head, census)) => (head, Some(census)),
        None => (text, None),
    }
}

/// Which line of `text` that is exactly the marker a split takes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum MarkerLine {
    First,
    Last,
}

/// `text` split at its first or last line that is exactly `marker`
/// (surrounding whitespace aside): the text before that line, and the text
/// after it. `None` when no line is. Every marker of the section is found
/// this way, never as a substring: a cgroup path, which any user shapes, can
/// hold a marker's text, but never as a line of its own. Which line is taken
/// is the side no name can reach ([`GUEST_CENSUS_SCRIPT`]). PURE.
fn split_at_marker_line<'a>(
    text: &'a str,
    marker: &str,
    which: MarkerLine,
) -> Option<(&'a str, &'a str)> {
    let mut start = 0;
    let mut found = None;
    for line in text.split_inclusive('\n') {
        if line.trim() == marker {
            found = Some((start, start + line.len()));
            if which == MarkerLine::First {
                break;
            }
        }
        start += line.len();
    }
    let (at, after) = found?;
    Some((text.get(..at)?, text.get(after..)?))
}

/// The status a line reports when it is a step's status line: exactly
/// [`GUEST_RC_MARKER`] and one word, the status — or the marker alone, a
/// status that arrived empty.
fn rc_line_status(line: &str) -> Option<&str> {
    let rest = line.trim().strip_prefix(GUEST_RC_MARKER)?;
    if rest.is_empty() {
        return Some(rest);
    }
    let rc = rest.strip_prefix(' ')?;
    (!rc.contains(char::is_whitespace)).then_some(rc)
}

/// The exit status a bounded step of the section reported, as printed: its
/// LAST status line ([`rc_line_status`]) — the step prints its status after
/// its output, and in the process table a name could spell one before it —
/// or `None` when it never arrived, the whole section killed first.
fn guest_step_rc(part: &str) -> Option<&str> {
    part.lines().rev().find_map(rc_line_status)
}

/// Whether a bounded read step of the section ran whole, or why not. Only
/// the reader's own statuses are accepted: 0, and 1 for a file it could not
/// read (`head` and `find` both say so with 1; which failures matter is
/// judged elsewhere). Anything else is a read that did not run whole —
/// `timeout`'s 124 / 137 for one it killed, 125–127 for a `timeout` or reader
/// that could not run, 128 + n for one a signal ended (141, `SIGPIPE`) — and
/// so is a status that never arrived. `what` names the step in the reason.
fn guest_read_step(part: &str, what: &str) -> Result<(), String> {
    match guest_step_rc(part) {
        Some("0" | "1") => Ok(()),
        Some(rc) => Err(format!("the {what} read exited {rc}")),
        None => Err(format!(
            "the {what} read's exit status never arrived (the section was cut short)"
        )),
    }
}

/// What a line carries when it is the error filter's line: exactly
/// [`GUEST_STAT_ERR_MARKER`], or the marker, a space and the failure.
fn stat_err_line(line: &str) -> Option<&str> {
    let rest = line.trim().strip_prefix(GUEST_STAT_ERR_MARKER)?;
    if rest.is_empty() {
        return Some(rest);
    }
    rest.strip_prefix(' ').map(str::trim)
}

/// The failure the process-table read reported other than a process's exit,
/// if any: what its ONE error-filter line ([`stat_err_line`]) after the read's
/// (last) status line carries, where a marker with nothing behind it is no
/// failure.
/// The table itself is never searched. `Err` when that line is missing or
/// doubled. The filter prints exactly one, after the read has ended, so any
/// other count is its output lost or mangled on the way — say a filter that
/// died first, so `head` (with `SIGPIPE` inherited as ignored) exits 1 having
/// written none of its errors — and reading that as "no failure" would fail
/// open.
fn guest_stat_read_failure(part: &str) -> Result<Option<&str>, String> {
    let lines: Vec<&str> = part.lines().collect();
    let after_status = lines
        .iter()
        .rposition(|l| rc_line_status(l).is_some())
        .map_or(lines.len(), |i| i + 1);
    let mut markers = lines
        .get(after_status..)
        .unwrap_or_default()
        .iter()
        .filter_map(|l| stat_err_line(l));
    match (markers.next(), markers.next()) {
        (Some(rest), None) => Ok(Some(rest).filter(|r| !r.is_empty())),
        (None, _) => Err(
            "the process-table read's error filter printed no line, so its failures are unknown"
                .to_string(),
        ),
        (Some(_), Some(_)) => Err(
            "the process-table read's error filter printed more than one line, so its output \
             was mangled"
                .to_string(),
        ),
    }
}

/// The pid a `head -v` header names when it is exactly
/// `==> /proc/<pid>/stat <==`, the one form a process-table file header takes.
fn stat_header_pid(line: &str) -> Option<u32> {
    line.strip_prefix("==> /proc/")?
        .strip_suffix("/stat <==")
        .filter(|pid| !pid.is_empty() && pid.bytes().all(|b| b.is_ascii_digit()))?
        .parse()
        .ok()
}

/// The processes of the section's process table — `procs`, the text after
/// [`GUEST_PROCS_MARKER`]'s line — up to the read's (last) status line
/// ([`rc_line_status`]), file by file. Each file is the lines after its
/// `==> /proc/<pid>/stat <==` header ([`stat_header_pid`]), joined back as
/// they were read, so a `comm` holding a newline is read whole, and so is
/// any marker or status line a name spells ([`GUEST_CENSUS_SCRIPT`] says why
/// no line of a user task's can pass for a header). A file with nothing in it is a process that exited
/// between its open and its read — the read's error was an exit, or the filter
/// kept it. Any other file must read as one whole `stat` line of the pid its
/// header names, and the table has no line ahead of its first header (a
/// `head` that printed none), or it is refused. PURE.
fn guest_stat_files(procs: &str) -> Result<Vec<ProcStat>, String> {
    let lines: Vec<&str> = procs.split('\n').collect();
    let end = lines
        .iter()
        .rposition(|l| rc_line_status(l).is_some())
        .unwrap_or(lines.len());
    let mut files: Vec<(u32, Vec<&str>)> = Vec::new();
    for &line in lines.get(..end).unwrap_or_default() {
        if let Some(pid) = stat_header_pid(line.trim_end_matches('\r')) {
            files.push((pid, Vec::new()));
        } else if let Some((_, body)) = files.last_mut() {
            body.push(line);
        } else if !line.trim().is_empty() {
            return Err(
                "the process table has a line ahead of any file's header, so its reader \
                 printed none"
                    .to_string(),
            );
        }
    }
    let mut stats = Vec::with_capacity(files.len());
    for (pid, body) in files {
        let text = body.join("\n");
        let text = text.trim_end_matches(['\n', '\r']);
        if text.is_empty() {
            continue;
        }
        match parse_proc_stat(text) {
            Some(stat) if stat.pid == pid => stats.push(stat),
            _ => {
                return Err(format!(
                    "/proc/{pid}/stat did not read back as one whole stat line of pid {pid}"
                ))
            }
        }
    }
    Ok(stats)
}

/// `head -v` output → (path inside the header, body) per file. A header is a
/// whole line, `==> <path> <==`; no line of a file these read can be one — a
/// `cgroup` file's lines open with their hierarchy's id (`0::`, `<n>:`), a
/// `cpu.stat`'s with a key — and no path holds a newline, so a path is read
/// whole whatever it holds.
fn file_blocks(text: &str) -> Vec<(&str, String)> {
    let mut blocks: Vec<(&str, String)> = Vec::new();
    for line in text.lines() {
        if let Some(header) = line
            .strip_prefix("==> ")
            .and_then(|r| r.strip_suffix(" <=="))
        {
            blocks.push((header, String::new()));
        } else if let Some((_, body)) = blocks.last_mut() {
            body.push_str(line);
            body.push('\n');
        }
    }
    blocks
}

/// The `cgroup` part → pid → unit. Each file follows a
/// `==> /proc/<pid>/cgroup <==` header.
fn parse_guest_cgroups(text: &str) -> HashMap<u32, String> {
    file_blocks(text)
        .into_iter()
        .filter_map(|(path, body)| {
            let pid = path
                .strip_prefix("/proc/")?
                .strip_suffix("/cgroup")?
                .parse()
                .ok()?;
            Some((pid, unit_from_cgroup(&body)?))
        })
        .collect()
}

/// The units part → runner unit (its cgroup path, as [`unit_placement`] keys
/// it) → `usage_usec`. Each file follows a `==> /sys/fs/cgroup/…/cpu.stat <==`
/// header, read below the unified hierarchy's mount: `/sys/fs/cgroup`, or
/// `/sys/fs/cgroup/unified` on a hybrid host, which also lists a unit under
/// its v1 hierarchies, where it carries no `usage_usec`. A runner-named
/// cgroup that is not a system unit ([`runner_unit_path`]) is not read — any
/// user can make one — and no two units share a path.
fn parse_guest_unit_usage(text: &str) -> HashMap<String, u64> {
    let mut out = HashMap::new();
    for (header, body) in file_blocks(text) {
        let Some(path) = header.strip_suffix("/cpu.stat").and_then(|dir| {
            dir.strip_prefix("/sys/fs/cgroup/unified")
                .or_else(|| dir.strip_prefix("/sys/fs/cgroup"))
        }) else {
            continue;
        };
        if runner_unit_path(path) != Some(path) {
            continue;
        }
        if let Some(usage) = parse_usage_usec(&body) {
            out.insert(path.to_string(), usage);
        }
    }
    out
}

/// Parse one census section into a reading, or say why it is unusable: no
/// page size, no `cpu` line, a process-table or `cgroup` read that did not
/// run whole ([`guest_read_step`]), a process-table read that failed for any
/// reason but a process's exit or whose failures are unknown
/// ([`guest_stat_read_failure`]), a process table with a line that is no
/// whole `stat` line ([`guest_stat_files`]), or a `/proc` that hides processes
/// or whose mount line is missing ([`proc_mount_hidepid`]). A unit read that
/// did not run whole only forgoes the unit figures.
///
/// Everything but the processes is read from the header ahead of
/// [`GUEST_PROCS_MARKER`], which no process writes, and from the markers.
/// Each part is split off at a line that is exactly its marker
/// ([`split_at_marker_line`]), so the text a process or a user shapes —
/// a `comm`, a cgroup path — is read as what it is, inside its own file,
/// never as structure ([`GUEST_CENSUS_SCRIPT`]).
fn parse_guest_section(section: &str) -> Result<CpuTimeTick, String> {
    // From the outside in: the header ahead of the table, and the parts after
    // it, hold no line a process wrote, so the table's marker is the FIRST of
    // its kind and the later parts' markers the LAST.
    let (header, rest) = split_at_marker_line(section, GUEST_PROCS_MARKER, MarkerLine::First)
        .ok_or("the section was cut short before its process-table read")?;
    let (procs, rest) = split_at_marker_line(rest, GUEST_CGROUP_MARKER, MarkerLine::Last)
        .ok_or("the section was cut short before its cgroup read")?;
    let (cgroup_part, unit_part) =
        split_at_marker_line(rest, GUEST_UNIT_MARKER, MarkerLine::Last).unwrap_or((rest, ""));
    guest_read_step(procs, "process-table")?;
    if let Some(failure) = guest_stat_read_failure(procs)? {
        return Err(format!("a process-table read failed: {failure}"));
    }
    guest_read_step(cgroup_part, "cgroup")?;
    refuse_hidden_processes(header)?;
    let mut lines = header.lines().map(str::trim).filter(|l| !l.is_empty());
    let page_size: u64 = lines
        .next()
        .and_then(|l| l.parse().ok())
        .ok_or("no page size")?;
    // `USER_HZ` is optional: a guest whose `getconf` lacks it goes straight to
    // the `cpu` line.
    let next = lines.next().ok_or("no cpu line")?;
    let (clk_tck, cpu_line) = match next.parse::<u64>() {
        Ok(hz) => (
            Some(hz).filter(|h| *h > 0),
            lines.next().ok_or("no cpu line")?,
        ),
        Err(_) => (None, next),
    };
    let total_jiffies = parse_total_jiffies(cpu_line).ok_or("no readable aggregate cpu line")?;
    let boot_time = lines.find_map(parse_btime);
    let stats = guest_stat_files(procs)?;
    let unit_usage_usec = if guest_read_step(unit_part, "unit").is_ok() {
        parse_guest_unit_usage(unit_part)
    } else {
        HashMap::new()
    };
    Ok(CpuTimeTick {
        read_at: Instant::now(),
        page_size,
        clk_tck,
        boot_time,
        total_jiffies,
        stats,
        units: parse_guest_cgroups(cgroup_part),
        unit_usage_usec,
    })
}

/// The `wsl` lane's census state.
#[derive(Debug, Default)]
pub(crate) struct GuestCensus {
    /// The previous reading, the baseline of the next interval.
    cumulative: CpuTimeCensus,
    /// Outlives a dropped baseline ([`guest_workloads_in`]), so a refusal
    /// interleaved with missing sections still warns once per interval.
    refusal: RefusalWarning,
}

impl GuestCensus {
    /// Aggregate one census section. `None` when the section is unusable — the
    /// lane then publishes no census, never a fabricated one, and says why in
    /// a warning rate-limited by [`RefusalWarning`] — and the previous reading
    /// stays the baseline, so the next interval spans the skipped tick; past
    /// [`max_cpu_interval`] it is a first tick instead.
    pub(crate) fn take(&mut self, section: &str) -> Option<Vec<WorkloadEntry>> {
        let tick = match parse_guest_section(section) {
            Ok(tick) => {
                let now = std::time::Instant::now();
                if let RefusalLog::Recovered { quiet } = self.refusal.read_whole(now) {
                    tracing::info!(
                        "fleet::workload_census: WSL guest census reads the process table \
                         again{}",
                        recovery_note(quiet)
                    );
                }
                tick
            }
            Err(why) => {
                if self.refusal.refused(std::time::Instant::now()) == RefusalLog::Warn {
                    tracing::warn!(
                        "fleet::workload_census: WSL guest census refused this tick, so the wsl \
                         lane carries no workloads: {why} (repeated at most every {} min while \
                         refusals recur)",
                        REFUSAL_WARN_EVERY.as_secs() / 60
                    );
                }
                return None;
            }
        };
        self.cumulative.take(tick, None)
    }

    /// Drop the baseline, so the next section is a first tick: the census was
    /// off, or the probe brought no section. The refusal warning's state is
    /// kept.
    fn forget_baseline(&mut self) {
        self.cumulative = CpuTimeCensus::default();
    }
}

/// The `wsl` lane's census from its probe's census section, or `None` when the
/// census is off or the section is missing / unusable.
#[cfg_attr(not(windows), allow(dead_code))]
pub(crate) fn guest_workloads(section: Option<&str>) -> Option<Vec<WorkloadEntry>> {
    static STATE: std::sync::Mutex<Option<GuestCensus>> = std::sync::Mutex::new(None);
    let mut slot = STATE.lock().unwrap_or_else(|e| e.into_inner());
    guest_workloads_in(&mut slot, section.filter(|_| census_enabled()))
}

/// [`guest_workloads`] over its state: `None` for `section` is a census that
/// is off or a probe that brought no section, which drops the baseline — so
/// switching back on starts with a `null`-CPU tick rather than a CPU figure
/// averaged over the dark period — but never the refusal warning's state.
fn guest_workloads_in(
    slot: &mut Option<GuestCensus>,
    section: Option<&str>,
) -> Option<Vec<WorkloadEntry>> {
    let Some(section) = section else {
        if let Some(census) = slot.as_mut() {
            census.forget_baseline();
        }
        return None;
    };
    slot.get_or_insert_with(GuestCensus::default).take(section)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn view<'a>(exe: &'a str, chain: &[&'a str], unit: Option<&'a str>) -> ProcView<'a> {
        ProcView {
            exe,
            parent_chain: chain.to_vec(),
            unit,
            ci_worker_present: false,
        }
    }

    fn rec(pid: u32, ppid: u32, name: &str, unit: Option<&str>, cpu: f64, rss: u64) -> ProcRecord {
        ProcRecord {
            pid,
            ppid: (ppid != 0).then_some(ppid),
            name: normalize_exe_name(name),
            unit: unit.map(str::to_string),
            cpu_pct: Some(cpu),
            rss_bytes: Some(rss),
            kernel_thread: false,
        }
    }

    fn no_units() -> UnitCpu {
        UnitCpu::default()
    }

    fn unit_share(unit: &str, share: f64) -> UnitCpu {
        UnitCpu {
            share: HashMap::from([(unit.to_string(), share)]),
            busy_before: HashSet::new(),
        }
    }

    #[test]
    fn the_vocabulary_is_exactly_coords() {
        let names: Vec<&str> = WorkloadClass::ALL.iter().map(|c| c.as_str()).collect();
        assert_eq!(
            names,
            [
                "claude_session",
                "gh_actions_job",
                "gh_actions_runner_idle",
                "cargo_build",
                "qontinui_runner",
                "supervisor",
                "docker",
                "wsl_vm",
                "gpu_inference",
                "browser",
                "other",
            ]
        );
        assert_eq!(WORKLOAD_CLASS_VOCAB_VERSION, 1);
    }

    #[test]
    fn names_normalize_across_platforms() {
        assert_eq!(normalize_exe_name("Runner.Worker.exe"), "runner.worker");
        assert_eq!(normalize_exe_name("Runner.Worker"), "runner.worker");
        assert_eq!(normalize_exe_name("claude.exe"), "claude");
        assert_eq!(normalize_exe_name("Google Chrome"), "google chrome");
    }

    #[test]
    fn classifier_table() {
        use WorkloadClass::*;
        let cases: &[(&str, &[&str], Option<&str>, WorkloadClass)] = &[
            (
                "claude",
                &["qontinui-runner", "systemd"],
                None,
                ClaudeSession,
            ),
            ("bash", &["claude", "qontinui-runner"], None, ClaudeSession),
            ("cargo", &["bash", "claude"], None, CargoBuild),
            ("rustc", &["cargo", "bash"], None, CargoBuild),
            ("cc", &["build-script-bu", "cargo"], None, CargoBuild),
            ("ld", &["cc", "rustc", "cargo"], None, CargoBuild),
            ("cargo-nextest", &["bash"], None, CargoBuild),
            ("qontinui-runner", &["systemd"], None, QontinuiRunner),
            ("bash", &["qontinui-runner"], None, QontinuiRunner),
            ("qontinui-superv", &["systemd"], None, Supervisor),
            (
                "qontinui-runner",
                &["qontinui-superv"],
                None,
                QontinuiRunner,
            ),
            ("dockerd", &["systemd"], None, Docker),
            ("containerd-shim", &["systemd"], None, Docker),
            ("com.docker.backend", &["explorer"], None, Docker),
            ("postgres", &["containerd-shim"], None, Docker),
            ("vmmemwsl", &["system"], None, WslVm),
            ("wslhost", &["explorer"], None, WslVm),
            ("llama-server", &["containerd-shim"], None, GpuInference),
            ("ollama", &["systemd"], None, GpuInference),
            ("chrome", &["chrome", "explorer"], None, Browser),
            ("msedge", &["explorer"], None, Browser),
            ("headless_shell", &["node", "claude"], None, Browser),
            ("firefox", &["systemd"], None, Browser),
            ("python3", &["systemd"], None, Other),
            ("sshd", &["systemd"], Some("ssh.service"), Other),
            // Unit fallback: a daemon re-parented to init inside its service.
            ("sh", &["systemd"], Some("docker.service"), Docker),
            (
                "sh",
                &["systemd"],
                Some("qontinui-runner.service"),
                QontinuiRunner,
            ),
            // The chain wins over the unit: Claude sessions live in the
            // runner's service cgroup.
            (
                "bash",
                &["claude", "qontinui-runner"],
                Some("qontinui-runner.service"),
                ClaudeSession,
            ),
        ];
        for (exe, chain, unit, want) in cases {
            assert_eq!(
                classify(&view(exe, chain, *unit)),
                *want,
                "{exe} under {chain:?} in {unit:?}"
            );
        }
    }

    #[test]
    fn ci_owns_everything_inside_it() {
        use WorkloadClass::*;
        let unit = Some("actions.runner.qontinui-qontinui-coord.merytshost-1.service");
        // A worker anywhere in the lineage is a job.
        assert_eq!(
            classify(&view("runner.worker", &["runner.listener"], unit)),
            GhActionsJob
        );
        assert_eq!(
            classify(&view(
                "cargo",
                &["bash", "runner.worker", "runner.listener"],
                None
            )),
            GhActionsJob,
            "a build a job runs is CI load, not a local build"
        );
        // Listener alone: idle, by unit or by name.
        assert_eq!(
            classify(&view("runner.listener", &["runsvc.sh"], unit)),
            GhActionsRunnerIdle
        );
        assert_eq!(
            classify(&view("runsvc.sh", &["systemd"], unit)),
            GhActionsRunnerIdle
        );
        assert_eq!(
            classify(&view("runner.listener", &["explorer"], None)),
            GhActionsRunnerIdle
        );
        // Same runner with a worker present: the whole unit is busy.
        let mut busy = view("runner.listener", &["runsvc.sh"], unit);
        busy.ci_worker_present = true;
        assert_eq!(classify(&busy), GhActionsJob);
        let mut reparented = view("cargo", &["systemd"], unit);
        reparented.ci_worker_present = true;
        assert_eq!(classify(&reparented), GhActionsJob);
    }

    /// A container a job starts is the job's load wherever the table can tell
    /// — its shim under the worker, or in the busy runner's unit — and stays
    /// `docker` when only the system daemon's tree holds it.
    #[test]
    fn containers_a_job_runs_are_the_jobs() {
        use WorkloadClass::*;
        assert_eq!(
            classify(&view(
                "postgres",
                &["containerd-shim", "podman", "bash", "runner.worker"],
                None
            )),
            GhActionsJob
        );
        let unit = Some("actions.runner.o-r.host-1.service");
        let mut in_unit = view("postgres", &["containerd-shim", "systemd"], unit);
        in_unit.ci_worker_present = true;
        assert_eq!(classify(&in_unit), GhActionsJob);
        assert_eq!(
            classify(&view(
                "postgres",
                &["containerd-shim", "systemd"],
                Some("docker-abc.scope")
            )),
            Docker,
            "a system dockerd container has nothing argv-free tying it to the job"
        );
    }

    #[test]
    fn census_derives_runner_busyness_from_the_table() {
        let busy_unit = "actions.runner.o-r.host-1.service";
        let idle_unit = "actions.runner.o-r.host-2.service";
        let table = vec![
            rec(1, 0, "systemd", None, 0.0, 1),
            rec(10, 1, "runsvc.sh", Some(busy_unit), 0.0, 1),
            rec(11, 10, "Runner.Listener", Some(busy_unit), 1.0, 1),
            rec(12, 11, "Runner.Worker", Some(busy_unit), 1.0, 1),
            rec(13, 12, "cargo", Some(busy_unit), 30.0, 1),
            rec(20, 1, "runsvc.sh", Some(idle_unit), 0.0, 1),
            rec(21, 20, "Runner.Listener", Some(idle_unit), 0.5, 1),
            // Windows/macOS shape: no unit, the listener's child decides.
            rec(30, 1, "Runner.Listener.exe", None, 0.5, 1),
            rec(31, 30, "Runner.Worker.exe", None, 2.0, 1),
            rec(40, 1, "Runner.Listener.exe", None, 0.5, 1),
        ];
        let out = census(&table, true, None, &no_units());
        let get = |c: &str| out.iter().find(|e| e.class == c).cloned();
        let job = get("gh_actions_job").expect("job class");
        assert_eq!(
            job.proc_count,
            Some(6),
            "busy unit's 4 + the busy Windows pair"
        );
        assert_eq!(job.root_count, Some(2), "one per Runner.Worker");
        let idle = get("gh_actions_runner_idle").expect("idle class");
        assert_eq!(idle.proc_count, Some(3));
        assert_eq!(idle.root_count, None, "an idle runner has no root to count");
        assert_eq!(get("other").expect("systemd").proc_count, Some(1));
    }

    /// `root_count` reconciles against the session ledger: one per Claude
    /// Code process with no Claude Code ancestor, however many processes each
    /// session runs.
    #[test]
    fn claude_roots_count_sessions_not_processes() {
        let table = vec![
            rec(1, 0, "systemd", None, 0.0, 1),
            rec(2, 1, "qontinui-runner", None, 0.0, 1),
            rec(3, 2, "claude", None, 1.0, 1),
            rec(4, 3, "bash", None, 1.0, 1),
            rec(5, 4, "node", None, 1.0, 1),
            // A nested `claude -p` a session runs is that session's, not a root.
            rec(6, 4, "claude", None, 1.0, 1),
            rec(7, 2, "claude", None, 1.0, 1),
        ];
        let out = census(&table, true, None, &no_units());
        let claude = out
            .iter()
            .find(|e| e.class == "claude_session")
            .expect("claude");
        assert_eq!(claude.proc_count, Some(5));
        assert_eq!(claude.root_count, Some(2));
        let runner = out
            .iter()
            .find(|e| e.class == "qontinui_runner")
            .expect("runner");
        assert_eq!(runner.root_count, None);
    }

    #[test]
    fn kernel_threads_count_cpu_but_not_processes() {
        let mut kworker = rec(3, 2, "kworker/0:1", None, 4.0, 0);
        kworker.kernel_thread = true;
        let mut kthreadd = rec(2, 0, "kthreadd", None, 0.0, 0);
        kthreadd.kernel_thread = true;
        let table = vec![kthreadd, kworker, rec(10, 1, "python3", None, 1.0, 5)];
        let out = census(&table, true, None, &no_units());
        let other = out.iter().find(|e| e.class == "other").expect("other");
        assert_eq!(
            other.proc_count,
            Some(1),
            "kernel threads are no workload process"
        );
        assert_eq!(other.cpu_pct, Some(5.0), "but their CPU time is still load");
    }

    /// A runner unit's cgroup figure covers children that exited inside the
    /// tick; the class gets the larger of it and its live processes' sum.
    #[test]
    fn a_runner_units_cgroup_figure_covers_exited_children() {
        let unit = "actions.runner.o-r.host-1.service";
        let table = vec![
            rec(11, 1, "Runner.Listener", Some(unit), 1.0, 1),
            rec(12, 11, "Runner.Worker", Some(unit), 9.0, 1),
        ];
        let out = census(&table, true, None, &unit_share(unit, 60.0));
        let job = out
            .iter()
            .find(|e| e.class == "gh_actions_job")
            .expect("job");
        assert_eq!(job.cpu_pct, Some(60.0));
        // Never below what the processes themselves measured.
        let out = census(&table, true, None, &unit_share(unit, 4.0));
        assert_eq!(
            out.iter()
                .find(|e| e.class == "gh_actions_job")
                .and_then(|e| e.cpu_pct),
            Some(10.0)
        );
        // A unit whose processes span classes cannot place its surplus.
        let mixed_unit = "qontinui-runner.service";
        let mixed = vec![
            rec(2, 1, "qontinui-runner", Some(mixed_unit), 1.0, 1),
            rec(3, 2, "claude", Some(mixed_unit), 1.0, 1),
        ];
        let out = census(&mixed, true, None, &unit_share(mixed_unit, 50.0));
        let total: f64 = out.iter().filter_map(|e| e.cpu_pct).sum();
        assert_eq!(total, 2.0);
    }

    /// A job that ended inside the interval leaves an idle listener behind;
    /// its exited children's CPU is still the job's, never idle overhead.
    #[test]
    fn an_idle_units_surplus_is_a_jobs_when_a_job_ran_in_the_interval() {
        let unit = "actions.runner.o-r.host-1.service";
        let idle = vec![rec(11, 1, "Runner.Listener", Some(unit), 0.1, 1)];
        let class_cpu = |out: &[WorkloadEntry], c: &str| {
            out.iter().find(|e| e.class == c).and_then(|e| e.cpu_pct)
        };

        // The unit had a worker on the previous tick: even a small surplus is
        // the job's tail.
        let mut after_job = unit_share(unit, 0.4);
        after_job.busy_before.insert(unit.to_string());
        let out = census(&idle, true, None, &after_job);
        assert_eq!(class_cpu(&out, "gh_actions_job"), Some(0.3));
        assert_eq!(class_cpu(&out, "gh_actions_runner_idle"), Some(0.1));
        let job = out
            .iter()
            .find(|e| e.class == "gh_actions_job")
            .expect("job");
        assert_eq!(
            job.proc_count,
            Some(0),
            "no job process is alive at the reading"
        );

        // No worker seen at either end, but more than a listener spends: a
        // job started and finished inside the interval.
        let out = census(&idle, true, None, &unit_share(unit, 25.1));
        assert_eq!(class_cpu(&out, "gh_actions_job"), Some(25.0));
        assert_eq!(class_cpu(&out, "gh_actions_runner_idle"), Some(0.1));

        // Listener overhead stays idle.
        let out = census(&idle, true, None, &unit_share(unit, 0.3));
        assert_eq!(class_cpu(&out, "gh_actions_job"), None);
        assert_eq!(class_cpu(&out, "gh_actions_runner_idle"), Some(0.3));
    }

    /// The previous tick's busyness is carried by the accounting itself.
    #[test]
    fn the_guest_census_remembers_which_units_ran_a_job() {
        let unit = "actions.runner.o-r.spaceship-1.service";
        let cg = |pids: &[u32]| {
            pids.iter()
                .map(|p| format!("==> /proc/{p}/cgroup <==\n0::/system.slice/{unit}\n\n"))
                .collect::<String>()
        };
        let usage = |usec: u64| {
            format!("==> /sys/fs/cgroup/system.slice/{unit}/cpu.stat <==\nusage_usec {usec}\n")
        };
        let mut g = GuestCensus::default();
        g.take(&guest_section(
            [0, 0, 0, 1000, 0, 0, 0, 0],
            &[
                (1, 0, "init", 0, 1),
                (2, 1, "Runner.Listener", 10, 2),
                (3, 2, "Runner.Worker", 0, 3),
            ],
            &cg(&[2, 3]),
            &usage(1_000_000),
        ))
        .expect("first tick");
        g.take(&guest_section(
            [100, 0, 0, 1900, 0, 0, 0, 0],
            &[
                (1, 0, "init", 0, 1),
                (2, 1, "Runner.Listener", 10, 2),
                (3, 2, "Runner.Worker", 100, 3),
            ],
            &cg(&[2, 3]),
            &usage(2_000_000),
        ))
        .expect("busy tick");
        // The worker exited inside this interval; the unit's cgroup kept the
        // 3 jiffies it burned before going.
        let third = g
            .take(&guest_section(
                [103, 0, 0, 2897, 0, 0, 0, 0],
                &[(1, 0, "init", 0, 1), (2, 1, "Runner.Listener", 10, 2)],
                &cg(&[2]),
                &usage(2_030_000),
            ))
            .expect("third tick");
        let job = third
            .iter()
            .find(|e| e.class == "gh_actions_job")
            .expect("job tail");
        assert_eq!(job.cpu_pct, Some(0.3));
        let idle = third
            .iter()
            .find(|e| e.class == "gh_actions_runner_idle")
            .expect("idle");
        assert_eq!(idle.cpu_pct, Some(0.0));
    }

    /// A rebooted guest restarts every counter — its new jiffy total can even
    /// exceed the old one — so a changed `btime` drops every baseline.
    #[test]
    fn a_rebooted_guest_starts_over_with_unknown_cpu() {
        let procs: &[(u32, u32, &str, u64, u64)] =
            &[(1, 0, "init", 0, 1), (50, 1, "rustc", 10, 100)];
        let mut g = GuestCensus::default();
        g.take(&guest_section([0, 0, 0, 1000, 0, 0, 0, 0], procs, "", ""))
            .expect("first tick");
        let rebooted = guest_section(
            [500, 0, 0, 5000, 0, 0, 0, 0],
            &[(1, 0, "init", 0, 1), (50, 1, "rustc", 400, 100)],
            "",
            "",
        )
        .replacen("btime 1700000000", "btime 1700009999", 1);
        let after = g.take(&rebooted).expect("tick after reboot");
        assert!(after.iter().all(|e| e.cpu_pct.is_none()), "{after:?}");
        // The reading after that diffs against the new boot only.
        let next = g
            .take(
                &guest_section(
                    [600, 0, 0, 5900, 0, 0, 0, 0],
                    &[(1, 0, "init", 0, 1), (50, 1, "rustc", 500, 100)],
                    "",
                    "",
                )
                .replacen("btime 1700000000", "btime 1700009999", 1),
            )
            .expect("second tick of the new boot");
        let build = next
            .iter()
            .find(|e| e.class == "cargo_build")
            .expect("build");
        assert_eq!(build.cpu_pct, Some(10.0));
    }

    #[test]
    fn btime_parses_from_its_own_line_only() {
        assert_eq!(parse_btime("btime 1700000000"), Some(1_700_000_000));
        assert_eq!(parse_btime("cpu  1 2 3"), None);
        assert_eq!(parse_btime("btime x"), None);
    }

    /// Where an npm Claude Code runs as `node`, a census with no native root
    /// says "unknown", never "no session"; a native root is counted as ever.
    #[test]
    fn sessions_are_unknown_without_a_native_claude_root() {
        // An npm session: `node` with a shell under it. Nothing says Claude.
        let npm = vec![
            rec(10, 1, "node.exe", None, 3.0, 100),
            rec(11, 10, "bash.exe", None, 1.0, 10),
        ];
        let mut out = census(&npm, true, None, &no_units());
        claude_sessions_unknown_without_native_root(&mut out);
        let claude = &out[0];
        assert_eq!(
            claude.class, "claude_session",
            "kept in vocabulary order: {out:?}"
        );
        assert_eq!(
            claude.root_count, None,
            "never 0 while a session may be running"
        );
        assert_eq!(claude.cpu_pct, None);
        assert_eq!(claude.proc_count, None, "unmeasured, never 0");
        assert_eq!(claude.rss_bytes, None, "unmeasured, never 0");
        assert_eq!(
            out.iter().filter(|e| e.class == "claude_session").count(),
            1
        );
        let v = serde_json::to_value(&out).expect("serializes");
        for field in ["cpu_pct", "root_count", "proc_count", "rss_bytes"] {
            assert!(
                v[0][field].is_null(),
                "{field} is UNKNOWN: null on the wire, never 0"
            );
        }
        // The measured `other` beside it still sends integers.
        let other = v
            .as_array()
            .expect("array")
            .iter()
            .find(|e| e["class"] == "other")
            .expect("other");
        assert_eq!(other["proc_count"], serde_json::json!(2));
        assert_eq!(other["rss_bytes"], serde_json::json!(110));

        // A native root is measured as everywhere else.
        let native = vec![
            rec(20, 1, "claude.exe", None, 2.0, 50),
            rec(21, 20, "git.exe", None, 1.0, 5),
        ];
        let mut out = census(&native, true, None, &no_units());
        let before = out.clone();
        claude_sessions_unknown_without_native_root(&mut out);
        assert_eq!(out, before);
        assert_eq!(out[0].root_count, Some(1));
        assert_eq!(out[0].cpu_pct, Some(3.0));
    }

    #[test]
    fn other_is_always_reported_with_its_share() {
        let table = vec![
            rec(1, 0, "init", None, 2.0, 100),
            rec(2, 1, "claude", None, 10.0, 1000),
            rec(3, 1, "mystery-daemon", None, 40.0, 5000),
        ];
        let out = census(&table, true, None, &no_units());
        let other = out.iter().find(|e| e.class == "other").expect("other");
        assert_eq!(other.proc_count, Some(2));
        assert_eq!(other.cpu_pct, Some(42.0));
        assert_eq!(other.rss_bytes, Some(5100));
        let claude = out
            .iter()
            .find(|e| e.class == "claude_session")
            .expect("claude");
        assert_eq!(claude.cpu_pct, Some(10.0));
        // Empty classes are not listed at all.
        assert_eq!(out.len(), 2);
    }

    #[test]
    fn the_first_tick_is_unknown_cpu_not_zero() {
        let table = vec![rec(1, 0, "claude", None, 0.0, 10)];
        let out = census(&table, false, None, &no_units());
        assert_eq!(out[0].cpu_pct, None);
        let v = serde_json::to_value(&out).expect("serializes");
        assert!(
            v[0]["cpu_pct"].is_null(),
            "UNKNOWN is null on the wire, never 0"
        );
    }

    #[test]
    fn the_wire_shape_is_coords() {
        let out = census(
            &[rec(1, 0, "cargo", None, 12.346, 7)],
            true,
            None,
            &no_units(),
        );
        let v = serde_json::to_value(&out).expect("serializes");
        let obj = v[0].as_object().expect("object");
        let mut keys: Vec<&str> = obj.keys().map(String::as_str).collect();
        keys.sort_unstable();
        assert_eq!(
            keys,
            [
                "class",
                "cpu_pct",
                "gpu_mem_bytes",
                "proc_count",
                "root_count",
                "rss_bytes"
            ]
        );
        assert_eq!(v[0]["class"], "cargo_build");
        assert_eq!(v[0]["cpu_pct"], 12.35);
        assert!(
            v[0]["gpu_mem_bytes"].is_null(),
            "no VRAM measurement is UNKNOWN"
        );
        assert!(v[0]["root_count"].is_null(), "a build has no root to count");
        assert!(
            v[0]["proc_count"].is_u64(),
            "a measured count is a JSON integer"
        );
        assert_eq!(v[0]["proc_count"], 1);
        assert!(
            v[0]["rss_bytes"].is_u64(),
            "measured memory is a JSON integer"
        );
        assert_eq!(v[0]["rss_bytes"], 7);
    }

    #[test]
    fn a_vram_measurement_fills_every_class_including_zero() {
        let table = vec![
            rec(1, 0, "llama-server", None, 1.0, 1),
            rec(2, 0, "claude", None, 1.0, 1),
        ];
        let vram = VramByPid {
            by_pid: HashMap::from([(1, 8_000_000_000u64)]),
            complete: true,
        };
        let out = census(&table, true, Some(&vram), &no_units());
        let by = |c: &str| {
            out.iter()
                .find(|e| e.class == c)
                .and_then(|e| e.gpu_mem_bytes)
        };
        assert_eq!(by("gpu_inference"), Some(8_000_000_000));
        assert_eq!(by("claude_session"), Some(0), "measured, and none");
    }

    /// A partial VRAM reading cannot say that a process it does not list holds
    /// none: a class with such a member publishes `null`, never `0`, while a
    /// class whose members it all lists publishes their sum.
    #[test]
    fn a_partial_vram_reading_nulls_every_class_it_does_not_cover() {
        let table = vec![
            rec(1, 0, "llama-server", None, 1.0, 1),
            rec(2, 0, "claude", None, 1.0, 1),
        ];
        let vram = VramByPid {
            by_pid: HashMap::from([(1, 8_000_000_000u64)]),
            complete: false,
        };
        let out = census(&table, true, Some(&vram), &no_units());
        let by = |c: &str| {
            out.iter()
                .find(|e| e.class == c)
                .and_then(|e| e.gpu_mem_bytes)
        };
        assert_eq!(by("gpu_inference"), Some(8_000_000_000));
        assert_eq!(by("claude_session"), None, "not covered: UNKNOWN, never 0");
    }

    /// A switched-off census takes no VRAM reading at all (the GPU axes ride
    /// the census's off-switches) and drops its state.
    #[test]
    fn a_switched_off_census_takes_no_vram_reading() {
        let reading = vram_if_enabled(false, || {
            panic!("the VRAM reading must not be taken while the census is off")
        });
        assert_eq!(reading, None);
        assert_eq!(
            vram_if_enabled(true, || Some(HashMap::from([(7, 1)]))),
            Some(HashMap::from([(7, 1)]))
        );
        let mut slot = Some(HostCensus::new());
        assert!(host_workloads_in(&mut slot, false, None).is_none());
        assert!(slot.is_none(), "switching off drops the census state");
    }

    /// The host lane's wiring: a measured `--query-compute-apps` map reaches
    /// `gpu_mem_bytes` as a COMPLETE reading — the class holding the measured
    /// pid publishes its bytes, every other measured class a `0` — while no
    /// reading publishes `null` on every class, never `0`.
    ///
    /// On Windows and macOS a host with no native `claude` root carries an
    /// all-`null` `claude_session` placeholder (`proc_count: null`, see
    /// `claude_sessions_unknown_without_native_root`); it is no measured class,
    /// so the measured arm skips it.
    #[test]
    fn the_host_census_publishes_a_measured_vram_map_and_nulls_an_unmeasured_one() {
        const BYTES: u64 = 3 * 1024 * 1024 * 1024;
        let me = std::process::id();
        let supported = cfg!(any(target_os = "linux", target_os = "macos", windows));

        let mut slot = None;
        let measured = host_workloads_in(&mut slot, true, Some(HashMap::from([(me, BYTES)])));
        if !supported {
            assert!(measured.is_none(), "the stub takes no census");
            return;
        }
        let measured = measured.expect("first tick");
        let filled: Vec<Option<u64>> = measured
            .iter()
            .filter(|e| e.proc_count.is_some())
            .map(|e| e.gpu_mem_bytes)
            .collect();
        assert!(!filled.is_empty());
        assert!(
            filled.iter().all(Option::is_some),
            "a complete reading leaves no measured class UNKNOWN: {filled:?}"
        );
        assert_eq!(
            filled.iter().filter(|b| **b == Some(BYTES)).count(),
            1,
            "exactly the class holding this process carries its VRAM: {filled:?}"
        );
        assert_eq!(
            filled.iter().flatten().sum::<u64>(),
            BYTES,
            "every other measured class is a measured 0"
        );

        let unmeasured = host_workloads_in(&mut slot, true, None).expect("second tick");
        assert!(
            unmeasured.iter().all(|e| e.gpu_mem_bytes.is_none()),
            "no reading is UNKNOWN on every class, never 0"
        );
        let v = serde_json::to_value(&unmeasured).expect("serializes");
        assert!(v[0]["gpu_mem_bytes"].is_null(), "null on the wire");
    }

    /// `host_workloads` takes the VRAM reading only through the gate: the
    /// reading has exactly one production call site, inside
    /// `vram_if_enabled(enabled, ...)`, where `enabled` is `census_enabled()`.
    /// Mutation: call `measure_vram_by_pid()` directly in `host_workloads`.
    #[test]
    fn host_workloads_takes_the_vram_reading_only_through_the_census_gate() {
        const SRC: &str = include_str!("workload_census.rs");
        let prod = SRC
            .split_once("\n#[cfg(test)]\nmod tests")
            .map_or(SRC, |(a, _)| a);
        let (_, body) = prod
            .split_once("pub(crate) fn host_workloads()")
            .expect("host_workloads is defined");
        let (body, _) = body.split_once("\n}\n").expect("host_workloads ends");
        assert!(body.contains("let enabled = census_enabled();"));
        let gated = body
            .split_once("vram_if_enabled(")
            .expect("the reading goes through vram_if_enabled")
            .1;
        assert!(gated.trim_start().starts_with("enabled,"));
        assert_eq!(
            prod.matches("measure_vram_by_pid,").count(),
            1,
            "the VRAM reading is handed to the gate at exactly one site"
        );
        assert!(
            !prod.contains("measure_vram_by_pid()"),
            "nothing in this module takes the reading outside the gate"
        );
    }

    #[test]
    fn a_compute_apps_reading_is_complete_and_no_reading_stays_unknown() {
        assert_eq!(vram_reading(None), None);
        let r = vram_reading(Some(HashMap::from([(7, 1)]))).expect("a reading");
        assert!(
            r.complete,
            "--query-compute-apps lists every compute process"
        );
        assert_eq!(r.by_pid, HashMap::from([(7, 1)]));
    }

    /// Only a process's exit drops it from a tick. Any other failed `stat`
    /// read makes the whole tick no census: dropping that process would make
    /// it "first seen" next tick and pour its lifetime's CPU into one interval.
    #[test]
    fn a_stat_read_that_fails_but_not_by_exit_is_no_tick() {
        use std::io::{Error, ErrorKind};
        let line = || {
            (
                1,
                Ok(b"1 (init) S 0 1 1 0 -1 0 0 0 0 0 5 5 0 0 20 0 1 0 1 1000 10\n".to_vec()),
            )
        };

        let exited = proc_stats_whole([
            line(),
            (2, Err(Error::from(ErrorKind::NotFound))),
            (3, Err(Error::from_raw_os_error(ESRCH))),
        ])
        .expect("an exit is not a failure");
        assert_eq!(exited.len(), 1);
        assert_eq!(exited[0].pid, 1);

        // A read error that is not an exit: the table is partial, so it is no
        // table, wherever it falls. These are built from the kind, because a
        // raw OS error number is per-platform (on Windows 13 is
        // ERROR_INVALID_DATA, not EACCES).
        assert!(proc_stats_whole([(5, Err(Error::from(ErrorKind::Other))), line()]).is_err());
        let why = proc_stats_whole([line(), (42, Err(Error::from(ErrorKind::PermissionDenied)))])
            .expect_err("a permission refusal is no table");
        // The refusal names the pid and the errno kind, for its warning.
        assert!(why.contains("/proc/42/stat"), "{why}");
        assert!(why.contains("PermissionDenied"), "{why}");

        // On unix, also the shape `std::fs::read` really returns there: a raw
        // errno that is not `ESRCH`. EMFILE (24), EIO (5) and EACCES (13).
        if cfg!(unix) {
            assert!(proc_stats_whole([line(), (4, Err(Error::from_raw_os_error(24)))]).is_err());
            assert!(proc_stats_whole([(5, Err(Error::from_raw_os_error(5))), line()]).is_err());
            let why = proc_stats_whole([line(), (42, Err(Error::from_raw_os_error(13)))])
                .expect_err("EACCES is no table");
            assert!(why.contains("/proc/42/stat"), "{why}");
            assert!(why.contains("PermissionDenied"), "{why}");
        }
    }

    /// The refusal warning is not logged every tick: a refusal warns only when
    /// none has in the last [`REFUSAL_WARN_EVERY`], and a whole read says so
    /// only after a refusal that warned. The interval outlives a whole read,
    /// so refusals that come and go log no more than a lasting one does — and
    /// the recovery says how long a refusal after it goes unlogged, so its
    /// "reads again" is never silently contradicted: past that, the next
    /// refusal warns.
    #[test]
    fn a_lasting_refusal_warns_once_per_interval_not_per_tick() {
        use RefusalLog::{Quiet, Recovered, Warn};
        let t0 = std::time::Instant::now();
        let tick = Duration::from_secs(30);
        let mut w = RefusalWarning::default();
        assert_eq!(w.read_whole(t0), Quiet, "a whole read with no refusal");
        assert_eq!(w.refused(t0), Warn, "the first refusal warns");
        for n in 1..60 {
            assert_eq!(
                w.refused(t0 + tick * n),
                Quiet,
                "tick {n} of a lasting refusal"
            );
        }
        let t = t0 + REFUSAL_WARN_EVERY;
        assert_eq!(w.refused(t), Warn, "it warns again");
        assert_eq!(
            w.read_whole(t + REFUSAL_WARN_EVERY),
            Recovered {
                quiet: Duration::ZERO
            },
            "a recovery a whole interval on withholds nothing"
        );
        assert_eq!(w.read_whole(t + REFUSAL_WARN_EVERY + tick), Quiet);

        // Refused, whole, refused, whole, ... inside one interval: one
        // warning and one recovery, not one per refusal.
        let t1 = t0 + REFUSAL_WARN_EVERY * 3;
        let mut w = RefusalWarning::default();
        let mut log = Vec::new();
        for n in 0..60 {
            let now = t1 + tick * n;
            log.push(if n % 2 == 0 {
                w.refused(now)
            } else {
                w.read_whole(now)
            });
        }
        assert_eq!(log.iter().filter(|l| **l == Warn).count(), 1, "{log:?}");
        assert_eq!(
            log.iter().filter(|l| matches!(l, Recovered { .. })).count(),
            1,
            "{log:?}"
        );
        // The recovery says the refusals after it go unlogged until the
        // interval ends ...
        let quiet = REFUSAL_WARN_EVERY - tick;
        assert_eq!(&log[..2], [Warn, Recovered { quiet }], "{log:?}");
        assert_eq!(
            recovery_note(quiet),
            "; a refusal in the next 30 min is not logged"
        );
        assert_eq!(
            recovery_note(Duration::from_secs(1)),
            "; a refusal in the next 1 min is not logged"
        );
        assert_eq!(recovery_note(Duration::ZERO), "");
        // ... and when it does, the next refusal warns, and its recovery is
        // said: no refusal is unlogged past what a recovery line announced.
        let t2 = t1 + tick + quiet;
        assert_eq!(t2, t1 + REFUSAL_WARN_EVERY);
        assert_eq!(w.refused(t2 - Duration::from_secs(1)), Quiet);
        assert_eq!(w.refused(t2), Warn);
        assert_eq!(w.refused(t2 + tick), Quiet);
        assert_eq!(
            w.read_whole(t2 + tick * 2),
            Recovered {
                quiet: REFUSAL_WARN_EVERY - tick * 2
            }
        );
    }

    /// `comm` is the kernel's bytes, not necessarily UTF-8. A process with a
    /// non-UTF-8 name is read with its name decoded lossily, never dropped
    /// from every tick.
    #[test]
    fn a_non_utf8_comm_is_read_not_dropped() {
        let mut bytes = b"7 (rus".to_vec();
        bytes.push(0xff);
        bytes.extend_from_slice(b"tc) S 1 7 7 0 -1 0 0 0 0 0 30 20 0 0 20 0 1 0 99 1000 4\n");
        let stats = proc_stats_whole([(7, Ok(bytes))]).expect("a readable table");
        assert_eq!(stats.len(), 1);
        assert_eq!(stats[0].pid, 7);
        assert_eq!(stats[0].comm, "rus\u{fffd}tc");
        assert_eq!(stats[0].cpu_ticks, Some(50));
    }

    /// The host lane reads each `stat` file whole, so a `comm` holding a
    /// newline is one process with that name — never a split line, and never
    /// the process its second half spells.
    #[test]
    fn a_comm_holding_a_newline_is_one_process_on_the_host_lane() {
        let bytes =
            b"5 (x\n9 (cargo) S 1 5 5 0 -1 0 0 0 0 0 30 20 0 0 20 0 1 0 99 1000 4\n".to_vec();
        let stats = proc_stats_whole([(5, Ok(bytes))]).expect("a readable table");
        assert_eq!(stats.len(), 1);
        assert_eq!(stats[0].pid, 5);
        assert_eq!(stats[0].comm, "x\n9 (cargo");
        assert_eq!(stats[0].cpu_ticks, Some(50));
    }

    #[test]
    fn a_baseline_is_stale_only_past_the_bound() {
        let t0 = Instant::now();
        let max = Duration::from_secs(108);
        assert!(
            !baseline_stale(t0, t0 + max, max),
            "the bound itself is measured"
        );
        assert!(baseline_stale(t0, t0 + max + Duration::from_secs(1), max));
        assert!(
            !baseline_stale(t0 + max, t0, max),
            "a clock read out of order is not stale"
        );
    }

    /// Two skipped ticks are still measured: the bound is three of the
    /// sampler's longest ticks, each its longest jittered sleep plus the
    /// sampler's own bounded work. The expected value is written out here
    /// from the named constants rather than from the functions under test, so
    /// a counted component dropped from the bound fails it.
    #[test]
    fn the_interval_bound_covers_two_skipped_ticks_and_their_work() {
        use crate::fleet::resource_sample::{jittered_sleep, sample_interval_secs, POST_TIMEOUT};
        let period = sample_interval_secs();
        let longest_sleep = Duration::from_secs(period) * 6 / 5;
        for _ in 0..500 {
            assert!(jittered_sleep(period) <= longest_sleep, "jitter past 20 %");
        }
        // The sample POST, and where the host has a `wsl` lane its one probe,
        // grown by the census's in-guest budget.
        #[cfg(windows)]
        let work =
            crate::fleet::resource_sample::WSL_PROBE_TIMEOUT + GUEST_CENSUS_BUDGET + POST_TIMEOUT;
        #[cfg(not(windows))]
        let work = POST_TIMEOUT;
        assert_eq!(
            max_cpu_interval(),
            (longest_sleep + work) * 3,
            "three of the sampler's longest ticks, sleep and work"
        );
    }

    /// A baseline left over from skipped ticks would publish a share averaged
    /// over the whole gap as this tick's. Past the bound the tick is a first
    /// tick: UNKNOWN CPU, a fresh baseline, and a measured share after that.
    #[test]
    fn a_baseline_older_than_the_bound_is_a_first_tick() {
        let procs = |cpu: u64| {
            vec![
                pstat(1, "init", Some(1), Some(0), Some(1)),
                pstat(7, "rustc", Some(5), Some(cpu), Some(4)),
            ]
        };
        let t0 = Instant::now();
        let mut c = CpuTimeCensus::default();
        c.take(cpu_tick(1000, procs(100)), None)
            .expect("first tick");
        c.prev.as_mut().expect("baseline").read_at = t0;

        let mut late = cpu_tick(9000, procs(4100));
        late.read_at = t0 + max_cpu_interval() + Duration::from_secs(1);
        let after_gap = c.take(late.clone(), None).expect("tick after the gap");
        assert!(
            after_gap.iter().all(|e| e.cpu_pct.is_none()),
            "a share over the gap is UNKNOWN, never its average: {after_gap:?}"
        );

        let mut next = cpu_tick(10_000, procs(4200));
        next.read_at = late.read_at + Duration::from_secs(30);
        let measured = c.take(next, None).expect("next tick");
        let build = measured
            .iter()
            .find(|e| e.class == "cargo_build")
            .expect("build");
        assert_eq!(
            build.cpu_pct,
            Some(10.0),
            "diffed against the fresh baseline"
        );
    }

    #[test]
    fn the_census_never_exceeds_sixteen_entries() {
        let names = [
            "claude",
            "Runner.Worker",
            "Runner.Listener",
            "cargo",
            "qontinui-runner",
            "qontinui-supervisor",
            "dockerd",
            "vmmem",
            "llama-server",
            "chrome",
            "x1",
            "x2",
            "x3",
            "x4",
            "x5",
            "x6",
            "x7",
            "x8",
            "x9",
            "x10",
        ];
        let table: Vec<ProcRecord> = (0..2000u32)
            .map(|i| rec(i + 1, 0, names[i as usize % names.len()], None, 0.01, 1))
            .collect();
        let out = census(&table, true, None, &no_units());
        assert!(out.len() <= MAX_WORKLOAD_ENTRIES);
        assert_eq!(out.len(), WorkloadClass::ALL.len());
        let total: u32 = out.iter().map(|e| e.proc_count.expect("measured")).sum();
        assert_eq!(total, 2000, "every process lands in exactly one class");
    }

    /// The census input has nowhere to put an argument, and the published JSON
    /// carries only class names and numbers. Even argv-shaped text arriving as
    /// a process NAME — the one string field — and a token-shaped `comm` and
    /// cgroup path on the guest path never reach the wire.
    #[test]
    fn no_argument_or_token_reaches_the_wire() {
        const TOKEN: &str = "ghp_FAKEtoken0123456789abcdef";
        let argv = format!("curl -H 'Authorization: Bearer {TOKEN}' https://x");
        let table = vec![
            rec(1, 0, &argv, None, 5.0, 10),
            rec(2, 1, "claude", Some("qontinui-runner.service"), 5.0, 10),
            rec(
                3,
                2,
                "bash",
                Some(format!("{TOKEN}.scope").as_str()),
                5.0,
                10,
            ),
        ];
        let out = census(&table, true, None, &no_units());
        assert_eq!(
            out.len(),
            2,
            "the argv-named process is `other`, nothing more"
        );
        let json = serde_json::to_string(&out).expect("serializes");
        assert!(!json.contains(TOKEN), "{json}");
        assert!(
            !json.contains("curl"),
            "process names never leave the host either"
        );
        assert!(!json.contains("Bearer"), "{json}");

        // Guest path: a stat line whose comm is token-shaped.
        let section = format!(
            "\n4096\n100\ncpu  100 0 100 800 0 0 0 0 0 0\n{PROC_MOUNT}\n{GUEST_PROCS_MARKER}\n\
             ==> /proc/7/stat <==\n7 ({TOKEN}) S 1 7 7 0 -1 0 0 0 0 0 5 5 0 0 20 0 1 0 100 1000 10\n\
             {GUEST_RC_MARKER} 1\n{GUEST_STAT_ERR_MARKER} \n\
             {GUEST_CGROUP_MARKER}\n==> /proc/7/cgroup <==\n0::/user.slice/{TOKEN}.scope\n\
             {GUEST_RC_MARKER} 0\n{GUEST_UNIT_MARKER}\n{GUEST_RC_MARKER} 1\n"
        );
        let mut g = GuestCensus::default();
        let out = g.take(&section).expect("census");
        let json = serde_json::to_string(&out).expect("serializes");
        assert!(!json.contains(TOKEN), "{json}");
        assert!(!json.contains("ghp_"));
    }

    /// A runner unit is named by its cgroup path; any other unit by its name.
    #[test]
    fn units_come_from_the_innermost_service_or_scope() {
        assert_eq!(
            unit_from_cgroup(
                "0::/ci.slice/ci-runners.slice/actions.runner.qontinui-qontinui-claude-config.merytshost-ccfg-4.service\n"
            )
            .as_deref(),
            Some(
                "/ci.slice/ci-runners.slice/actions.runner.qontinui-qontinui-claude-config.merytshost-ccfg-4.service"
            )
        );
        assert_eq!(
            unit_from_cgroup(
                "0::/user.slice/user-1000.slice/user@1000.service/app.slice/qontinui-runner.service\n"
            )
            .as_deref(),
            Some("qontinui-runner.service")
        );
        assert_eq!(
            unit_from_cgroup("12:pids:/\n1:name=systemd:/system.slice/docker.service\n").as_deref(),
            Some("docker.service")
        );
        // A hierarchy is chosen by its fields, never by text in a path: a
        // user's directory may hold `:name=systemd:` (or look like a v2 line).
        assert_eq!(
            unit_from_cgroup(
                "4:cpu:/user.slice/user-1000.slice/user@1000.service/x:name=systemd:/system.slice/\
                 actions.runner.a.b.service\n\
                 2:memory:/user.slice/user-1000.slice/user@1000.service/0::/ci.slice/\
                 actions.runner.a.b.service\n\
                 1:name=systemd:/user.slice/user-1000.slice/user@1000.service/app.slice/y.service\n"
            )
            .as_deref(),
            Some("y.service")
        );
        assert_eq!(unit_from_cgroup("0::/\n"), None);
    }

    /// The unit's cgroup path ends AT the unit, even for a process in a
    /// sub-cgroup of it — a unit or a scope inside a runner is still the
    /// runner's — and only the unified hierarchy has one to read.
    #[test]
    fn a_units_cgroup_path_is_the_v2_prefix_ending_at_it() {
        let runner = "/system.slice/actions.runner.o-r.h-1.service";
        for inner in ["/job/inner", "/docker-1.scope", ""] {
            assert_eq!(
                unit_placement(&format!("0::{runner}{inner}\n")),
                Some((runner.to_string(), Some(runner.to_string()))),
                "{inner:?}"
            );
        }
        assert_eq!(
            unit_placement("1:name=systemd:/ci.slice/actions.runner.o-r.h-1.service\n"),
            Some(("/ci.slice/actions.runner.o-r.h-1.service".to_string(), None))
        );
        assert_eq!(
            unit_placement("1:name=systemd:/system.slice/docker.service\n"),
            Some(("docker.service".to_string(), None))
        );
        assert_eq!(
            parse_usage_usec("usage_usec 1234\nuser_usec 1000\n"),
            Some(1234)
        );
        assert_eq!(parse_usage_usec("nr_periods 0\n"), None);
    }

    /// Any user can make a unit with a runner's name: `systemd-run --user
    /// --unit=actions.runner.….service` made exactly this path on the box this
    /// was measured on. It is not a system unit, so it is no runner — a
    /// process in it is placed in the user's manager, its CPU is no CI, and
    /// it shadows no real runner's figure — and nor is a runner-named
    /// cgroup inside any other unit (a container's scope).
    #[test]
    fn a_runner_named_unit_below_another_unit_is_no_runner() {
        let impostor = "/user.slice/user-1000.slice/user@1000.service/app.slice/\
                        actions.runner.qontinui-qontinui-coord.merytshost-coord-trusted-1.service";
        assert_eq!(runner_unit_path(impostor), None);
        assert_eq!(
            unit_placement(&format!("0::{impostor}\n")),
            Some((
                "user@1000.service".to_string(),
                Some("/user.slice/user-1000.slice/user@1000.service".to_string())
            ))
        );
        assert_eq!(
            unit_from_cgroup("0::/system.slice/docker-ab.scope/actions.runner.x.y.service\n")
                .as_deref(),
            Some("docker-ab.scope")
        );
        // The root slice is a slice too; a plain directory is none.
        assert_eq!(
            runner_unit_path("/actions.runner.x.y.service"),
            Some("/actions.runner.x.y.service")
        );
        assert_eq!(
            runner_unit_path("/ci.slice/x/actions.runner.x.y.service"),
            None
        );
        assert_eq!(runner_unit_path("/ci.slice/ci-runners.slice"), None);

        // A process in the impostor is what its own name and lineage make it.
        let unit = unit_from_cgroup(&format!("0::{impostor}\n")).expect("placed");
        assert!(!is_actions_runner_unit(&unit));
        for (exe, chain, class) in [
            ("sleep", vec!["systemd"], WorkloadClass::Other),
            ("cargo", vec!["sleep"], WorkloadClass::CargoBuild),
        ] {
            assert_eq!(classify(&view(exe, &chain, Some(&unit))), class, "{exe}");
        }
    }

    /// The impostor's `cpu.stat` is never read as a runner's, even when it
    /// is read first, and a hybrid host's v1 copy of a real runner's is no
    /// second unit.
    #[test]
    fn a_runner_named_unit_below_another_unit_has_no_usage() {
        let real = "/ci.slice/ci-runners.slice/actions.runner.o-r.h-1.service";
        let text = format!(
            "==> /sys/fs/cgroup/user.slice/user-1000.slice/user@1000.service/app.slice/\
             actions.runner.o-r.h-1.service/cpu.stat <==\nusage_usec 999\n\n\
             ==> /sys/fs/cgroup{real}/cpu.stat <==\nusage_usec 7\n\n\
             ==> /sys/fs/cgroup/cpu,cpuacct{real}/cpu.stat <==\nusage_usec 5\n"
        );
        let u = parse_guest_unit_usage(&text);
        assert_eq!(u, HashMap::from([(real.to_string(), 7)]));
    }

    /// A runner nested in a user manager or a container is no system unit of
    /// the lane, so it counts by lineage alone ([`runner_unit_path`]): its
    /// listener and what runs under it are CI, but a process reparented out of
    /// that lineage is classed by its own unit — `docker` under Docker's scope
    /// — and the runner has no unit figure to add.
    #[test]
    fn a_runner_that_is_no_system_unit_counts_by_lineage_alone() {
        let runner = "actions.runner.o-r.c1.service";
        for (path, placed, reparented) in [
            (
                format!("/user.slice/user-1000.slice/user@1000.service/app.slice/{runner}"),
                Some("user@1000.service"),
                "other",
            ),
            (
                format!("/machine.slice/systemd-nspawn@c1.service/payload/system.slice/{runner}"),
                Some("systemd-nspawn@c1.service"),
                "other",
            ),
            (
                format!("/system.slice/docker-ab12.scope/system.slice/{runner}"),
                Some("docker-ab12.scope"),
                "docker",
            ),
            (
                format!("/lxc.payload.c1/system.slice/{runner}"),
                None,
                "other",
            ),
        ] {
            let (unit, unit_path) = match unit_placement(&format!("0::{path}\n")) {
                Some((unit, path)) => (Some(unit), path),
                None => (None, None),
            };
            assert_eq!(unit.as_deref(), placed, "{path}");
            assert!(
                unit_path
                    .as_deref()
                    .is_none_or(|p| !is_actions_runner_unit(p)),
                "{path}: no runner cgroup to read"
            );
            let u = unit.as_deref();
            let table = [
                rec(1, 0, "systemd", u, 1.0, 1),
                rec(2, 1, "Runner.Listener", u, 1.0, 1),
                rec(3, 2, "Runner.Worker", u, 1.0, 1),
                rec(4, 3, "bash", u, 2.0, 1),
                // Reparented to the container's init, out of the lineage.
                rec(5, 1, "sleep", u, 4.0, 1),
            ];
            let out = census(&table, true, None, &no_units());
            let cpu = |c: &str| out.iter().find(|e| e.class == c).and_then(|e| e.cpu_pct);
            assert_eq!(cpu("gh_actions_job"), Some(4.0), "{path}: {out:?}");
            assert_eq!(cpu(reparented), Some(5.0), "{path}: {out:?}");
        }
    }

    /// A cgroup path is any user's to shape inside its own subtree, and can
    /// hold a marker's text. These are the lines `head -v` printed on the box
    /// this was measured on, after `mkdir @@qontinui-workload-census-units@@`
    /// inside a `Delegate=yes` user unit with a process moved into it, and a
    /// directory named after a status line holding a runner-named cgroup —
    /// with every other marker, and a header's shape, in the same place. No
    /// marker is found inside a line, so the section is read whole: the
    /// process is placed by its path, the real runner's figure is read, and
    /// the look-alike is set aside.
    #[test]
    fn a_marker_in_a_cgroup_path_is_read_as_a_path() {
        let real = "/ci.slice/ci-runners.slice/actions.runner.o-r.h-1.service";
        let delegated =
            "/user.slice/user-1000.slice/user@1000.service/app.slice/census-marker-probe.service";
        let rc = format!("{GUEST_RC_MARKER} 0");
        let stat_err = format!("{GUEST_STAT_ERR_MARKER} head: x");
        for name in [
            GUEST_UNIT_MARKER,
            rc.as_str(),
            GUEST_CGROUP_MARKER,
            GUEST_PROCS_MARKER,
            GUEST_MARKER,
            stat_err.as_str(),
            "==> x <==",
        ] {
            let cgroups = format!(
                "==> /proc/2/cgroup <==\n0::{delegated}/{name}\n\n\
                 ==> /proc/3/cgroup <==\n0::{real}\n"
            );
            let units = format!(
                "==> /sys/fs/cgroup{delegated}/{name}/actions.runner.z.service/cpu.stat <==\n\
                 usage_usec 999\n\n==> /sys/fs/cgroup{real}/cpu.stat <==\nusage_usec 7\n"
            );
            let section = guest_section(
                [0, 0, 0, 1000, 0, 0, 0, 0],
                &[
                    (1, 0, "init", 0, 1),
                    (2, 1, "sleep", 0, 2),
                    (3, 1, "Runner.Listener", 0, 3),
                ],
                &cgroups,
                &units,
            );
            let probe = format!("MemTotal: 1 kB\n{GUEST_MARKER}\n{section}");
            let (head, census) = split_guest_output(&probe);
            assert_eq!(head, "MemTotal: 1 kB\n", "{name}");
            assert_eq!(census, Some(section.as_str()), "{name}");
            let tick =
                parse_guest_section(&section).unwrap_or_else(|why| panic!("{name:?}: {why}"));
            assert_eq!(tick.stats.len(), 3, "{name}");
            assert_eq!(
                tick.units.get(&2).map(String::as_str),
                Some("census-marker-probe.service"),
                "{name}"
            );
            assert_eq!(tick.units.get(&3).map(String::as_str), Some(real), "{name}");
            assert_eq!(
                tick.unit_usage_usec,
                HashMap::from([(real.to_string(), 7)]),
                "{name}"
            );
        }
        // Only a line that is exactly a marker is one.
        use MarkerLine::{First, Last};
        assert_eq!(
            split_at_marker_line("a\n x@@\n", "x@@", First),
            Some(("a\n", ""))
        );
        assert_eq!(split_at_marker_line("0::/x@@\n", "x@@", Last), None);
        assert_eq!(
            split_at_marker_line("a\nx@@\nb\nx@@\nc\n", "x@@", First),
            Some(("a\n", "b\nx@@\nc\n"))
        );
        assert_eq!(
            split_at_marker_line("a\nx@@\nb\nx@@\nc\n", "x@@", Last),
            Some(("a\nx@@\nb\n", "c\n"))
        );
        assert_eq!(rc_line_status(&format!("{GUEST_RC_MARKER} 1")), Some("1"));
        assert_eq!(rc_line_status(&format!("0::/{GUEST_RC_MARKER} 1")), None);
        assert_eq!(rc_line_status(&format!("{GUEST_RC_MARKER}1")), None);
        assert_eq!(
            stat_err_line(&format!("{GUEST_STAT_ERR_MARKER} ")),
            Some("")
        );
        assert_eq!(stat_err_line(&format!("{GUEST_STAT_ERR_MARKER}x")), None);
    }

    #[test]
    fn stat_lines_parse_comm_with_spaces_and_parens() {
        let s = parse_proc_stat(
            "42 (tmux: server) (x)) S 1 42 42 0 -1 0 0 0 0 0 300 200 0 0 20 0 1 0 5555 100000 250",
        )
        .expect("parses");
        assert_eq!(s.pid, 42);
        assert_eq!(s.ppid, 1);
        assert_eq!(s.comm, "tmux: server) (x)");
        assert_eq!(s.cpu_ticks, Some(500));
        assert_eq!(s.start_time, Some(5555));
        assert_eq!(s.rss_pages, Some(250));
        assert!(!s.kernel_thread);
        assert!(parse_proc_stat("garbage").is_none());
        // flags carries PF_KTHREAD (0x00208040 = 2129984).
        let k =
            parse_proc_stat("9 (kworker/0:1) I 2 0 0 0 -1 2129984 0 0 0 0 0 7 0 0 20 0 1 0 30 0 0")
                .expect("parses");
        assert!(k.kernel_thread);
    }

    fn pstat(
        pid: u32,
        comm: &str,
        start: Option<u64>,
        cpu: Option<u64>,
        rss: Option<u64>,
    ) -> ProcStat {
        ProcStat {
            pid,
            ppid: 1,
            comm: comm.to_string(),
            start_time: start,
            cpu_ticks: cpu,
            rss_pages: rss,
            kernel_thread: false,
            zombie: false,
        }
    }

    fn cpu_tick(total: u64, stats: Vec<ProcStat>) -> CpuTimeTick {
        CpuTimeTick {
            read_at: Instant::now(),
            page_size: 1,
            clk_tck: None,
            boot_time: None,
            total_jiffies: total,
            stats,
            units: HashMap::new(),
            unit_usage_usec: HashMap::new(),
        }
    }

    /// One unreadable member makes its class's figure UNKNOWN — never a sum
    /// over the readable members only — and leaves other classes alone.
    #[test]
    fn an_unreadable_member_makes_its_classs_figure_unknown() {
        let mut t = ClassTotal::default();
        t.add(Some(10.0), Some(100));
        assert_eq!((t.cpu_pct(true), t.rss_bytes()), (Some(10.0), Some(100)));
        assert_eq!(t.cpu_pct(false), None, "no interval, no share");
        t.add(None, Some(50));
        assert_eq!((t.cpu_pct(true), t.rss_bytes()), (None, Some(150)));
        t.add(Some(1.0), None);
        assert_eq!((t.cpu_pct(true), t.rss_bytes()), (None, None));

        let mut root_daemon = rec(10, 1, "launchd-helper", None, 0.0, 0);
        root_daemon.cpu_pct = None;
        root_daemon.rss_bytes = None;
        let out = census(
            &[
                rec(1, 0, "init", None, 2.0, 10),
                root_daemon,
                rec(20, 1, "rustc", None, 30.0, 500),
            ],
            true,
            None,
            &no_units(),
        );
        let other = out.iter().find(|e| e.class == "other").expect("other");
        assert_eq!((other.cpu_pct, other.rss_bytes), (None, None));
        assert_eq!(
            other.proc_count,
            Some(2),
            "an unreadable process is still counted"
        );
        let build = out
            .iter()
            .find(|e| e.class == "cargo_build")
            .expect("build");
        assert_eq!((build.cpu_pct, build.rss_bytes), (Some(30.0), Some(500)));
    }

    /// A unit holding a process with no readable CPU has no measurable
    /// surplus: none is poured into the class.
    #[test]
    fn a_unit_with_an_unreadable_member_adds_no_surplus() {
        let unit = "actions.runner.o-r.x.service";
        let mut worker = rec(3, 2, "Runner.Worker", Some(unit), 0.0, 1);
        worker.cpu_pct = None;
        let out = census(
            &[rec(2, 1, "Runner.Listener", Some(unit), 1.0, 1), worker],
            true,
            None,
            &unit_share(unit, 40.0),
        );
        let job = out
            .iter()
            .find(|e| e.class == "gh_actions_job")
            .expect("job");
        assert_eq!(job.cpu_pct, None);
        assert!(
            !out.iter().any(|e| e.cpu_pct.is_some_and(|c| c > 1.0)),
            "{out:?}"
        );
    }

    /// A process alive but unreadable leaves no baseline, so when it becomes
    /// readable it is NOT credited its whole lifetime as if it had just
    /// started; one interval later it is measured normally.
    #[test]
    fn an_unread_cpu_time_is_never_a_baseline() {
        let mut c = CpuTimeCensus::default();
        c.take(
            cpu_tick(
                1000,
                vec![
                    pstat(1, "init", Some(1), Some(0), Some(1)),
                    pstat(7, "rustc", Some(5), None, None),
                ],
            ),
            None,
        )
        .expect("first tick");
        let second = c
            .take(
                cpu_tick(
                    2000,
                    vec![
                        pstat(1, "init", Some(1), Some(0), Some(1)),
                        pstat(7, "rustc", Some(5), Some(900), Some(4)),
                    ],
                ),
                None,
            )
            .expect("second tick");
        let build = second
            .iter()
            .find(|e| e.class == "cargo_build")
            .expect("build");
        assert_eq!(
            build.cpu_pct, None,
            "no baseline: UNKNOWN, never a 90% lifetime spike"
        );
        assert_eq!(build.rss_bytes, Some(4));
        let third = c
            .take(
                cpu_tick(
                    3000,
                    vec![
                        pstat(1, "init", Some(1), Some(0), Some(1)),
                        pstat(7, "rustc", Some(5), Some(1000), Some(4)),
                    ],
                ),
                None,
            )
            .expect("third tick");
        let build = third
            .iter()
            .find(|e| e.class == "cargo_build")
            .expect("build");
        assert_eq!(build.cpu_pct, Some(10.0));
    }

    /// A process identified but not dated (macOS short info) has no CPU
    /// accounting, and a dated process under its pid next tick may be the
    /// same one, so it is not taken as new either.
    #[test]
    fn an_undated_process_is_counted_without_cpu() {
        let mut c = CpuTimeCensus::default();
        c.take(
            cpu_tick(
                1000,
                vec![
                    pstat(1, "init", Some(1), Some(0), Some(1)),
                    pstat(9, "rustc", None, None, None),
                ],
            ),
            None,
        )
        .expect("first tick");
        let second = c
            .take(
                cpu_tick(
                    2000,
                    vec![
                        pstat(1, "init", Some(1), Some(0), Some(1)),
                        pstat(9, "rustc", None, None, None),
                    ],
                ),
                None,
            )
            .expect("second tick");
        let build = second
            .iter()
            .find(|e| e.class == "cargo_build")
            .expect("build");
        assert_eq!(
            (build.cpu_pct, build.rss_bytes, build.proc_count),
            (None, None, Some(1))
        );
        let other = second.iter().find(|e| e.class == "other").expect("init");
        assert_eq!(other.cpu_pct, Some(0.0), "readable classes are unaffected");
        let third = c
            .take(
                cpu_tick(
                    3000,
                    vec![
                        pstat(1, "init", Some(1), Some(0), Some(1)),
                        pstat(9, "rustc", Some(8), Some(800), Some(2)),
                    ],
                ),
                None,
            )
            .expect("third tick");
        let build = third
            .iter()
            .find(|e| e.class == "cargo_build")
            .expect("build");
        assert_eq!(
            build.cpu_pct, None,
            "possibly the undated process: no lifetime credit"
        );
    }

    /// xnu refuses a zombie's task info only because it has no task left: it
    /// is `0` CPU and `0` bytes, never UNKNOWN; a live process's refusal is
    /// UNKNOWN; and zombie status wins over whatever the task flavor said.
    #[test]
    fn a_zombie_reads_as_zero_not_unknown() {
        const SRUN: u32 = 2;
        assert_eq!(macos_task_reading(SZOMB, None), (None, Some(0), true));
        assert_eq!(
            macos_task_reading(SZOMB, Some((900, 4096))),
            (None, Some(0), true)
        );
        assert_eq!(
            macos_task_reading(SRUN, Some((900, 4096))),
            (Some(900), Some(4096), false)
        );
        assert_eq!(macos_task_reading(SRUN, None), (None, None, false));
    }

    fn zombie(pid: u32, comm: &str, start: Option<u64>) -> ProcStat {
        let (cpu, rss, zombie) = macos_task_reading(SZOMB, None);
        ProcStat {
            zombie,
            ..pstat(pid, comm, start, cpu, rss)
        }
    }

    /// An unreaped zombie: the interval it died in is UNKNOWN — the CPU it used
    /// between the last live reading and its exit is unreadable, so its class
    /// is not reported as a measured figure that leaves that work out — and
    /// every later interval, spent wholly dead, is a measured `0`. Its live
    /// baseline is carried forward, and with none to carry none is invented,
    /// so it can never be credited a lifetime.
    #[test]
    fn a_zombie_s_dying_interval_is_unknown_and_its_later_ones_zero() {
        let mut c = CpuTimeCensus::default();
        let init = || pstat(1, "init", Some(1), Some(0), Some(1));
        let build_of = |out: Vec<WorkloadEntry>| {
            let b = out
                .into_iter()
                .find(|e| e.class == "cargo_build")
                .expect("build");
            (b.cpu_pct, b.rss_bytes, b.proc_count)
        };
        c.take(
            cpu_tick(
                1000,
                vec![init(), pstat(7, "rustc", Some(5), Some(500), Some(4))],
            ),
            None,
        )
        .expect("first tick");
        // The tick it is first seen dead: what it did since 1000 is lost.
        let dying = c
            .take(
                cpu_tick(2000, vec![init(), zombie(7, "rustc", Some(5))]),
                None,
            )
            .expect("dying tick");
        assert_eq!(
            build_of(dying),
            (None, Some(0), Some(1)),
            "the dying interval is UNKNOWN"
        );
        // Every later tick it is already dead: 0, measured.
        for total in [3000, 4000] {
            let out = c
                .take(
                    cpu_tick(total, vec![init(), zombie(7, "rustc", Some(5))]),
                    None,
                )
                .expect("zombie tick");
            assert_eq!(build_of(out), (Some(0.0), Some(0), Some(1)));
        }
        let key = (7, 5);
        assert_eq!(
            c.prev.as_ref().and_then(|p| p.ticks.get(&key).copied()),
            Some(Some(500)),
            "baseline carried"
        );

        // A zombie first seen with no baseline: UNKNOWN now, no baseline after,
        // then 0 once it was already a zombie at the interval's start.
        let first = zombie(8, "rustc", Some(6));
        assert_eq!(
            interval_cpu_ticks(c.prev.as_ref().expect("prev"), &first),
            None
        );
        c.take(cpu_tick(5000, vec![init(), first.clone()]), None)
            .expect("tick");
        assert_eq!(
            c.prev.as_ref().and_then(|p| p.ticks.get(&(8, 6)).copied()),
            Some(None),
            "alive, no baseline"
        );
        assert_eq!(
            interval_cpu_ticks(c.prev.as_ref().expect("prev"), &first),
            Some(0)
        );
        let reread = pstat(8, "rustc", Some(6), Some(900), Some(4));
        assert_eq!(
            interval_cpu_ticks(c.prev.as_ref().expect("prev"), &reread),
            None,
            "never a lifetime"
        );

        // An undated zombie (another user's) follows the same rule by pid.
        let undated = zombie(9, "rustc", None);
        assert_eq!(
            interval_cpu_ticks(c.prev.as_ref().expect("prev"), &undated),
            None
        );
        c.take(cpu_tick(6000, vec![init(), undated.clone()]), None)
            .expect("tick");
        assert_eq!(
            interval_cpu_ticks(c.prev.as_ref().expect("prev"), &undated),
            Some(0)
        );
    }

    #[test]
    fn only_a_real_restart_drops_the_baselines() {
        let b = 1_700_000_000;
        assert!(!counters_restarted(Some(b), 100, Some(b), 200));
        assert!(
            !counters_restarted(Some(b), 100, Some(b + 1), 200),
            "a clock step is no reboot"
        );
        assert!(!counters_restarted(Some(b), 100, Some(b - 5), 200));
        assert!(counters_restarted(Some(b), 100, Some(b + 6), 200));
        assert!(
            counters_restarted(Some(b), 100, Some(b), 50),
            "the jiffy total went backwards"
        );
        assert!(counters_restarted(Some(b), 100, None, 200));
        assert!(counters_restarted(None, 100, Some(b), 200));
        assert!(!counters_restarted(None, 100, None, 200));
    }

    /// A section killed whole mid-step lacks that step's exit status: a
    /// truncated process table or cgroup list is no census, a truncated unit
    /// list only forgoes the unit figures.
    #[test]
    fn a_step_whose_status_never_arrived_is_incomplete() {
        let truncated_cgroups = format!(
            "\n4096\n100\ncpu  1 2 3 4 5 6 7 8\n{PROC_MOUNT}\n{GUEST_PROCS_MARKER}\n==> /proc/1/stat <==\n1 (init) S 0 1 1 0 -1 0 0 0 0 0 5 5 0 0 20 0 1 0 1 1000 10\n\
             {GUEST_RC_MARKER} 0\n{GUEST_STAT_ERR_MARKER} \n{GUEST_CGROUP_MARKER}\n==> /proc/1/cgroup <==\n0::/init.scope\n"
        );
        assert!(parse_guest_section(&truncated_cgroups).is_err());
        let unit = "actions.runner.o-r.x.service";
        let truncated_units = format!(
            "\n4096\n100\ncpu  1 2 3 4 5 6 7 8\n{PROC_MOUNT}\n{GUEST_PROCS_MARKER}\n==> /proc/1/stat <==\n1 (init) S 0 1 1 0 -1 0 0 0 0 0 5 5 0 0 20 0 1 0 1 1000 10\n\
             {GUEST_RC_MARKER} 0\n{GUEST_STAT_ERR_MARKER} \n{GUEST_CGROUP_MARKER}\n{GUEST_RC_MARKER} 0\n{GUEST_UNIT_MARKER}\n\
             ==> /sys/fs/cgroup/system.slice/{unit}/cpu.stat <==\nusage_usec 5\n"
        );
        let tick = parse_guest_section(&truncated_units).expect("tick");
        assert!(tick.unit_usage_usec.is_empty());
        let complete = format!("{truncated_units}{GUEST_RC_MARKER} 0\n");
        let tick = parse_guest_section(&complete).expect("tick");
        assert_eq!(
            tick.unit_usage_usec.get(&format!("/system.slice/{unit}")),
            Some(&5)
        );
    }

    /// A process-table read that failed for any reason but a process's exit
    /// is no census, as on the host lane: the process it names would be
    /// "first seen" next tick and credited its whole lifetime's CPU. The
    /// refusal names the failure. The filter's line must arrive exactly once:
    /// none, or two, is its output lost or mangled, and reading that as "no
    /// failure" would fail open; a marker with nothing behind it is no
    /// failure. Its line lands after the read's status, so one among the
    /// `stat` lines is no `stat` line, and no census either.
    #[test]
    fn a_guest_stat_read_that_fails_but_not_by_exit_is_no_census() {
        let section = guest_section(
            [0, 0, 0, 1000, 0, 0, 0, 0],
            &[(1, 0, "init", 5, 1), (9, 1, "rustc", 7, 4)],
            "",
            "",
        );
        let marker = format!("{GUEST_STAT_ERR_MARKER} \n");
        assert_eq!(section.matches(&marker).count(), 1, "{section}");
        let marked = |line: &str| section.replacen(&marker, &format!("{line}\n"), 1);
        assert!(parse_guest_section(&section).is_ok(), "an empty marker");
        for failure in [
            "head: error reading '/proc/9/stat': Operation not permitted",
            "head: /proc/9/stat: Input/output error",
        ] {
            let why = parse_guest_section(&marked(&format!("{GUEST_STAT_ERR_MARKER} {failure}")))
                .expect_err(failure);
            assert!(
                why.contains(failure),
                "the refusal names the failure: {why}"
            );
        }
        for empty in [
            GUEST_STAT_ERR_MARKER.to_string(),
            format!("{GUEST_STAT_ERR_MARKER}   "),
        ] {
            let tick = parse_guest_section(&marked(&empty)).expect("an empty marker parses");
            assert_eq!(tick.stats.len(), 2, "no marker line is a process");
        }

        let why = parse_guest_section(&marked("")).expect_err("no marker");
        assert!(why.contains("printed no line"), "{why}");
        assert!(
            parse_guest_section(&section.replacen(&marker, "", 1)).is_err(),
            "no marker line at all"
        );
        let why = parse_guest_section(&marked(&format!("{marker}{marker}"))).expect_err("two");
        assert!(why.contains("more than one line"), "{why}");
        let among = section.replacen(&marker, "", 1).replacen(
            "9 (rustc)",
            &format!("{marker}9 (rustc)"),
            1,
        );
        // The table is never searched for the filter's line: one inside it is
        // not the filter's, and the filter printed none after the status.
        let why = parse_guest_section(&among).expect_err("among the stat lines");
        assert!(why.contains("printed no line"), "{why}");
    }

    /// A bounded read's status must be the reader's own 0 or 1. Anything else
    /// — a killed read (124, 137), a `timeout` or reader that could not run
    /// (125–127), one a signal ended (141, `SIGPIPE`), an unreadable status —
    /// is a read that did not run whole: for the process table or the cgroup
    /// list that is no census, for the unit list it only forgoes the unit
    /// figures.
    #[test]
    fn only_a_readers_own_status_is_a_whole_read() {
        let section = guest_section([0, 0, 0, 1000, 0, 0, 0, 0], &[(1, 0, "init", 5, 1)], "", "");
        let stat_rc = |rc: &str| {
            section.replacen(
                &format!("{GUEST_RC_MARKER} 1\n"),
                &format!("{GUEST_RC_MARKER} {rc}\n"),
                1,
            )
        };
        let cgroup_rc = |rc: &str| {
            section.replacen(
                &format!("{GUEST_RC_MARKER} 0\n{GUEST_UNIT_MARKER}"),
                &format!("{GUEST_RC_MARKER} {rc}\n{GUEST_UNIT_MARKER}"),
                1,
            )
        };
        let unit_rc = |rc: &str| {
            section.replacen(
                &format!("{GUEST_UNIT_MARKER}\n{GUEST_RC_MARKER} 0"),
                &format!("{GUEST_UNIT_MARKER}\n{GUEST_RC_MARKER} {rc}"),
                1,
            )
        };
        for rc in ["0", "1"] {
            assert!(
                parse_guest_section(&stat_rc(rc)).is_ok(),
                "process table {rc}"
            );
            assert!(parse_guest_section(&cgroup_rc(rc)).is_ok(), "cgroup {rc}");
            assert!(parse_guest_section(&unit_rc(rc)).is_ok(), "unit {rc}");
        }
        for rc in ["2", "124", "125", "126", "127", "137", "141", "x", ""] {
            let why = parse_guest_section(&stat_rc(rc)).expect_err(rc);
            assert!(why.contains("process-table read exited"), "{rc:?}: {why}");
            let why = parse_guest_section(&cgroup_rc(rc)).expect_err(rc);
            assert!(why.contains("cgroup read exited"), "{rc:?}: {why}");
            assert!(
                parse_guest_section(&unit_rc(rc)).is_ok(),
                "{rc:?}: a unit read only forgoes the unit figures"
            );
        }
    }

    /// The `proc` mount's `hidepid` option, as `/proc/self/mounts` spells it
    /// for each mode (measured: `noaccess`, `invisible`, `ptraceable`; older
    /// kernels print the number). Mounts stacked on `/proc` list in mount
    /// order and the last is the one a read sees; other lines are ignored; a
    /// table with no such mount cannot say.
    #[test]
    fn the_proc_mount_says_whether_processes_are_hidden() {
        let plain = PROC_MOUNT;
        let hiding = |mode: &str| format!("proc /proc proc rw,relatime,hidepid={mode} 0 0");
        assert_eq!(proc_mount_hidepid(plain), Ok(None));
        for mode in ["noaccess", "invisible", "ptraceable", "1", "2", "4"] {
            assert_eq!(proc_mount_hidepid(&hiding(mode)), Ok(Some(mode)), "{mode}");
        }
        for mode in ["0", "off"] {
            assert_eq!(proc_mount_hidepid(&hiding(mode)), Ok(None), "{mode}");
        }
        let others = "sysfs /sys sysfs rw 0 0\n\
                      binfmt_misc /proc/sys/fs/binfmt_misc binfmt_misc rw 0 0\n\
                      1 (init) S 0 1 1 0 -1 0 0 0 0 0 5 5 0 0 20 0 1 0 1 1000 10";
        assert!(proc_mount_hidepid(others).is_err(), "no proc at /proc");
        assert!(proc_mount_hidepid("").is_err());
        let stacked = format!("{plain}\n{}", hiding("invisible"));
        assert_eq!(proc_mount_hidepid(&stacked), Ok(Some("invisible")));
        let stacked = format!("{}\n{plain}", hiding("invisible"));
        assert_eq!(
            proc_mount_hidepid(&stacked),
            Ok(None),
            "the last mount is the one read"
        );

        let why = refuse_hidden_processes(&hiding("noaccess")).expect_err("hidden");
        assert!(why.contains("hidepid=noaccess"), "{why}");
        assert!(refuse_hidden_processes(plain).is_ok());
    }

    /// A guest whose `/proc` hides processes is no census, on the guest lane
    /// as on the host's: its glob never yields the hidden paths, so no read
    /// fails, and the table would be partial without saying so. A section
    /// with no mount line cannot say, so it is no census either.
    #[test]
    fn a_guest_whose_proc_hides_processes_is_no_census() {
        let section = guest_section([0, 0, 0, 1000, 0, 0, 0, 0], &[(1, 0, "init", 5, 1)], "", "");
        assert!(parse_guest_section(&section).is_ok());
        for mode in ["noaccess", "invisible"] {
            let hidden = section.replacen(
                PROC_MOUNT,
                &format!("proc /proc proc rw,relatime,hidepid={mode} 0 0"),
                1,
            );
            let why = parse_guest_section(&hidden).expect_err(mode);
            assert!(why.contains(&format!("hidepid={mode}")), "{why}");
        }
        let unmounted = section.replacen(&format!("{PROC_MOUNT}\n"), "", 1);
        assert!(parse_guest_section(&unmounted).is_err(), "no mount line");
    }

    /// What `f` logged at INFO and above on this thread, through the shared
    /// capture ([`crate::resource_guard::with_log_capture`]).
    fn logged<R>(f: impl FnOnce() -> R) -> (R, String) {
        #[derive(Clone, Default)]
        struct Captured(std::sync::Arc<std::sync::Mutex<Vec<u8>>>);
        impl std::io::Write for Captured {
            fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
                self.0
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .extend_from_slice(buf);
                Ok(buf.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for Captured {
            type Writer = Captured;
            fn make_writer(&'a self) -> Self::Writer {
                self.clone()
            }
        }
        let sink = Captured::default();
        let buf = sink.0.clone();
        let subscriber = tracing_subscriber::fmt()
            .with_writer(sink)
            .with_ansi(false)
            .with_max_level(tracing::Level::INFO)
            .finish();
        let out = crate::resource_guard::with_log_capture(subscriber, f);
        let text =
            String::from_utf8_lossy(&buf.lock().unwrap_or_else(|e| e.into_inner())).into_owned();
        (out, text)
    }

    /// A `comm` holding a newline is read whole, as itself: `head -v` frames
    /// every `stat` file, and a file's lines are joined back into its one
    /// line. The pieces it would split into, read alone, spell lines of other
    /// shapes — a process the table does not hold, a mount line, a `btime`
    /// line, an empty line — and none is read as what it spells. These are
    /// the `comm`s that, read run together by `cat`, forged a pid 9 named
    /// `cargo` and hid a `hidepid=invisible` mount, under `dash`.
    #[test]
    fn a_comm_holding_a_newline_is_read_whole_and_never_forges_a_process() {
        let fields = "S 1 0 0 0 -1 4194560 251 0 0 0 7 0 0 0 20 0 1 0 337944411 2744320 402";
        let section = guest_section([0, 0, 0, 1000, 0, 0, 0, 0], &[(1, 0, "init", 5, 1)], "", "");
        let first = "==> /proc/1/stat <==\n";
        let with_file = |file: &str| section.replacen(first, &format!("{file}\n{first}"), 1);
        let forged =
            |comm: &str| with_file(&format!("==> /proc/5/stat <==\n5 ({comm}) {fields}\n"));
        for comm in [
            "x y)",
            "x\n9 (cargo",
            "\nx /proc proc ",
            "\nbtime 1\n",
            "a\n\nb",
            "\n",
            "x\n",
        ] {
            assert!(comm.len() <= 15, "a user task's comm: {comm:?}");
            let tick =
                parse_guest_section(&forged(comm)).unwrap_or_else(|why| panic!("{comm:?}: {why}"));
            let read: Vec<(u32, &str)> = tick
                .stats
                .iter()
                .map(|p| (p.pid, p.comm.as_str()))
                .collect();
            assert_eq!(read, [(5, comm), (1, "init")], "{comm:?}");
            assert_eq!(
                tick.boot_time,
                Some(1_700_000_000),
                "{comm:?}: the header's btime"
            );
        }
        let spelled = format!("9 (cargo) {fields}");
        assert_eq!(
            parse_proc_stat(&spelled).map(|p| (p.pid, p.comm)),
            Some((9, "cargo".to_string())),
            "the line `cat` let it spell parses on its own"
        );

        // Under a mount that hides processes, a mount line spelled inside the
        // table is not read: the refusal names the real mount.
        let hidden = forged("\nx /proc proc ").replacen(
            PROC_MOUNT,
            "proc /proc proc rw,relatime,hidepid=invisible 0 0",
            1,
        );
        let why = parse_guest_section(&hidden).expect_err("hidden");
        assert!(why.contains("hidepid=invisible"), "{why}");

        // A name longer than any user task's — no `comm` can spell a header
        // (20 bytes) or a marker (28) — still forges nothing. A marker or a
        // status line it spells is read past, as part of the name: the
        // section is split from the outside in. A header it spells lands
        // inside its own file, ahead of the fields the kernel writes after
        // the name, so the file it would end does not read back whole, and
        // the census refuses.
        for name in [
            format!("k\n{GUEST_RC_MARKER} 0\n"),
            format!("k\n{GUEST_STAT_ERR_MARKER} \n"),
            format!("k\n{GUEST_CGROUP_MARKER}\n"),
            format!("k\n{GUEST_UNIT_MARKER}\n"),
            format!("k\n{GUEST_PROCS_MARKER}\n"),
            format!("k\n{GUEST_MARKER}\n"),
        ] {
            let probe = format!("MemTotal: 1 kB\n{GUEST_MARKER}\n{}", forged(&name));
            let (_, census) = split_guest_output(&probe);
            let tick = parse_guest_section(census.expect("a section"))
                .unwrap_or_else(|why| panic!("{name:?}: {why}"));
            let read: Vec<(u32, &str)> = tick
                .stats
                .iter()
                .map(|p| (p.pid, p.comm.as_str()))
                .collect();
            assert_eq!(read, [(5, name.as_str()), (1, "init")], "{name:?}");
        }
        let header = "k\n==> /proc/9/stat <==\n9 (cargo";
        let why = parse_guest_section(&forged(header)).expect_err(header);
        assert!(why.contains("/proc/5/stat did not read back"), "{why}");
        // A file whose header names another pid, and a table with a line
        // ahead of any header (a reader that printed none), are refused.
        for bad in [
            with_file(&format!("==> /proc/5/stat <==\n6 (x) {fields}\n")),
            section.replacen(first, "", 1),
        ] {
            assert!(parse_guest_section(&bad).is_err(), "{bad}");
        }
        // A file with nothing in it is a process that exited between its open
        // and its read: it is skipped.
        let tick = parse_guest_section(&with_file("==> /proc/5/stat <==\n")).expect("exited");
        assert_eq!(tick.stats.len(), 1);

        // The table starts on the line after its marker, and only there.
        let procs = format!("{GUEST_PROCS_MARKER}\n");
        let why = parse_guest_section(&section.replacen(&procs, "", 1)).expect_err("no marker");
        assert!(why.contains("before its process-table read"), "{why}");
        let joined = section.replacen(&procs, &format!("{GUEST_PROCS_MARKER} 1 (x)\n"), 1);
        assert!(parse_guest_section(&joined).is_err());

        // The bound the framing rests on: a user task's `comm` is at most 15
        // bytes (`TASK_COMM_LEN` 16), so a line it makes wholly — a run between
        // two of its newlines — is at most 13, below every header and marker.
        assert_eq!(stat_header_pid("==> /proc/1/stat <=="), Some(1));
        assert_eq!("==> /proc/1/stat <==".len(), 20);
        for marker in [
            GUEST_MARKER,
            GUEST_PROCS_MARKER,
            GUEST_CGROUP_MARKER,
            GUEST_UNIT_MARKER,
            GUEST_RC_MARKER,
            GUEST_STAT_ERR_MARKER,
        ] {
            assert!(marker.len() >= 28, "{marker}");
        }
        for not_a_header in [
            "==> /proc/self/stat <==",
            "==> /proc//stat <==",
            "==> /proc/1/stat <== ",
        ] {
            assert_eq!(stat_header_pid(not_a_header), None, "{not_a_header}");
        }
    }

    /// The process table's own section with a long name spelled into pid 5's
    /// `stat` ahead of the read's own lines, for the two tests below. Framed
    /// as `head -v` frames it: a blank line ends pid 5's file, ahead of the
    /// next header.
    fn spelled_into_the_table(name: &str) -> String {
        let fields = "S 1 0 0 0 -1 4194560 251 0 0 0 7 0 0 0 20 0 1 0 337944411 2744320 402";
        let section = guest_section([0, 0, 0, 1000, 0, 0, 0, 0], &[(1, 0, "init", 5, 1)], "", "");
        let first = "==> /proc/1/stat <==\n";
        section.replacen(
            first,
            &format!("==> /proc/5/stat <==\n5 ({name}) {fields}\n\n{first}"),
            1,
        )
    }

    /// A status line a long name spells ahead of the read's own never stands
    /// for it: a step's status is its LAST status line ([`guest_step_rc`]).
    /// Read first-match instead, a name spelling a whole read's `0` ahead of a
    /// killed read's `137` would pass the killed read as whole — no user
    /// task's `comm` is long enough to spell one, so this pins the rule, not
    /// a reachable forgery.
    #[test]
    fn a_spelled_status_never_passes_a_killed_read_as_whole() {
        let name = format!("k\n{GUEST_RC_MARKER} 0\n");
        let whole = spelled_into_the_table(&name);
        let own = format!("{GUEST_RC_MARKER} 1\n{GUEST_STAT_ERR_MARKER} \n");
        assert_eq!(whole.matches(&own).count(), 1, "the read's own status");
        // The control: with the read's own status a whole read's, the name
        // is read whole.
        let tick = parse_guest_section(&whole).unwrap_or_else(|why| panic!("{why}"));
        assert_eq!(tick.stats[0].comm, name);

        let killed = whole.replacen(
            &own,
            &format!("{GUEST_RC_MARKER} 137\n{GUEST_STAT_ERR_MARKER} \n"),
            1,
        );
        let why = parse_guest_section(&killed).expect_err("a killed read");
        assert!(why.contains("the process-table read exited 137"), "{why}");
    }

    /// The error filter's line a long name spells, behind a status line it
    /// spells too, never stands for the filter's own: that is looked for only
    /// after the read's LAST status line ([`guest_stat_read_failure`]).
    /// Looked for after the first, both lines would count — a whole read
    /// refused as mangled, and a failed one refused for the wrong reason. A
    /// status line and a filter line together take more bytes than any name
    /// in `stat` can hold, a kernel thread's included, so this pins the rule,
    /// not a reachable forgery.
    #[test]
    fn a_spelled_status_and_filter_line_never_stand_for_the_filters_own() {
        let name = format!("k\n{GUEST_RC_MARKER} 0\n{GUEST_STAT_ERR_MARKER} \n");
        let whole = spelled_into_the_table(&name);
        let own = format!("{GUEST_STAT_ERR_MARKER} \n{GUEST_CGROUP_MARKER}\n");
        assert_eq!(whole.matches(&own).count(), 1, "the filter's own line");
        // A whole read: the name is read whole, as itself.
        let tick = parse_guest_section(&whole).unwrap_or_else(|why| panic!("{why}"));
        let read: Vec<(u32, &str)> = tick
            .stats
            .iter()
            .map(|p| (p.pid, p.comm.as_str()))
            .collect();
        assert_eq!(read, [(5, name.as_str()), (1, "init")]);

        // A failed read: the refusal names the filter's own failure.
        let failure = "head: error reading '/proc/1/stat': Input/output error";
        let failed = whole.replacen(
            &own,
            &format!("{GUEST_STAT_ERR_MARKER} {failure}\n{GUEST_CGROUP_MARKER}\n"),
            1,
        );
        let why = parse_guest_section(&failed).expect_err("a failed read");
        assert_eq!(why, format!("a process-table read failed: {failure}"));
    }

    /// The guest lane's refusal is not silent, and not logged every tick: the
    /// first refusal warns, refusals that last — or that come and go with
    /// whole reads and missing sections — do not warn again inside
    /// [`REFUSAL_WARN_EVERY`], and the first whole read after the warning
    /// says so once. Asserted on what the lane LOGS, through
    /// [`guest_workloads_in`], so a warning logged every tick fails here, and
    /// so does a missing section that drops the warning's state.
    #[test]
    fn a_refused_guest_section_is_warned_once_and_its_recovery_noticed() {
        const WARNED: &str = "WSL guest census refused this tick";
        const RECOVERED: &str = "WSL guest census reads the process table again";
        let good = guest_section([0, 0, 0, 1000, 0, 0, 0, 0], &[(1, 0, "init", 5, 1)], "", "");
        let refused = good.replacen(
            &format!("{GUEST_STAT_ERR_MARKER} \n"),
            &format!(
                "{GUEST_STAT_ERR_MARKER} head: error reading '/proc/1/stat': Operation not \
                 permitted\n"
            ),
            1,
        );
        assert_ne!(refused, good);
        let ((), log) = logged(|| {
            let mut slot = None;
            let mut lane = |section: Option<&str>| guest_workloads_in(&mut slot, section);
            assert!(
                lane(Some(&refused)).is_none(),
                "a refused section is no census"
            );
            for _ in 0..5 {
                assert!(lane(Some(&refused)).is_none(), "a lasting refusal");
                assert!(lane(None).is_none(), "no section");
            }
            assert!(
                lane(Some(&good)).is_some(),
                "a whole section is a census again"
            );
            for _ in 0..5 {
                assert!(lane(Some(&refused)).is_none(), "refused, ");
                assert!(lane(None).is_none(), "missing, ");
                assert!(lane(Some(&good)).is_some(), "whole, and again");
            }
        });
        assert_eq!(log.matches(WARNED).count(), 1, "{log}");
        assert!(
            log.contains("Operation not permitted"),
            "it says why: {log}"
        );
        assert_eq!(log.matches(RECOVERED).count(), 1, "{log}");
        assert!(log.find(WARNED) < log.find(RECOVERED), "{log}");
        // The refusals after the recovery went unlogged, and it said they
        // would.
        assert!(
            log.contains("a refusal in the next 30 min is not logged"),
            "{log}"
        );
    }

    /// Live: the census's own process-table step — the text
    /// [`GUEST_CENSUS_SCRIPT`] runs, with paths of the test's own in place of
    /// its glob — under every POSIX `sh` this machine has, with its `head`
    /// and with BusyBox's. A process's exit before the open (a missing path)
    /// is dropped; one between the open and the read (`ESRCH`) is dropped by
    /// GNU `head` and kept by BusyBox's, which spells it `Input/output error`
    /// (fails safe: that tick is refused); a failed read (a directory, which
    /// fails as root too) is kept behind the marker; the read goes on past
    /// every one of them to the file after; each `stat` reaches stdout behind
    /// its own header; and the status is the reader's own 1. A step whose
    /// redirections were reordered, whose filter lost a line, or whose reader
    /// gives up at a failed read (GNU `tail -n +1` does), fails here.
    #[cfg(target_os = "linux")]
    #[test]
    fn the_guest_stat_step_drops_exits_and_keeps_failures_under_every_sh() {
        const STEP: &str = guest_stat_step!();
        const GLOB: &str = "/proc/[0-9]*/stat";
        const READER: &str = " head -v -c 4096 ";
        assert!(
            GUEST_CENSUS_SCRIPT.contains(STEP),
            "the census runs this step"
        );
        assert_eq!(STEP.matches(GLOB).count(), 1);
        assert_eq!(STEP.matches(READER).count(), 1);
        // The step's own prefix up to its reader (`LC_ALL=C timeout -s KILL
        // <secs>`), for probing which `head` the reader's bare name reaches.
        let bare_prefix = STEP
            .split_once(READER)
            .expect("the step spells its reader")
            .0
            .trim_start_matches(['{', ' ']);
        assert!(
            bare_prefix.starts_with("LC_ALL=C timeout "),
            "the reader runs under timeout: {bare_prefix}"
        );
        let dir = tempfile::tempdir().expect("tempdir");
        let missing = dir.path().join("gone");
        let me = std::process::id();
        // As `sh` receives it: the login shell has turned each `\$` into `$`.
        let step = |reader: &str, paths: String| {
            STEP.replacen(GLOB, &paths, 1)
                .replacen(READER, reader, 1)
                .replace("\\$", "$")
        };
        let busybox = std::process::Command::new("busybox")
            .arg("true")
            .status()
            .is_ok_and(|s| s.success());
        // (reader, how it spells `EISDIR`, whether it keeps an `ESRCH`)
        let mut readers = vec![(READER, "Is a directory", false)];
        if busybox {
            // BusyBox's `head` says both as an I/O error.
            readers.push((" busybox head -v -c 4096 ", "Input/output error", true));
        }
        // A `stat` opened before its process exited and was reaped: reading it
        // fails with `ESRCH`, and `/dev/stdin` reopens it for the reader.
        let exited = || {
            let mut child = std::process::Command::new("sleep")
                .arg("30")
                .spawn()
                .expect("sleep");
            let stat = std::fs::File::open(format!("/proc/{}/stat", child.id())).expect("stat");
            child.kill().expect("kill");
            child.wait().expect("reap");
            stat
        };
        let shells: [&[&str]; 4] = [&["sh"], &["dash"], &["bash"], &["busybox", "sh"]];
        let mut ran = 0;
        for (reader, eisdir, esrch_kept) in &readers {
            let exits_only = step(reader, format!("'{}' /proc/{me}/stat", missing.display()));
            let with_failure = step(
                reader,
                format!(
                    "'{}' '{}' /proc/{me}/stat",
                    missing.display(),
                    dir.path().display()
                ),
            );
            let after_open = step(reader, format!("/dev/stdin /proc/{me}/stat"));
            for shell in shells {
                let run = |script: &str, stdin: Option<std::fs::File>| {
                    let mut cmd = std::process::Command::new(shell[0]);
                    cmd.args(&shell[1..]).arg("-c").arg(script);
                    if let Some(stdin) = stdin {
                        cmd.stdin(stdin);
                    }
                    match cmd.output() {
                        Ok(out) => Some(String::from_utf8_lossy(&out.stdout).into_owned()),
                        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
                        Err(e) => panic!("{shell:?}: {e}"),
                    }
                };
                let Some(out) = run(&exits_only, None) else {
                    continue;
                };
                ran += 1;
                // The bare `head` the step spells is the one its `timeout`
                // execs, so the expectation follows it. A BusyBox built as a
                // standalone shell (FEATURE_SH_STANDALONE: it prefers its own
                // applets) runs its own `timeout` applet there, which execs
                // BusyBox's `head`; CI's ubuntu-22.04 image is built that way,
                // while Debian's dynamic busybox package runs `/usr/bin/head`.
                // Probed through the step's own prefix, so `head` is resolved
                // exactly as the step resolves it.
                let bare_is_busybox = *reader == READER
                    && run(&format!("{bare_prefix} head --help 2>&1"), None)
                        .is_some_and(|o| o.contains("BusyBox"));
                let (eisdir, esrch_kept) = if bare_is_busybox {
                    ("Input/output error", true)
                } else {
                    (*eisdir, *esrch_kept)
                };
                let what = format!(
                    "{shell:?} with{reader}{}",
                    if bare_is_busybox {
                        "(BusyBox's head) "
                    } else {
                        ""
                    }
                );
                assert_eq!(
                    guest_step_rc(&out),
                    Some("1"),
                    "{what}: the reader's own status: {out}"
                );
                assert_eq!(
                    guest_stat_read_failure(&out),
                    Ok(None),
                    "{what}: an exit is not a failure: {out}"
                );
                assert_eq!(
                    out.matches(GUEST_STAT_ERR_MARKER).count(),
                    1,
                    "{what}: the filter's one line: {out}"
                );
                let stats =
                    guest_stat_files(&out).unwrap_or_else(|why| panic!("{what}: {why}: {out}"));
                assert_eq!(
                    stats.iter().map(|p| p.pid).collect::<Vec<_>>(),
                    [me],
                    "{what}: {out}"
                );

                let reads_on = format!("==> /proc/{me}/stat <==\n{me} (");
                let out = run(&after_open, Some(exited())).expect("the shell ran once already");
                assert_eq!(guest_step_rc(&out), Some("1"), "{what}: {out}");
                assert!(
                    out.contains(&reads_on),
                    "{what}: the read goes on past an exit: {out}"
                );
                match guest_stat_read_failure(&out) {
                    Ok(None) => assert!(!esrch_kept, "{what}: the exit is dropped: {out}"),
                    Ok(Some(kept)) => assert!(esrch_kept, "{what}: the exit is kept: {kept}"),
                    Err(why) => panic!("{what}: {why}: {out}"),
                }

                let out = run(&with_failure, None).expect("the shell ran once already");
                let failure = guest_stat_read_failure(&out)
                    .ok()
                    .flatten()
                    .unwrap_or_else(|| panic!("{what}: the failure is kept: {out}"));
                assert!(failure.contains(eisdir), "{what}: {failure}");
                assert_eq!(guest_step_rc(&out), Some("1"), "{what}: {out}");
                assert!(
                    out.contains(&reads_on),
                    "{what}: the read goes on past a failed file: {out}"
                );
            }
        }
        assert!(ran >= 1, "no POSIX sh to run the step under");
    }

    /// Live: a `comm` holding a newline — set the way any process can set its
    /// own, by writing its `comm` — read by the census script as it runs,
    /// under every POSIX `sh` this machine has. The section carries the line
    /// it would split off, which parses on its own as a pid 9 named `cargo`;
    /// the census reads the process whole, as itself, and forges no pid 9.
    /// The name is set on a thread of this test and the script's glob is
    /// pointed at that thread's `stat`, so no PROCESS of that name exists for
    /// another census on this machine to read.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_live_comm_holding_a_newline_is_read_whole_under_every_sh() {
        const GLOB: &str = "/proc/[0-9]*/stat";
        const COMM: &str = "x\n9 (cargo";
        assert_eq!(GUEST_CENSUS_SCRIPT.matches(GLOB).count(), 1);
        let (ready_tx, ready_rx) = std::sync::mpsc::channel();
        let (done_tx, done_rx) = std::sync::mpsc::channel::<()>();
        let forger = std::thread::spawn(move || {
            std::fs::write("/proc/thread-self/comm", COMM).expect("a thread renames itself");
            let me = std::fs::read_link("/proc/thread-self").expect("/proc/thread-self");
            ready_tx.send(me).expect("the test waits");
            // Until the test is done, or has panicked and dropped its sender.
            let _ = done_rx.recv();
        });
        let me = ready_rx.recv().expect("the forger renamed itself");
        let tid: u32 = me
            .file_name()
            .and_then(|t| t.to_str())
            .and_then(|t| t.parse().ok())
            .expect("<pid>/task/<tid>");
        // A thread's `stat` is at `/proc/<tid>/stat` too, though `/proc` lists
        // only its process: the path the census's glob would print.
        let stat = format!("/proc/{tid}/stat");
        let comm = std::fs::read_to_string(format!("/proc/{tid}/comm")).expect("its comm");
        assert_eq!(comm, format!("{COMM}\n"), "the kernel keeps the newline");
        let pid = std::process::id();
        // As `sh` receives it: the login shell has turned each `\$` into `$`.
        let script = |paths: &str| {
            GUEST_CENSUS_SCRIPT
                .replacen(GLOB, paths, 1)
                .replace("\\$", "$")
        };
        let split = script(&format!("/proc/{pid}/stat {stat}"));
        let shells: [&[&str]; 4] = [&["sh"], &["dash"], &["bash"], &["busybox", "sh"]];
        let mut ran = 0;
        for shell in shells {
            let out = match std::process::Command::new(shell[0])
                .args(&shell[1..])
                .arg("-c")
                .arg(&split)
                .output()
            {
                Ok(out) => String::from_utf8_lossy(&out.stdout).into_owned(),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
                Err(e) => panic!("{shell:?}: {e}"),
            };
            ran += 1;
            let section = split_guest_output(&out)
                .1
                .unwrap_or_else(|| panic!("{shell:?}: no census section: {out}"));
            // Whatever state the forger is in when it is read.
            assert!(
                section
                    .lines()
                    .any(|l| l.starts_with("9 (cargo) ") && parse_proc_stat(l).is_some()),
                "{shell:?}: the line it would split off is in the section, and parses: {section}"
            );
            let tick = parse_guest_section(section)
                .unwrap_or_else(|why| panic!("{shell:?}: a whole table parses: {why}: {section}"));
            let read: Vec<(u32, &str)> = tick
                .stats
                .iter()
                .map(|p| (p.pid, p.comm.as_str()))
                .collect();
            assert_eq!(read.len(), 2, "{shell:?}: {read:?}");
            assert!(
                read.contains(&(tid, COMM)),
                "{shell:?}: read whole, as itself: {read:?}"
            );
            assert!(read.iter().any(|(p, _)| *p == pid), "{shell:?}: {read:?}");
            assert!(
                !read.iter().any(|(p, c)| *p == 9 || *c == "cargo"),
                "{shell:?}: nothing forged: {read:?}"
            );
        }
        drop(done_tx);
        forger.join().expect("the forger ends");
        assert!(ran >= 1, "no POSIX sh to run the census under");
    }

    /// The `proc` mount line of a `/proc` that hides no process.
    const PROC_MOUNT: &str = "proc /proc proc rw,nosuid,nodev,noexec,relatime 0 0";

    fn guest_section(
        total: [u64; 8],
        procs: &[(u32, u32, &str, u64, u64)],
        cgroups: &str,
        units: &str,
    ) -> String {
        let cpu = total
            .iter()
            .map(u64::to_string)
            .collect::<Vec<_>>()
            .join(" ");
        let mut s = format!(
            "\n4096\n100\ncpu  {cpu} 0 0\nbtime 1700000000\n{PROC_MOUNT}\n{GUEST_PROCS_MARKER}\n"
        );
        for (i, (pid, ppid, comm, ticks, start)) in procs.iter().enumerate() {
            // `head -v`'s framing: a blank line ahead of every header but the
            // first.
            let gap = if i == 0 { "" } else { "\n" };
            s.push_str(&format!(
                "{gap}==> /proc/{pid}/stat <==\n{pid} ({comm}) S {ppid} 0 0 0 -1 0 0 0 0 0 {ticks} 0 0 0 20 0 1 0 {start} 0 10\n"
            ));
        }
        s.push_str(&format!(
            "{GUEST_RC_MARKER} 1\n{GUEST_STAT_ERR_MARKER} \n{GUEST_CGROUP_MARKER}\n{cgroups}"
        ));
        s.push_str(&format!(
            "{GUEST_RC_MARKER} 0\n{GUEST_UNIT_MARKER}\n{units}{GUEST_RC_MARKER} 0\n"
        ));
        s
    }

    #[test]
    fn the_guest_census_is_unknown_cpu_then_a_measured_share() {
        let unit = "actions.runner.o-r.spaceship-1.service";
        let cg = format!(
            "==> /proc/2/cgroup <==\n0::/system.slice/{unit}\n\n==> /proc/3/cgroup <==\n0::/system.slice/{unit}\n\n==> /proc/4/cgroup <==\n0::/system.slice/{unit}\n"
        );
        let usage = |usec: u64| {
            format!("==> /sys/fs/cgroup/system.slice/{unit}/cpu.stat <==\nusage_usec {usec}\nuser_usec 0\n")
        };
        let mut g = GuestCensus::default();
        let first = g
            .take(&guest_section(
                [0, 0, 0, 1000, 0, 0, 0, 0],
                &[
                    (1, 0, "init", 0, 1),
                    (2, 1, "Runner.Listener", 10, 2),
                    (3, 2, "Runner.Worker", 0, 3),
                ],
                &cg,
                &usage(1_000_000),
            ))
            .expect("first tick");
        assert!(first.iter().all(|e| e.cpu_pct.is_none()), "{first:?}");

        // 1000 jiffies later: the worker and a new rustc (started this
        // interval, so all its ticks count) burn 400 + 100 of them; the unit's
        // cgroup saw 6 s = 600 jiffies, 100 of them in a child already gone.
        let second = g
            .take(&guest_section(
                [500, 0, 0, 1500, 0, 0, 0, 0],
                &[
                    (1, 0, "init", 0, 1),
                    (2, 1, "Runner.Listener", 10, 2),
                    (3, 2, "Runner.Worker", 400, 3),
                    (4, 3, "rustc", 100, 900),
                ],
                &cg,
                &usage(7_000_000),
            ))
            .expect("second tick");
        let job = second
            .iter()
            .find(|e| e.class == "gh_actions_job")
            .expect("job");
        assert_eq!(
            job.cpu_pct,
            Some(60.0),
            "the unit's figure, exited child included"
        );
        assert_eq!(
            job.proc_count,
            Some(3),
            "listener, worker and the rustc under it"
        );
        assert_eq!(job.root_count, Some(1));
        assert_eq!(job.rss_bytes, Some(3 * 10 * 4096));
        let other = second.iter().find(|e| e.class == "other").expect("init");
        assert_eq!(other.cpu_pct, Some(0.0));
    }

    /// A short-lived process seen once is counted in full: everything it did
    /// happened inside the interval it first appeared in.
    #[test]
    fn a_process_first_seen_is_counted_whole() {
        let mut g = GuestCensus::default();
        g.take(&guest_section(
            [0, 0, 0, 1000, 0, 0, 0, 0],
            &[(1, 0, "init", 0, 1)],
            "",
            "",
        ))
        .expect("first tick");
        let second = g
            .take(&guest_section(
                [300, 0, 0, 1700, 0, 0, 0, 0],
                &[(1, 0, "init", 0, 1), (50, 1, "rustc", 250, 1200)],
                "",
                "",
            ))
            .expect("second tick");
        let build = second
            .iter()
            .find(|e| e.class == "cargo_build")
            .expect("build");
        assert_eq!(build.cpu_pct, Some(25.0));
    }

    #[test]
    fn a_missing_killed_or_unusable_guest_section_is_no_census() {
        let (head, census) = split_guest_output("MemTotal: 1 kB\n");
        assert_eq!(head, "MemTotal: 1 kB\n");
        assert!(census.is_none());

        let probe = format!(
            "MemTotal: 1 kB\n{GUEST_MARKER}\n4096\n100\ncpu  1 2 3 4 5 6 7 8\n{PROC_MOUNT}\n{GUEST_PROCS_MARKER}\n{GUEST_RC_MARKER} 0\n{GUEST_STAT_ERR_MARKER} \n\
             {GUEST_CGROUP_MARKER}\n{GUEST_RC_MARKER} 0\n{GUEST_UNIT_MARKER}\n"
        );
        let (head, census) = split_guest_output(&probe);
        assert_eq!(head, "MemTotal: 1 kB\n");
        assert!(
            GuestCensus::default()
                .take(census.expect("section"))
                .is_none(),
            "a section with no process is UNKNOWN, never an empty census"
        );

        // A process-table read killed by its in-guest bound is partial: no census.
        let killed = guest_section([0, 0, 0, 1000, 0, 0, 0, 0], &[(1, 0, "init", 0, 1)], "", "")
            .replacen(
                &format!("{GUEST_RC_MARKER} 1"),
                &format!("{GUEST_RC_MARKER} 137"),
                1,
            );
        assert!(GuestCensus::default().take(&killed).is_none());

        // A killed unit read only forgoes the unit figures.
        let units_killed =
            guest_section([0, 0, 0, 1000, 0, 0, 0, 0], &[(1, 0, "init", 0, 1)], "", "").replacen(
                &format!("{GUEST_UNIT_MARKER}\n{GUEST_RC_MARKER} 0"),
                &format!("{GUEST_UNIT_MARKER}\n{GUEST_RC_MARKER} 124"),
                1,
            );
        assert!(GuestCensus::default().take(&units_killed).is_some());
    }

    #[test]
    fn a_guest_without_user_hz_still_takes_a_census() {
        let section = format!(
            "\n4096\ncpu  1 2 3 4 5 6 7 8\n{PROC_MOUNT}\n{GUEST_PROCS_MARKER}\n==> /proc/1/stat <==\n1 (init) S 0 1 1 0 -1 0 0 0 0 0 5 5 0 0 20 0 1 0 1 1000 10\n\
             {GUEST_RC_MARKER} 0\n{GUEST_STAT_ERR_MARKER} \n{GUEST_CGROUP_MARKER}\n{GUEST_RC_MARKER} 0\n{GUEST_UNIT_MARKER}\n"
        );
        let tick = parse_guest_section(&section).expect("tick");
        assert_eq!(tick.clk_tck, None);
        assert_eq!(tick.stats.len(), 1);
    }

    #[test]
    fn guest_unit_usage_prefers_the_unified_hierarchy() {
        let text = "==> /sys/fs/cgroup/cpu,cpuacct/system.slice/actions.runner.a.b.service/cpu.stat <==\n\
                    nr_periods 0\n\n\
                    ==> /sys/fs/cgroup/unified/system.slice/actions.runner.a.b.service/cpu.stat <==\n\
                    usage_usec 42\n\n\
                    ==> /sys/fs/cgroup/system.slice/not-a-runner.service/cpu.stat <==\nusage_usec 7\n";
        let u = parse_guest_unit_usage(text);
        assert_eq!(u.get("/system.slice/actions.runner.a.b.service"), Some(&42));
        assert_eq!(u.len(), 1);
    }

    #[test]
    fn the_guest_probe_never_reads_argv_or_environment() {
        for w in GUEST_PROBE_WORDS {
            assert!(
                !w.contains("cmdline") && !w.contains("environ") && !w.contains("cwd"),
                "{w}"
            );
        }
    }

    /// The whole section is killed at its steps' bounds plus the slack for its
    /// unbounded steps; the probe's timeout grows by that plus the longest
    /// step (which can outlive the kill), and every bounded step is followed
    /// by its exit status.
    #[test]
    fn the_guest_census_budget_is_the_sum_of_its_bounds_and_slack() {
        let bounds = [GUEST_STAT_SECS, GUEST_CGROUP_SECS, GUEST_UNIT_SECS];
        let parsed: Vec<u64> = bounds
            .iter()
            .map(|s| s.parse::<u64>().expect("whole seconds"))
            .collect();
        let secs: u64 = parsed.iter().sum();
        let section: u64 = GUEST_SECTION_SECS.parse().expect("whole seconds");
        assert_eq!(section, secs + GUEST_UNBOUNDED_SLACK_SECS);
        assert_eq!(Some(&GUEST_LONGEST_STEP_SECS), parsed.iter().max());
        assert_eq!(
            GUEST_CENSUS_BUDGET,
            Duration::from_secs(section + GUEST_LONGEST_STEP_SECS)
        );
        assert_eq!(
            GUEST_PROBE_WORDS[..7],
            [";", "timeout", "-s", "KILL", GUEST_SECTION_SECS, "sh", "-c"],
            "the whole section runs under its own bound"
        );
        assert_eq!(
            GUEST_CENSUS_SCRIPT.matches("timeout -s KILL ").count(),
            bounds.len()
        );
        for b in bounds {
            assert!(GUEST_CENSUS_SCRIPT.contains(&format!("timeout -s KILL {b} ")));
        }
        assert_eq!(
            GUEST_CENSUS_SCRIPT
                .matches(&format!("{GUEST_RC_MARKER} \\$?"))
                .count(),
            bounds.len()
        );
    }

    /// The outer (login) shell must hand the script to `sh` untouched: no
    /// `"` (Rust would escape it), no backslash but the `\$` every outer
    /// shell turns into `$`, and spaces in it so it is quoted at all.
    #[test]
    fn the_guest_script_survives_any_login_shell() {
        let (script, words) = GUEST_PROBE_WORDS.split_last().expect("words");
        assert_eq!(*script, GUEST_CENSUS_SCRIPT, "the script is the last word");
        for w in words {
            assert!(
                !w.contains([' ', '\t', '"', '$', '\\', '\'', '*']),
                "{w}: quoted or expanded"
            );
        }
        assert!(!GUEST_CENSUS_SCRIPT.contains('"'));
        assert_eq!(
            GUEST_CENSUS_SCRIPT.matches('\\').count(),
            GUEST_CENSUS_SCRIPT.matches("\\$").count(),
            "every backslash escapes a `$`"
        );
        assert!(!GUEST_CENSUS_SCRIPT.ends_with('\\'));
        assert!(
            GUEST_CENSUS_SCRIPT.contains(' '),
            "Rust quotes only an argument with a space"
        );
        assert_eq!(
            GUEST_CENSUS_SCRIPT.matches('$').count(),
            GUEST_CENSUS_SCRIPT.matches("\\$").count(),
            "no unescaped `$` for the login shell to expand"
        );
    }

    /// The command line `wsl.exe` forwards, as Rust's Windows quoting builds
    /// it for these words: an argument with a space or tab is wrapped in
    /// double quotes (the script holds no `"` and ends in no backslash, so
    /// nothing inside needs escaping).
    #[cfg(target_os = "linux")]
    fn windows_command_line(words: &[&str]) -> String {
        words
            .iter()
            .map(|w| {
                assert!(!w.contains('"'));
                if w.is_empty() || w.contains([' ', '\t']) {
                    format!("\"{w}\"")
                } else {
                    (*w).to_string()
                }
            })
            .collect::<Vec<_>>()
            .join(" ")
    }

    /// Live: the probe exactly as `wsl.exe` hands it to a login shell, run
    /// through every login shell this machine has, yields the meminfo head
    /// AND a census section that parses — page size, `cpu` and `btime`, and
    /// the process table.
    #[cfg(target_os = "linux")]
    #[test]
    fn the_guest_probe_runs_the_same_under_every_login_shell() {
        let mut words = vec!["cat", "/proc/meminfo"];
        words.extend_from_slice(GUEST_PROBE_WORDS);
        let line = windows_command_line(&words);
        let mut ran = 0;
        for shell in ["sh", "bash", "zsh", "fish"] {
            let out = match std::process::Command::new(shell)
                .arg("-c")
                .arg(&line)
                .output()
            {
                Ok(out) => out,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
                Err(e) => panic!("{shell}: {e}"),
            };
            ran += 1;
            let text = String::from_utf8_lossy(&out.stdout);
            let (head, section) = split_guest_output(&text);
            assert!(head.contains("MemTotal:"), "{shell}: {head}");
            let section = section.unwrap_or_else(|| panic!("{shell}: no census section"));
            let tick = parse_guest_section(section)
                .unwrap_or_else(|why| panic!("{shell}: {why}: {section}"));
            assert!(tick.boot_time.is_some(), "{shell}: btime");
            assert!(tick.stats.len() > 1, "{shell}: process table");
            let statuses: Vec<&str> = section.lines().filter_map(rc_line_status).collect();
            assert_eq!(statuses.len(), 3, "{shell}: every read's status arrived");
            assert!(
                statuses.iter().all(|rc| matches!(*rc, "0" | "1")),
                "{shell}: a bounded read did not run whole: {statuses:?}"
            );
            assert_eq!(
                section.lines().filter_map(stat_err_line).count(),
                1,
                "{shell}: the stat filter ran"
            );
        }
        assert!(ran >= 1, "no POSIX shell to run the probe under");
    }

    /// The module must never load argv, environment or cwd. Structural: the
    /// production half of this file names none of the accessors, no refresh
    /// that would load them wholesale, and — on macOS, where any `sysinfo`
    /// process refresh reads `KERN_PROCARGS2` — no `sysinfo` at all.
    #[test]
    fn production_code_never_touches_argv_env_or_cwd() {
        const SRC: &str = include_str!("workload_census.rs");
        // Code only: the docs above name what is avoided, and why.
        let prod: String = SRC
            .split_once("\n#[cfg(test)]")
            .map_or(SRC, |(a, _)| a)
            .lines()
            .filter(|l| !l.trim_start().starts_with("//"))
            .collect::<Vec<_>>()
            .join("\n");
        for forbidden in [
            ".cmd()",
            ".environ()",
            ".cwd()",
            ".exe()",
            "with_cmd",
            "with_environ",
            "with_cwd",
            "with_exe",
            "ProcessRefreshKind::everything",
            "UpdateKind::Always",
            "UpdateKind::OnlyIfNotSet",
            "/cmdline",
            "/environ",
            "KERN_PROCARGS",
            "proc_pidpath",
        ] {
            assert!(
                !prod.contains(forbidden),
                "production code must not use {forbidden}"
            );
        }
        // Every macOS-only item, from its `cfg` to its closing brace.
        let macos: Vec<&str> = prod
            .split("#[cfg(target_os = \"macos\")]")
            .skip(1)
            .map(|item| item.split("\n}\n").next().unwrap_or(item))
            .collect();
        assert!(macos.len() >= 4, "the macOS host lane must exist");
        for item in macos {
            assert!(
                !item.contains("sysinfo::"),
                "the macOS lane must not use sysinfo: {item}"
            );
        }
    }

    #[test]
    fn only_an_explicit_zero_engages_the_kill_switch() {
        assert!(kill_switch_engaged(Some("0")));
        assert!(kill_switch_engaged(Some(" 0\n")));
        assert!(!kill_switch_engaged(None));
        assert!(!kill_switch_engaged(Some("1")));
        assert!(!kill_switch_engaged(Some("false")));
        assert!(!kill_switch_engaged(Some("")));
    }

    #[test]
    fn p95_of_a_window() {
        let w: VecDeque<Duration> = (1..=100).map(Duration::from_millis).collect();
        assert_eq!(p95(&w), Duration::from_millis(95));
        assert_eq!(p95(&VecDeque::new()), Duration::ZERO);
    }

    #[test]
    fn an_over_budget_p95_warns_once_per_period() {
        let mut t = CensusTimer::new();
        t.record(Duration::from_millis(10), 1);
        assert!(t.last_warned.is_none());
        t.record(Duration::from_millis(500), 1);
        let first = t.last_warned.expect("p95 over budget warns");
        t.record(Duration::from_millis(500), 1);
        assert_eq!(t.last_warned, Some(first), "not again inside the period");
    }

    /// Live: a census of THIS machine — two ticks, as the sampler takes them.
    /// Asserts only the invariants that hold on any box; the timing is printed
    /// (`--nocapture`) as the budget measurement.
    #[test]
    fn a_live_host_census_holds_its_invariants() {
        let mut h = HostCensus::new();
        let t0 = std::time::Instant::now();
        let first = h.take(None).expect("first tick");
        let d1 = t0.elapsed();
        assert!(first.iter().all(|e| e.cpu_pct.is_none()));
        assert!(!first.is_empty());
        let window = Duration::from_secs(2);
        std::thread::sleep(window);
        let t1 = std::time::Instant::now();
        let second = h.take(None).expect("second tick");
        let d2 = t1.elapsed();
        // Only Linux reads every process's CPU time; on macOS and Windows a
        // process the runner may not open nulls its class's share.
        #[cfg(target_os = "linux")]
        assert!(second.iter().all(|e| e.cpu_pct.is_some()));
        assert!(second.len() <= MAX_WORKLOAD_ENTRIES);
        // Shares are of the lane's capacity, so they sum to about 100 at most.
        // A loaded box reads somewhat over: the lane's own clock is read
        // before the process table, so each process's interval can run up to
        // one table read (`d2`) longer than the lane's, and each figure is
        // whole clock ticks. Neither comes near the `100 × CPUs` a per-CPU
        // share would sum to, which is what this guards.
        let skew = 100.0 * d2.as_secs_f64() / window.as_secs_f64();
        let bound = 100.0 + skew + 20.0;
        let total: f64 = second.iter().filter_map(|e| e.cpu_pct).sum();
        assert!(
            total <= bound,
            "{total} > {bound} (second tick read in {d2:?})"
        );
        // `filter_map`: the macOS/Windows `claude_session` placeholder has none.
        let procs: u32 = second.iter().filter_map(|e| e.proc_count).sum();
        println!(
            "host census: {procs} processes, first tick {d1:?}, second tick {d2:?}; {second:?}"
        );
    }
}
