//! The DYNAMIC per-GPU axes of the host-lane resource sample (plan
//! `2026-10-01-fleet-capacity-page-finds-the-bottleneck-and-the-idle-hardware`,
//! Decision 3 and Phase 2, "GPU half"; wire contract pinned by the plan's
//! amendment of 2026-10-23 and enforced by coord's `sanitize_gpu`).
//!
//! The static inventory (`coord.computers.gpus`) is
//! [`crate::fleet::computer::gpu`]'s. This module adds what changes per tick:
//! utilisation, VRAM in use, power draw and temperature per GPU, from
//!
//! ```text
//! nvidia-smi --query-gpu=index,utilization.gpu,memory.used,power.draw,temperature.gpu --format=csv,noheader,nounits
//! ```
//!
//! and per-process VRAM from `--query-compute-apps=pid,used_memory`. Both run
//! through [`gpu::nvidia_smi`] — the inventory's own runner, so the timeout,
//! the stdout cap, the PATH-then-WSL lookup and the wedged-process guard are
//! one mechanism: a wedged `nvidia-smi` from either caller blocks every later
//! spawn from both.
//!
//! ## The wire
//!
//! `gpu` is an array of at most [`gpu::MAX_GPUS`] entries, each with EXACTLY
//! the keys `index`, `util_pct`, `mem_used_bytes`, `power_w`, `temp_c`
//! ([`GpuAxes`]). `index` and `mem_used_bytes` are JSON integers (the driver
//! reports MiB; this module converts to bytes). A per-field `[N/A]` /
//! `[Not Supported]` is `null` for that field, never `0`. An idle GPU at 0 %
//! IS a measured zero.
//!
//! | Reading                                         | `gpu` on the wire     |
//! |-------------------------------------------------|-----------------------|
//! | every row parsed                                | the array             |
//! | no `nvidia-smi` installed (every candidate)     | `"not_supported"`     |
//! | timeout, spawn error, non-zero exit, wedged     | absent (UNKNOWN)      |
//! | malformed / short row, empty field, bad or      | absent (UNKNOWN)      |
//! | duplicate index                                 |                       |
//! | more than [`gpu::MAX_GPUS`] rows, or zero rows  | absent (UNKNOWN)      |
//! | `QONTINUI_WORKLOAD_CENSUS=0`                    | absent                |
//! | runner inside a WSL guest (host lane owns it)   | absent                |
//! | a second caller while a run is in flight        | absent                |
//!
//! coord stores `"not_supported"` and an absent key alike as NULL and counts
//! neither as a decline. **Never 0 for an unmeasured value.**
//!
//! Zero rows from a run that exited 0 is UNKNOWN, not a measured `[]`: a
//! query that finds no device is expected to exit non-zero (a failed run,
//! already UNKNOWN), so an exit-0 run with no rows is not a reading, and
//! "this host has no GPU" is the static inventory's claim to make — which it
//! makes only on positive absence evidence ([`gpu::decide`]).
//!
//! ## No `measured["gpu"]` entry — deliberately
//!
//! The sample's `measured` manifest is NOT given a `gpu` axis. coord's
//! `validate_measured` (`crates/coord/src/device_resource_samples.rs`,
//! `MEASURED_AXES`) refuses an unknown axis name, and `validate_item` then
//! drops the WHOLE host-lane row — memory, disk, saturation and all. Its
//! `MEASURED_AXES` does not carry `gpu`, and coord#3473 (the ingest of this
//! column) does not add it. The `gpu` value already says which absence it is
//! (`"not_supported"` vs absent), so nothing is lost on the wire. Add the
//! manifest entry only after coord accepts the axis; the test
//! `the_host_lane_manifest_names_only_axes_coord_accepts` in
//! `resource_sample` fails on a `gpu` manifest entry until its copy of
//! coord's list is extended with coord's.
//!
//! ## Host lane only, one writer per GPU
//!
//! Only `resource_sample`'s host lane carries `gpu` (coord nulls it on any
//! other lane and counts a decline). And a runner INSIDE a WSL guest leaves it
//! to the Windows host's runner, following the inventory's one-writer rule
//! (`super::computer::host_report` sends `gpus: null` from a guest): the guest
//! sees the host's GPUs through `/dev/dxg`, so publishing them from both
//! devices would double-count every card in a fleet VRAM sum.
//!
//! ## Cadence and cost
//!
//! Taken once per sample tick (30 s), never cached — the inventory's 300 s
//! cache would make the axes five minutes stale. Single-flight: a caller
//! arriving while a run is in flight gets no reading rather than starting a
//! second `nvidia-smi`. Blocking: [`host_gpu`] forks, so it is called only
//! from `resource_sample::collect_host_lane`, which runs on the blocking pool.
//!
//! ## Kill switch
//!
//! Decision 6 puts the GPU axes under the workload census's off-switches:
//! `QONTINUI_WORKLOAD_CENSUS=0` (exactly `0`, trimmed) stops them here. The
//! tenant control `workload_census_enabled` is read by the fleet-policy
//! poller of qontinui-runner#2362 (`workload_census::census_enabled`), which
//! is not on this branch; when it lands, [`host_gpu`] and
//! `per_process::measure_vram_by_pid` should be gated on that predicate (it
//! folds both switches) rather than on the variable alone.

use std::collections::HashSet;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;

use serde::Serialize;

use super::computer::gpu::{self, SmiRun};

/// The dynamic query, verbatim (`memory.used` in MiB under `nounits`).
pub(crate) const QUERY_ARGS: [&str; 2] = [
    "--query-gpu=index,utilization.gpu,memory.used,power.draw,temperature.gpu",
    "--format=csv,noheader,nounits",
];

/// The machine kill switch shared with the workload census (Decision 6).
/// qontinui-runner#2362's `workload_census.rs` reads the same variable.
pub(crate) const KILL_SWITCH_ENV: &str = "QONTINUI_WORKLOAD_CENSUS";

/// The string coord's `sanitize_gpu` reads as "this host has no GPU probe".
pub(crate) const GPU_NOT_SUPPORTED: &str = "not_supported";

const MIB: u64 = 1024 * 1024;

/// One GPU's dynamic axes, exactly coord's five `gpu` entry keys. Every
/// `None` serializes as `null` (the key stays): unmeasured, never 0.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub(crate) struct GpuAxes {
    /// The driver's GPU index — the identity, unique within a reading.
    pub(crate) index: u32,
    /// `utilization.gpu`, percent 0..=100.
    pub(crate) util_pct: Option<f64>,
    /// `memory.used`, BYTES (the driver's MiB × 1024²).
    pub(crate) mem_used_bytes: Option<u64>,
    /// `power.draw`, watts.
    pub(crate) power_w: Option<f64>,
    /// `temperature.gpu`, degrees Celsius.
    pub(crate) temp_c: Option<f64>,
}

/// The value of the sample's `gpu` key when it is sent at all.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum GpuWire {
    /// A complete reading: one entry per GPU.
    Gpus(Vec<GpuAxes>),
    /// No NVIDIA tooling on this host: the exact string [`GPU_NOT_SUPPORTED`].
    NotSupported,
}

impl Serialize for GpuWire {
    fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        match self {
            GpuWire::Gpus(g) => g.serialize(s),
            GpuWire::NotSupported => s.serialize_str(GPU_NOT_SUPPORTED),
        }
    }
}

/// A driver "no value" spelling (`[N/A]`, `[Not Supported]`, ...) that is
/// NOT an empty field. `gpu::na` also reads an empty field as "no value";
/// here an empty field is malformed, so the row fails instead of publishing
/// `null` for a value the driver never said it lacked.
fn no_value(v: &str) -> bool {
    !v.trim().is_empty() && gpu::na(v)
}

/// A finite float field: `Some(None)` for a "no value" spelling,
/// `Some(Some(v))` for a value passing `ok`, `None` when malformed (an empty
/// field included).
fn float_field(v: &str, ok: impl Fn(f64) -> bool) -> Option<Option<f64>> {
    if no_value(v) {
        return Some(None);
    }
    let x: f64 = v.parse().ok()?;
    (x.is_finite() && ok(x)).then_some(Some(x))
}

/// A MiB field as bytes: `Some(None)` for a "no value" spelling, `None` when
/// malformed (an empty field included) or past what coord's integer column
/// holds (`i64::MAX`).
fn mib_field(v: &str) -> Option<Option<u64>> {
    if no_value(v) {
        return Some(None);
    }
    let bytes = v.parse::<u64>().ok()?.checked_mul(MIB)?;
    (bytes <= i64::MAX as u64).then_some(Some(bytes))
}

/// Parse one `index, util, mem, power, temp` row. `None` when the row is not
/// five fields, the index is not a non-negative integer, or any value is
/// neither a number in its domain nor a "no value" spelling.
fn parse_row(line: &str) -> Option<GpuAxes> {
    let f: Vec<&str> = line.split(',').map(str::trim).collect();
    let [index, util, mem, power, temp] = f.as_slice() else {
        return None;
    };
    Some(GpuAxes {
        index: index.parse().ok()?,
        util_pct: float_field(util, |x| (0.0..=100.0).contains(&x))?,
        mem_used_bytes: mib_field(mem)?,
        power_w: float_field(power, |x| x >= 0.0)?,
        temp_c: float_field(temp, |_| true)?,
    })
}

/// Parse the dynamic query's stdout from a run that exited 0. PURE.
///
/// `None` (UNKNOWN — no `gpu` array this tick) on ANY malformed row, a
/// duplicate index, more than [`gpu::MAX_GPUS`] rows, or zero rows: a reading
/// with a row dropped would publish an understated fleet as if complete.
pub(crate) fn parse_query_gpu(stdout: &str) -> Option<Vec<GpuAxes>> {
    parse_query_gpu_checked(stdout).ok()
}

/// Why [`parse_query_gpu`] refused a reading: a class (`malformed_row`,
/// `duplicate_index`, `too_many_rows`, `zero_rows`) and a detail.
type Refusal = (&'static str, String);

/// [`parse_query_gpu`], saying why a reading was refused. PURE.
fn parse_query_gpu_checked(stdout: &str) -> Result<Vec<GpuAxes>, Refusal> {
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    for line in stdout
        .lines()
        .map(|l| l.trim_start_matches('\u{feff}').trim())
    {
        if line.is_empty() {
            continue;
        }
        let g =
            parse_row(line).ok_or_else(|| ("malformed_row", line.chars().take(120).collect()))?;
        if !seen.insert(g.index) {
            return Err(("duplicate_index", g.index.to_string()));
        }
        out.push(g);
        if out.len() > gpu::MAX_GPUS {
            return Err(("too_many_rows", format!("more than {}", gpu::MAX_GPUS)));
        }
    }
    if out.is_empty() {
        return Err(("zero_rows", String::new()));
    }
    Ok(out)
}

/// The class of the last refused reading (`None` after a good one), so a
/// refusal is logged once per change rather than on every tick.
static LAST_REFUSAL: Mutex<Option<&'static str>> = Mutex::new(None);

/// Log a refused exit-0 reading once per change of its class: without it, a
/// driver printing output this parser does not understand leaves `gpu` off
/// on every tick with nothing saying why. At INFO, the runner's default
/// level, because it fires once per change and not per tick. The recovery
/// is logged too, so the last line never says UNKNOWN after readings return.
fn note_refusal(why: Option<&Refusal>) {
    let Ok(mut last) = LAST_REFUSAL.lock() else {
        return;
    };
    let class = why.map(|(c, _)| *c);
    if *last == class {
        return;
    }
    let was = std::mem::replace(&mut *last, class);
    match (why, was) {
        (Some((class, detail)), _) => tracing::info!(
            "fleet::gpu_sample: nvidia-smi exited 0 but its reading was refused \
             ({class}: {detail}) — gpu UNKNOWN until it changes"
        ),
        (None, Some(was)) => tracing::info!(
            "fleet::gpu_sample: nvidia-smi readings are accepted again (after {was})"
        ),
        (None, None) => {}
    }
}

/// The `gpu` value for one run. PURE but for [`note_refusal`]'s log line.
pub(crate) fn wire_from(run: SmiRun) -> Option<GpuWire> {
    match run {
        SmiRun::Stdout(s) => {
            let parsed = parse_query_gpu_checked(&s);
            note_refusal(parsed.as_ref().err());
            parsed.ok().map(GpuWire::Gpus)
        }
        SmiRun::Absent => Some(GpuWire::NotSupported),
        SmiRun::Failed => None,
    }
}

/// Whether this process takes the GPU readings at all: the kill switch is not
/// engaged (exactly `0`, trimmed, engages it — unset or anything else leaves
/// them on), and the runner is not inside a WSL guest, whose GPUs the Windows
/// host's runner already publishes. PURE.
pub(crate) fn sampling_owned(kill_switch: Option<&str>, host_kind: &str) -> bool {
    kill_switch.is_none_or(|v| v.trim() != "0") && host_kind != "wsl_guest"
}

/// Run `f` unless a run guarded by `flag` is already in flight, in which case
/// return `None` without running it. The flag is released even if `f` panics.
fn single_flight<T>(flag: &AtomicBool, f: impl FnOnce() -> T) -> Option<T> {
    if flag
        .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
        .is_err()
    {
        return None;
    }
    struct Release<'a>(&'a AtomicBool);
    impl Drop for Release<'_> {
        fn drop(&mut self) {
            self.0.store(false, Ordering::Release);
        }
    }
    let _release = Release(flag);
    Some(f())
}

/// One dynamic reading at a time, process-wide.
static QUERY_IN_FLIGHT: AtomicBool = AtomicBool::new(false);

/// [`host_gpu`] with its inputs explicit. PURE given `run`.
fn host_gpu_with(
    kill_switch: Option<&str>,
    host_kind: &str,
    flag: &AtomicBool,
    run: impl FnOnce(&[&str]) -> SmiRun,
) -> Option<GpuWire> {
    if !sampling_owned(kill_switch, host_kind) {
        return None;
    }
    single_flight(flag, || wire_from(run(&QUERY_ARGS))).flatten()
}

/// This host's `gpu` value for one sample tick (`None` = leave the key off).
/// BLOCKING: forks `nvidia-smi` (bounded by [`gpu::NVIDIA_SMI_TIMEOUT`] plus
/// the reap grace) — call it from the blocking pool only.
pub(crate) fn host_gpu() -> Option<GpuWire> {
    host_gpu_with(
        std::env::var(KILL_SWITCH_ENV).ok().as_deref(),
        super::computer::identity::host_kind(),
        &QUERY_IN_FLIGHT,
        gpu::nvidia_smi,
    )
}

/// Per-process VRAM (`--query-compute-apps`) for the workload census's
/// `workloads[].gpu_mem_bytes`.
///
/// Its only consumer, the census of qontinui-runner#2362
/// (`fleet/workload_census.rs`, `take(tick, vram_by_pid: Option<&HashMap<u32,
/// u64>>)`), is not on main, so nothing here runs on the 30 s tick yet:
/// forking a query nothing reads would cost every NVIDIA host a second
/// `nvidia-smi` per tick for nothing. The dead-code EXPECTATION below is for
/// exactly that seam, and it cannot outlive it: once #2362 calls
/// [`per_process::measure_vram_by_pid`] the expectation goes unfulfilled, which this crate
/// denies (`unfulfilled_lint_expectations`), so the build says to delete it.
#[cfg_attr(not(test), expect(dead_code))]
pub(crate) mod per_process {
    use std::collections::HashMap;
    use std::sync::atomic::AtomicBool;

    use super::{gpu, sampling_owned, single_flight, SmiRun, KILL_SWITCH_ENV, MIB};

    /// The per-process VRAM query (`used_memory` in MiB under `nounits`).
    pub(crate) const COMPUTE_APPS_ARGS: [&str; 2] = [
        "--query-compute-apps=pid,used_memory",
        "--format=csv,noheader,nounits",
    ];

    /// A "no processes" line `nvidia-smi` may print in place of rows. Not
    /// measured on this fleet; an empty stdout is read the same way.
    const NO_PROCESSES: &str = "no running processes found";

    /// Parse `--query-compute-apps=pid,used_memory` stdout from a run that
    /// exited 0 into BYTES of VRAM per pid, summed across GPUs (a process on
    /// two GPUs has a row on each). PURE.
    ///
    /// **Compute contexts only.** `--query-compute-apps` lists the active
    /// COMPUTE processes; a process holding VRAM only through a graphics
    /// context (a browser, a webview, a VM's display) has no row. So the map
    /// is complete for compute work and says nothing about graphics VRAM: a
    /// pid absent from it is "no compute VRAM", NOT "no VRAM". A consumer
    /// that publishes a missing pid as `gpu_mem_bytes: 0` must scope that
    /// field to compute VRAM (or publish `null` for pids the query cannot
    /// see) rather than read the map as every process's VRAM.
    ///
    /// * No rows, or only the "No running processes found" line → a MEASURED
    ///   empty map: no compute process holds VRAM.
    /// * Any `used_memory` that is a "no value" spelling → `None`: the driver
    ///   did not attribute that process's VRAM, and a partial map would
    ///   publish wrong zeros for the processes left out. So a driver that
    ///   NEVER attributes `used_memory` makes the map UNKNOWN on every tick
    ///   while a compute process runs; a consumer must treat that as a
    ///   standing UNKNOWN for the host, not a transient.
    /// * Any malformed row (an empty field included), or a sum past `u64` →
    ///   `None`.
    pub(crate) fn parse_compute_apps(stdout: &str) -> Option<HashMap<u32, u64>> {
        let lines: Vec<&str> = stdout
            .lines()
            .map(|l| l.trim_start_matches('\u{feff}').trim())
            .filter(|l| !l.is_empty())
            .collect();
        let mut by_pid: HashMap<u32, u64> = HashMap::new();
        if let [only] = lines.as_slice() {
            if only
                .trim_end_matches('.')
                .eq_ignore_ascii_case(NO_PROCESSES)
            {
                return Some(by_pid);
            }
        }
        for line in lines {
            let f: Vec<&str> = line.split(',').map(str::trim).collect();
            let [pid, used] = f.as_slice() else {
                return None;
            };
            let pid: u32 = pid.parse().ok()?;
            if gpu::na(used) {
                return None;
            }
            let bytes = used.parse::<u64>().ok()?.checked_mul(MIB)?;
            let sum = by_pid.entry(pid).or_insert(0);
            *sum = sum.checked_add(bytes)?;
        }
        Some(by_pid)
    }

    /// The per-process VRAM map for one run (`None` = UNKNOWN). No
    /// `nvidia-smi` is UNKNOWN too, never an empty map: an empty map reads as
    /// "no compute process holds VRAM" and would publish `gpu_mem_bytes: 0`
    /// for every class. PURE.
    pub(crate) fn vram_by_pid_from(run: SmiRun) -> Option<HashMap<u32, u64>> {
        match run {
            SmiRun::Stdout(s) => parse_compute_apps(&s),
            SmiRun::Absent | SmiRun::Failed => None,
        }
    }

    /// One per-process VRAM reading at a time, process-wide.
    static IN_FLIGHT: AtomicBool = AtomicBool::new(false);

    /// [`measure_vram_by_pid`] with its inputs explicit. PURE given `run`.
    pub(super) fn vram_by_pid_with(
        kill_switch: Option<&str>,
        host_kind: &str,
        flag: &AtomicBool,
        run: impl FnOnce(&[&str]) -> SmiRun,
    ) -> Option<HashMap<u32, u64>> {
        if !sampling_owned(kill_switch, host_kind) {
            return None;
        }
        single_flight(flag, || vram_by_pid_from(run(&COMPUTE_APPS_ARGS))).flatten()
    }

    /// This host's VRAM per pid, in bytes (`None` = UNKNOWN) — the
    /// `vram_by_pid` the census's `take(tick, vram_by_pid)` takes. BLOCKING,
    /// like [`super::host_gpu`]: call it from the blocking pool, on the same
    /// tick as the census, under the same kill switch.
    pub(crate) fn measure_vram_by_pid() -> Option<HashMap<u32, u64>> {
        vram_by_pid_with(
            std::env::var(KILL_SWITCH_ENV).ok().as_deref(),
            super::super::computer::identity::host_kind(),
            &IN_FLIGHT,
            gpu::nvidia_smi,
        )
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use super::per_process::{
        parse_compute_apps, vram_by_pid_from, vram_by_pid_with, COMPUTE_APPS_ARGS,
    };
    use super::*;

    fn axes(
        index: u32,
        util: Option<f64>,
        mib: Option<u64>,
        power: Option<f64>,
        temp: Option<f64>,
    ) -> GpuAxes {
        GpuAxes {
            index,
            util_pct: util,
            mem_used_bytes: mib.map(|m| m * MIB),
            power_w: power,
            temp_c: temp,
        }
    }

    #[test]
    fn the_queries_are_the_plans_queries() {
        assert_eq!(
            QUERY_ARGS,
            [
                "--query-gpu=index,utilization.gpu,memory.used,power.draw,temperature.gpu",
                "--format=csv,noheader,nounits"
            ]
        );
        assert_eq!(
            COMPUTE_APPS_ARGS,
            [
                "--query-compute-apps=pid,used_memory",
                "--format=csv,noheader,nounits"
            ]
        );
    }

    #[test]
    fn several_gpus_parse_with_mib_converted_to_bytes() {
        let out = "0, 3, 3561, 25.43, 45\r\n1, 97, 31000, 412.10, 81\n";
        assert_eq!(
            parse_query_gpu(out),
            Some(vec![
                axes(0, Some(3.0), Some(3561), Some(25.43), Some(45.0)),
                axes(1, Some(97.0), Some(31000), Some(412.10), Some(81.0)),
            ])
        );
        assert_eq!(
            parse_query_gpu("0, 0, 1, 0, 30\n").unwrap()[0].mem_used_bytes,
            Some(1_048_576),
            "MiB → bytes"
        );
    }

    #[test]
    fn an_idle_gpu_is_a_measured_zero() {
        let g = parse_query_gpu("0, 0, 0, 0.00, 0\n").unwrap();
        assert_eq!(g, vec![axes(0, Some(0.0), Some(0), Some(0.0), Some(0.0))]);
    }

    #[test]
    fn na_and_not_supported_fields_are_null_not_zero() {
        let g = parse_query_gpu("0, [N/A], [Not Supported], [N/A], [Not Supported]\n").unwrap();
        assert_eq!(g, vec![axes(0, None, None, None, None)]);
        let g = parse_query_gpu("2, 5, [N/A], [Not Supported], 40\n").unwrap();
        assert_eq!(g, vec![axes(2, Some(5.0), None, None, Some(40.0))]);
        // A negative temperature is a finite reading, not a malformed one.
        assert_eq!(
            parse_query_gpu("0, 1, 1, 1, -5\n").unwrap()[0].temp_c,
            Some(-5.0)
        );
    }

    #[test]
    fn a_bad_index_or_any_malformed_row_fails_the_whole_reading() {
        for bad in [
            // index: not an integer, negative, missing, n/a, duplicated
            "0.5, 3, 3561, 25.43, 45\n",
            "-1, 3, 3561, 25.43, 45\n",
            ", 3, 3561, 25.43, 45\n",
            "[N/A], 3, 3561, 25.43, 45\n",
            "0, 3, 3561, 25.43, 45\n0, 4, 100, 30.0, 50\n",
            // short and long rows
            "0, 3, 3561, 25.43\n",
            "0, 3, 3561, 25.43, 45, 1\n",
            // a value that is neither a number nor an n/a spelling
            "0, busy, 3561, 25.43, 45\n",
            "0, 3, lots, 25.43, 45\n",
            "0, 3, 3561.5, 25.43, 45\n",
            "0, 3, -1, 25.43, 45\n",
            "0, 3, 3561, -2.0, 45\n",
            "0, NaN, 3561, 25.43, 45\n",
            // an EMPTY field is malformed, never a null for that axis
            "0, , 3561, 25.43, 45\n",
            "0, 3, , 25.43, 45\n",
            "0, 3, 3561, , 45\n",
            "0, 3, 3561, 25.43, \n",
            "0, 3, 3561, inf, 45\n",
            "0, 3, 3561, 25.43, NaN\n",
            // out of the percentage domain
            "0, 101, 3561, 25.43, 45\n",
            // a MiB count whose bytes overflow coord's integer column
            "0, 3, 99999999999999999, 25.43, 45\n",
            // the human-readable error text, if it ever exits 0
            "No devices were found\n",
        ] {
            assert_eq!(parse_query_gpu(bad), None, "{bad:?}");
        }
        // One good row does not rescue a bad one.
        assert_eq!(parse_query_gpu("0, 3, 3561, 25.43, 45\nbroken\n"), None);
    }

    #[test]
    fn more_than_max_gpus_or_zero_rows_is_unknown() {
        let rows =
            |n: usize| -> String { (0..n).map(|i| format!("{i}, 1, 1, 1.0, 30\n")).collect() };
        assert_eq!(
            parse_query_gpu(&rows(gpu::MAX_GPUS)).map(|g| g.len()),
            Some(16)
        );
        assert_eq!(parse_query_gpu(&rows(gpu::MAX_GPUS + 1)), None);
        assert_eq!(parse_query_gpu(""), None);
        assert_eq!(parse_query_gpu("\n\r\n  \n"), None);
    }

    /// A refused exit-0 reading says why, so its once-per-change log line
    /// names the cause rather than leaving `gpu` off in silence.
    #[test]
    fn a_refused_reading_names_its_class() {
        let class = |s: &str| parse_query_gpu_checked(s).err().map(|(c, _)| c);
        assert_eq!(class("0, 3, 3561, 25.43, 45\n"), None);
        assert_eq!(class("0, 3, 3561, 25.43\n"), Some("malformed_row"));
        assert_eq!(
            parse_query_gpu_checked("0, 3, 3561, 25.43\n")
                .unwrap_err()
                .1,
            "0, 3, 3561, 25.43"
        );
        assert_eq!(
            class("0, 3, 3561, 25.43, 45\n0, 1, 1, 1, 1\n"),
            Some("duplicate_index")
        );
        let rows = (0..=gpu::MAX_GPUS)
            .map(|i| format!("{i}, 1, 1, 1, 1\n"))
            .collect::<String>();
        assert_eq!(class(&rows), Some("too_many_rows"));
        assert_eq!(class(""), Some("zero_rows"));
    }

    #[test]
    fn each_run_outcome_maps_to_its_wire_value() {
        assert_eq!(
            wire_from(SmiRun::Stdout("0, 3, 3561, 25.43, 45\n".into())),
            Some(GpuWire::Gpus(vec![axes(
                0,
                Some(3.0),
                Some(3561),
                Some(25.43),
                Some(45.0)
            )]))
        );
        assert_eq!(wire_from(SmiRun::Absent), Some(GpuWire::NotSupported));
        assert_eq!(wire_from(SmiRun::Failed), None);
        assert_eq!(wire_from(SmiRun::Stdout("garbage\n".into())), None);
        assert_eq!(wire_from(SmiRun::Stdout(String::new())), None);
    }

    /// The exact five keys, the integers as JSON integers, the nulls kept as
    /// keys — coord's `sanitize_gpu` drops a whole entry for an extra key or a
    /// non-integer `index`, and nulls a float `mem_used_bytes`.
    #[test]
    fn the_wire_shape_is_coords_shape() {
        let v = serde_json::to_value(GpuWire::Gpus(vec![
            axes(0, Some(3.0), Some(3561), Some(25.43), Some(45.0)),
            axes(1, None, None, None, None),
        ]))
        .unwrap();
        let entries = v.as_array().expect("an array");
        assert_eq!(entries.len(), 2);
        for e in entries {
            let mut keys: Vec<&str> = e.as_object().unwrap().keys().map(String::as_str).collect();
            keys.sort_unstable();
            assert_eq!(
                keys,
                ["index", "mem_used_bytes", "power_w", "temp_c", "util_pct"]
            );
            assert!(e["index"].is_u64(), "index must be a JSON integer: {e}");
        }
        assert!(v[0]["mem_used_bytes"].is_u64(), "an integer, never a float");
        assert_eq!(v[0]["mem_used_bytes"], 3561 * MIB);
        assert_eq!(v[0]["util_pct"], 3.0);
        assert_eq!(v[0]["power_w"], 25.43);
        assert_eq!(v[0]["temp_c"], 45.0);
        for k in ["util_pct", "mem_used_bytes", "power_w", "temp_c"] {
            assert!(v[1][k].is_null(), "{k} must stay null: {v}");
        }
        assert_eq!(
            serde_json::to_value(GpuWire::NotSupported).unwrap(),
            serde_json::json!("not_supported")
        );
    }

    #[test]
    fn compute_apps_sum_per_pid_across_gpus_in_bytes() {
        let m = parse_compute_apps("4242, 1024\n77, 512\n4242, 2048\n").unwrap();
        assert_eq!(m.len(), 2);
        assert_eq!(m[&4242], 3072 * MIB);
        assert_eq!(m[&77], 512 * MIB);
    }

    #[test]
    fn no_running_processes_is_a_measured_empty_map() {
        assert_eq!(parse_compute_apps(""), Some(HashMap::new()));
        assert_eq!(parse_compute_apps("\n  \n"), Some(HashMap::new()));
        assert_eq!(
            parse_compute_apps("No running processes found\n"),
            Some(HashMap::new())
        );
        assert_eq!(
            parse_compute_apps("No running processes found.\r\n"),
            Some(HashMap::new())
        );
    }

    #[test]
    fn an_na_used_memory_or_a_malformed_row_makes_the_whole_map_unknown() {
        // The driver did not attribute this process's VRAM.
        assert_eq!(parse_compute_apps("4242, [N/A]\n"), None);
        // An empty used_memory is malformed, never "no value".
        assert_eq!(parse_compute_apps("4242, \n"), None);
        // One unattributed row poisons the rest: a partial map is wrong zeros.
        assert_eq!(parse_compute_apps("4242, 1024\n77, [N/A]\n"), None);
        assert_eq!(parse_compute_apps("4242, [Not Supported]\n"), None);
        for bad in [
            "4242\n",
            "4242, 1024, 9\n",
            "pid, 1024\n",
            "-1, 1024\n",
            "4242, lots\n",
            "4242, 1.5\n",
            "4242, 99999999999999999999\n",
            // the message beside a real row is not the empty answer
            "No running processes found\n4242, 1024\n",
        ] {
            assert_eq!(parse_compute_apps(bad), None, "{bad:?}");
        }
        // Overflowing the per-pid sum is UNKNOWN, never a wrapped number.
        let huge = (u64::MAX / MIB).to_string();
        assert_eq!(parse_compute_apps(&format!("1, {huge}\n1, {huge}\n")), None);
    }

    #[test]
    fn no_nvidia_smi_is_unknown_vram_never_an_empty_map() {
        assert_eq!(vram_by_pid_from(SmiRun::Absent), None);
        assert_eq!(vram_by_pid_from(SmiRun::Failed), None);
        assert_eq!(
            vram_by_pid_from(SmiRun::Stdout(String::new())),
            Some(HashMap::new())
        );
    }

    #[test]
    fn the_kill_switch_and_a_wsl_guest_take_no_reading() {
        assert!(sampling_owned(None, "host"));
        assert!(sampling_owned(Some("1"), "host"));
        assert!(
            sampling_owned(Some("off"), "host"),
            "only exactly 0 engages"
        );
        assert!(sampling_owned(None, "container"));
        assert!(!sampling_owned(Some("0"), "host"));
        assert!(!sampling_owned(Some(" 0\n"), "host"));
        assert!(!sampling_owned(None, "wsl_guest"));

        // Neither gate forks anything.
        let flag = AtomicBool::new(false);
        let never = |_: &[&str]| -> SmiRun { panic!("must not run nvidia-smi") };
        assert_eq!(host_gpu_with(Some("0"), "host", &flag, never), None);
        assert_eq!(host_gpu_with(None, "wsl_guest", &flag, never), None);
        assert_eq!(vram_by_pid_with(Some("0"), "host", &flag, never), None);
        assert_eq!(vram_by_pid_with(None, "wsl_guest", &flag, never), None);
    }

    #[test]
    fn each_reading_runs_its_own_query_once() {
        let flag = AtomicBool::new(false);
        let owned = |a: &[&str]| -> Vec<String> { a.iter().map(|s| s.to_string()).collect() };
        let asked: std::cell::RefCell<Vec<Vec<String>>> = std::cell::RefCell::new(Vec::new());
        let r = host_gpu_with(None, "host", &flag, |a| {
            asked.borrow_mut().push(owned(a));
            SmiRun::Stdout("0, 3, 3561, 25.43, 45\n".into())
        });
        assert!(matches!(r, Some(GpuWire::Gpus(ref g)) if g.len() == 1));
        let m = vram_by_pid_with(None, "host", &flag, |a| {
            asked.borrow_mut().push(owned(a));
            SmiRun::Stdout("4242, 1\n".into())
        });
        assert_eq!(m.map(|m| m[&4242]), Some(MIB));
        assert_eq!(
            *asked.borrow(),
            vec![owned(&QUERY_ARGS), owned(&COMPUTE_APPS_ARGS)]
        );
        assert!(!flag.load(Ordering::Acquire), "released after each run");
    }

    /// A caller arriving while a run is in flight gets no reading and starts
    /// no second `nvidia-smi`; the flag is released afterwards, even after a
    /// panic inside the run.
    #[test]
    fn a_caller_arriving_mid_run_never_starts_a_second() {
        let flag = AtomicBool::new(false);
        let runs = std::cell::Cell::new(0);
        let outer = host_gpu_with(None, "host", &flag, |_| {
            runs.set(runs.get() + 1);
            let inner = host_gpu_with(None, "host", &flag, |_| {
                runs.set(runs.get() + 1);
                SmiRun::Absent
            });
            assert_eq!(inner, None, "the second caller gets nothing");
            SmiRun::Absent
        });
        assert_eq!(outer, Some(GpuWire::NotSupported));
        assert_eq!(runs.get(), 1, "exactly one nvidia-smi");
        assert!(!flag.load(Ordering::Acquire));

        // A panicking run still releases the flag.
        let caught = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            host_gpu_with(None, "host", &flag, |_| panic!("boom"))
        }));
        assert!(caught.is_err());
        assert!(!flag.load(Ordering::Acquire));
        assert_eq!(host_gpu_with(None, "host", &flag, |_| SmiRun::Failed), None);
    }

    /// The production wiring against the real host: on a box with no
    /// `nvidia-smi` (such as merytshost) the dynamic reading is
    /// `not_supported` and the VRAM map UNKNOWN. Skips where an `nvidia-smi`
    /// is installed (the answer then depends on the hardware), where the kill
    /// switch is set, or inside a WSL guest. The dynamic reading takes a LOCAL
    /// single-flight flag: [`host_gpu`]'s process-wide one is also taken by
    /// every test that calls `resource_sample::collect_host_lane`. And it
    /// asserts on the run it actually observed: a run that comes back
    /// `Failed` (no test parks a child in gpu.rs's process-wide guard, so
    /// only a real wedged or failing `nvidia-smi` can) is a skip here, not a
    /// failure.
    #[test]
    fn the_real_host_reading_is_not_supported_without_nvidia_smi() {
        let kill = std::env::var(KILL_SWITCH_ENV).ok();
        let kind = super::super::computer::identity::host_kind();
        if !sampling_owned(kill.as_deref(), kind)
            || gpu::nvidia_smi(&["--version"]) != SmiRun::Absent
        {
            return;
        }
        let flag = AtomicBool::new(false);
        let observed = std::cell::Cell::new(None);
        let reading = host_gpu_with(kill.as_deref(), kind, &flag, |a| {
            let run = gpu::nvidia_smi(a);
            observed.set(Some(run.clone()));
            run
        });
        match observed.into_inner() {
            Some(SmiRun::Absent) => assert_eq!(reading, Some(GpuWire::NotSupported)),
            Some(other) => eprintln!("skipped: the real run answered {other:?}"),
            None => panic!("the real query never ran"),
        }

        // The per-process map through the same wiring, on the run observed:
        // no `nvidia-smi` is UNKNOWN VRAM, never a measured empty map.
        let flag = AtomicBool::new(false);
        let observed = std::cell::Cell::new(None);
        let map = vram_by_pid_with(kill.as_deref(), kind, &flag, |a| {
            assert_eq!(a, COMPUTE_APPS_ARGS);
            let run = gpu::nvidia_smi(a);
            observed.set(Some(run.clone()));
            run
        });
        match observed.into_inner() {
            Some(SmiRun::Absent) => assert_eq!(map, None),
            Some(other) => eprintln!("skipped: the real compute-apps run answered {other:?}"),
            None => panic!("the real compute-apps query never ran"),
        }
    }
}
