//! `coord.computers.gpus` — the static GPU inventory of a computer (plan
//! `2026-09-30-the-fleet-machine-is-not-a-first-class-coord-entity-and-coord-has-no-resource-model`,
//! amendment 2026-10-01 "the `gpus` column gets a shape, a publisher and a
//! consumer").
//!
//! ## Shape
//!
//! `[{vendor, model, vram_bytes, driver, compute_capability}]`, every member
//! but `vendor` nullable (an `[N/A]` from the driver is `null`, never a
//! fabricated zero):
//!
//! * **`[]` means MEASURED: no GPU.** It is published only when absence is
//!   POSITIVELY established — see [`decide`].
//! * **`null` means UNKNOWN.** Whenever measurement could not run, failed,
//!   timed out, or produced anything this parser does not fully understand.
//!   coord stores the column with `COALESCE`, so a `null` tick keeps the last
//!   reading rather than erasing it: a transient failure costs nothing.
//!
//! ## What is measured, and what is NOT
//!
//! Only **NVIDIA** GPUs are enumerated, through
//! `nvidia-smi --query-gpu=name,memory.total,driver_version,compute_cap
//! --format=csv,noheader,nounits` (`memory.total` in MiB). AMD, Intel and
//! every other vendor are **not measured** — so a non-empty list means "at
//! least these NVIDIA GPUs", never "only these GPUs". That is also why `[]`
//! needs more than a missing `nvidia-smi`: a box with an AMD or Intel GPU and
//! no NVIDIA one would otherwise be published as having no GPU at all.
//!
//! ## Where `[]` can be claimed
//!
//! Only on a Linux host that is not a WSL guest, and only when ALL of these
//! hold (read by [`absence_evidence_at`]; any unreadable check is UNKNOWN):
//!
//! * `nvidia-smi` is not installed (or ran and listed zero GPUs);
//! * no `/dev/nvidia*` node and no `/proc/driver/nvidia` — the NVIDIA kernel
//!   driver is not loaded;
//! * no `/dev/dxg` — a WSL2 guest reaches its GPUs only through that
//!   paravirtual device, where `/dev/nvidia*` never exists, so on WSL the
//!   two checks above prove nothing;
//! * no PCI device in `/sys/bus/pci/devices` is a possible GPU, read from PCI
//!   rather than DRM so a GPU with NO driver bound (a datacenter card before
//!   its driver is installed, a `vfio-pci` passthrough card, a `nomodeset`
//!   boot) still blocks `[]`. It fails CLOSED by class ([`pci_device_is_gpu`]):
//!   every 3D controller (`0x0302`) and processing accelerator (`0x12xxxx`)
//!   blocks, from any vendor; any other display controller (`0x03xxxx`)
//!   blocks unless its vendor is a known framebuffer-only one
//!   ([`FRAMEBUFFER_VENDORS`]: a server BMC's VGA, a VM's virtual VGA);
//! * every `/sys/class/drm` `card<N>` is from such a framebuffer-only vendor
//!   — a card with an unreadable vendor (a platform GPU, as on an ARM board)
//!   is UNKNOWN, as is an absent `/sys/class/drm`.
//!
//! **Windows and macOS hosts never publish `[]`**: an absent `nvidia-smi.exe`
//! there has no cheap, reliable corroboration, so it is UNKNOWN.
//!
//! ## WSL guests
//!
//! The Windows host lane measures for its guests (the amendment's "Windows
//! host lane for a WSL guest"): a WSL2 guest sees the host's GPUs SHARED
//! through GPU paravirtualization (`/dev/dxg`), not carved off as its RAM is,
//! and `wsl.exe` is already forked once per guest per full report, so the
//! probe only learns whether `/dev/dxg` exists ([`guest_gpus`]). A consumer
//! summing fleet VRAM must therefore skip `wsl_guest` rows (they carry a
//! `parent_identity_hash`) — the same physical GPU appears on both.
//!
//! A runner running INSIDE a guest reports that guest's row too, so it sends
//! `gpus: null` there (`super::host_report`) and leaves the row to the host
//! lane — one writer per row. It still advertises its own `gpu:*`
//! capabilities from its own reading: those describe where IT can run work.
//!
//! ## Bounds
//!
//! coord refuses a whole report whose `gpus` serializes past
//! [`super::MAX_JSON_BYTES`]. [`MAX_GPUS`], [`MAX_GPU_TEXT`] (BYTES) and
//! [`MAX_COMPUTE_CAP_LEN`] keep even a worst-case, escape-heavy reading under
//! ~11 KiB (pinned by a test); a machine with more GPUs than [`MAX_GPUS`] is
//! UNKNOWN rather than a truncated, understated list.
//!
//! ## Never block the caller for long
//!
//! One measurement is bounded by [`NVIDIA_SMI_TIMEOUT`] plus a 1 s reap grace,
//! after which a child a sick driver has wedged in the kernel is abandoned
//! rather than waited on. The cache is single-flight: a caller arriving while
//! a measurement is in progress gets the previous reading instead of starting
//! a second `nvidia-smi`.
//!
//! ## One runner for every `nvidia-smi` query
//!
//! [`nvidia_smi`] runs any query through the same candidate lookup, timeout,
//! bounded post-exit stdout read, stdout cap, and wedged-process and
//! stuck-reader guards as the inventory reading, and returns the raw stdout
//! ([`SmiRun`]) for the caller to parse. `fleet::gpu_sample`
//! (the dynamic per-GPU axes of the resource sample) is its other caller. A
//! wedged child from EITHER caller is parked in the one [`ABANDONED`] list, so
//! it blocks every later spawn from both until it exits — and, because
//! [`host_gpus_for_capabilities`] reads the same list, while it lives the
//! heartbeat withdraws its `gpu:*` capability tokens (`gpu:cuda`,
//! `gpu:vram:N`). That is intended: a wedged driver is exactly when CUDA work
//! would fail (see [`LAST_KNOWN_TTL`]), whichever query found it.

use std::time::Duration;

use serde::Serialize;

/// One GPU on the wire.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub(crate) struct Gpu {
    /// Lowercase vendor (`nvidia`). Always set: it is the measurement source.
    pub(crate) vendor: String,
    pub(crate) model: Option<String>,
    pub(crate) vram_bytes: Option<u64>,
    pub(crate) driver: Option<String>,
    /// CUDA compute capability as the driver prints it (`8.9`).
    pub(crate) compute_capability: Option<String>,
}

/// More GPUs than this is UNKNOWN (keeps the reading under coord's bound).
pub(crate) const MAX_GPUS: usize = 16;
/// A text member longer than this many BYTES is `null`, not truncated.
pub(crate) const MAX_GPU_TEXT: usize = 128;
/// A compute capability longer than this is malformed (`major.minor`).
pub(crate) const MAX_COMPUTE_CAP_LEN: usize = 7;
/// Wall-clock budget for one `nvidia-smi` run (it can wedge on a sick driver).
pub(crate) const NVIDIA_SMI_TIMEOUT: Duration = Duration::from_secs(5);
/// How long one host reading is reused by the reporter and the heartbeat.
pub(crate) const GPU_READING_TTL: Duration = Duration::from_secs(300);

/// The amendment's query, verbatim (`memory.total` in MiB under `nounits`).
const QUERY_ARGS: [&str; 2] = [
    "--query-gpu=name,memory.total,driver_version,compute_cap",
    "--format=csv,noheader,nounits",
];

/// What running `nvidia-smi` produced.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum NvidiaReading {
    /// Exited 0 and every row parsed (possibly zero rows).
    Gpus(Vec<Gpu>),
    /// The binary is not installed (spawn → `NotFound`).
    Absent,
    /// Anything else: spawn error, non-zero exit (no device, driver not
    /// loaded), timeout, malformed output, too many GPUs.
    Failed,
}

/// The driver's "no value" spellings. Shared with `fleet::gpu_sample`, so the
/// inventory and the dynamic axes read `[N/A]` one way.
pub(crate) fn na(v: &str) -> bool {
    let v = v.trim();
    v.is_empty()
        || v.eq_ignore_ascii_case("[N/A]")
        || v.eq_ignore_ascii_case("N/A")
        || v.eq_ignore_ascii_case("[Not Supported]")
        || v.eq_ignore_ascii_case("[Unknown Error]")
        || v.eq_ignore_ascii_case("[Insufficient Permissions]")
}

fn text(v: &str) -> Option<String> {
    let v = v.trim();
    (!na(v) && v.len() <= MAX_GPU_TEXT && !v.chars().any(char::is_control)).then(|| v.to_string())
}

/// Parse one CSV row. `Err` when the row is not four fields, has no name, or
/// carries a value that is neither a number nor an `[N/A]` spelling where a
/// number belongs.
fn parse_row(line: &str) -> Result<Gpu, ()> {
    let f: Vec<&str> = line.split(',').map(str::trim).collect();
    let [name, mem, driver, cc] = f.as_slice() else {
        return Err(());
    };
    if na(name) {
        return Err(());
    }
    let vram_bytes = if na(mem) {
        None
    } else {
        let mib: u64 = mem.parse().map_err(|_| ())?;
        Some(mib.checked_mul(1024 * 1024).ok_or(())?)
    };
    let compute_capability = if na(cc) {
        None
    } else {
        // `major.minor`, digits only — anything else is not a value we
        // understand, and a wrong capability would mis-place CUDA work.
        let ok = cc.len() <= MAX_COMPUTE_CAP_LEN
            && cc.split_once('.').is_some_and(|(a, b)| {
                !a.is_empty()
                    && !b.is_empty()
                    && a.bytes().all(|c| c.is_ascii_digit())
                    && b.bytes().all(|c| c.is_ascii_digit())
            });
        if !ok {
            return Err(());
        }
        Some((*cc).to_string())
    };
    Ok(Gpu {
        vendor: "nvidia".into(),
        model: text(name),
        vram_bytes,
        driver: text(driver),
        compute_capability,
    })
}

/// Parse `nvidia-smi --query-gpu=… --format=csv,noheader,nounits` stdout from
/// a run that exited 0. PURE.
///
/// Blank lines are skipped. ANY malformed row makes the whole reading
/// [`NvidiaReading::Failed`]: dropping the row would publish an understated
/// list as if it were complete. More than [`MAX_GPUS`] rows is `Failed` too.
pub(crate) fn parse_nvidia_smi(stdout: &str) -> NvidiaReading {
    let mut gpus = Vec::new();
    for line in stdout
        .lines()
        .map(|l| l.trim_start_matches('\u{feff}').trim())
    {
        if line.is_empty() {
            continue;
        }
        match parse_row(line) {
            Ok(g) => gpus.push(g),
            Err(()) => return NvidiaReading::Failed,
        }
        if gpus.len() > MAX_GPUS {
            return NvidiaReading::Failed;
        }
    }
    NvidiaReading::Gpus(gpus)
}

/// What a Linux host can establish about GPU absence without `nvidia-smi`.
/// Every field is `None` when it could not be read.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) struct AbsenceEvidence {
    /// A `/dev/nvidia*` node or `/proc/driver/nvidia` exists.
    pub(crate) nvidia_driver_present: Option<bool>,
    /// `/dev/dxg` exists (a WSL2 guest's GPU paravirtualization device).
    pub(crate) wsl_gpu_paravirt: Option<bool>,
    /// A PCI device that may be a GPU exists ([`pci_device_is_gpu`]), driver
    /// bound or not.
    pub(crate) gpu_pci_device: Option<bool>,
    /// A DRM `card<N>` that is not from a framebuffer-only vendor exists;
    /// `None` when any card's vendor cannot be read (a platform GPU).
    pub(crate) gpu_class_drm_device: Option<bool>,
}

impl AbsenceEvidence {
    /// True only when every check answered and each says "nothing".
    pub(crate) fn proves_no_gpu(&self) -> bool {
        self.nvidia_driver_present == Some(false)
            && self.wsl_gpu_paravirt == Some(false)
            && self.gpu_pci_device == Some(false)
            && self.gpu_class_drm_device == Some(false)
    }
}

/// PCI vendors whose display controllers are framebuffers, never compute
/// GPUs: ASPEED and Matrox (server BMCs), Cirrus, and the virtual VGAs of
/// QEMU/Bochs, Red Hat (QXL), virtio, VMware, Hyper-V and VirtualBox. Every
/// OTHER vendor's display device is a possible GPU — the list fails closed.
pub(crate) const FRAMEBUFFER_VENDORS: [&str; 9] = [
    "0x1a03", "0x102b", "0x1013", "0x1234", "0x1b36", "0x1af4", "0x15ad", "0x1414", "0x80ee",
];

/// Parse a sysfs `vendor` file (`0x10de`). `None` for anything else. PURE.
fn pci_vendor(vendor_file: &str) -> Option<String> {
    let v = vendor_file.trim().to_ascii_lowercase();
    let hex = v.strip_prefix("0x")?;
    (hex.len() == 4 && hex.bytes().all(|c| c.is_ascii_hexdigit())).then_some(v)
}

/// Whether a display device of this vendor may be a GPU (anything but a
/// [`FRAMEBUFFER_VENDORS`] vendor). `None` for an unreadable vendor. PURE.
pub(crate) fn display_vendor_may_be_gpu(vendor_file: &str) -> Option<bool> {
    let v = pci_vendor(vendor_file)?;
    Some(!FRAMEBUFFER_VENDORS.contains(&v.as_str()))
}

/// Whether a PCI device's `class` and `vendor` sysfs files describe a
/// possible GPU, failing CLOSED: a 3D controller (`0x0302xx`) or processing
/// accelerator (`0x12xxxx`) of ANY vendor, or another display controller
/// (`0x03xxxx`) of a vendor that is not framebuffer-only. Every other class
/// (NICs, storage, bridges) is not. `None` when either file is not the
/// expected hex form. PURE.
pub(crate) fn pci_device_is_gpu(class_file: &str, vendor_file: &str) -> Option<bool> {
    let class = class_file.trim().to_ascii_lowercase();
    let hex = class.strip_prefix("0x")?;
    if hex.len() != 6 || !hex.bytes().all(|c| c.is_ascii_hexdigit()) {
        return None;
    }
    let vendor_may_be_gpu = display_vendor_may_be_gpu(vendor_file)?;
    Some(if hex.starts_with("0302") || hex.starts_with("12") {
        true
    } else if hex.starts_with("03") {
        vendor_may_be_gpu
    } else {
        false
    })
}

/// Combine the NVIDIA reading with the absence evidence into the published
/// value. PURE — this is the whole `[]`-versus-`null` policy.
///
/// * GPUs listed → those GPUs.
/// * Zero listed, or not installed → `[]` only when `evidence` proves no GPU,
///   else `null`.
/// * Failed → `null`, always.
pub(crate) fn decide(
    reading: NvidiaReading,
    evidence: Option<AbsenceEvidence>,
) -> Option<Vec<Gpu>> {
    match reading {
        NvidiaReading::Gpus(g) if !g.is_empty() => Some(g),
        NvidiaReading::Gpus(_) | NvidiaReading::Absent => {
            evidence.is_some_and(|e| e.proves_no_gpu()).then(Vec::new)
        }
        NvidiaReading::Failed => None,
    }
}

/// A WSL guest's `gpus`, from the host's own reading and whether the guest
/// has the paravirtual GPU device. PURE.
///
/// * `/dev/dxg` present → the host's reading, as is (a `null` host stays
///   `null`).
/// * `/dev/dxg` absent → `[]`: a WSL2 guest has no other path to a GPU of
///   any vendor (GPU support is disabled for it).
/// * Not reported (an older probe, a failed line) → `null`.
pub(crate) fn guest_gpus(dxg: Option<bool>, host: Option<&[Gpu]>) -> Option<Vec<Gpu>> {
    match dxg? {
        true => host.map(<[Gpu]>::to_vec),
        false => Some(Vec::new()),
    }
}

/// Capability token: a CUDA-capable NVIDIA GPU is present.
pub(crate) const CUDA_CAPABILITY: &str = "gpu:cuda";
/// Capability token prefix: the largest single CUDA GPU's VRAM, in GiB.
pub(crate) const VRAM_CAPABILITY_PREFIX: &str = "gpu:vram:";

/// Capability tokens for `/coord/devices/register`. PURE.
///
/// A GPU counts as CUDA-capable only with a parsed compute capability. The
/// VRAM token names the LARGEST single CUDA GPU (one job runs on one GPU),
/// rounded to the NEAREST GiB so a card the vendor sells as 32 GB — which the
/// driver reports as ~31.8 GiB usable — advertises `gpu:vram:32`. coord
/// matches capability strings by containment, so a registration must name the
/// exact token; this spelling is the contract. Nothing is advertised for an
/// UNKNOWN reading (fail-closed: under-advertising only moves work elsewhere).
pub(crate) fn capability_tokens(gpus: Option<&[Gpu]>) -> Vec<String> {
    let cuda: Vec<&Gpu> = gpus
        .unwrap_or_default()
        .iter()
        .filter(|g| g.vendor == "nvidia" && g.compute_capability.is_some())
        .collect();
    if cuda.is_empty() {
        return Vec::new();
    }
    let mut out = vec![CUDA_CAPABILITY.to_string()];
    if let Some(max) = cuda.iter().filter_map(|g| g.vram_bytes).max() {
        const GIB: u64 = 1024 * 1024 * 1024;
        let gib = max.saturating_add(GIB / 2) / GIB;
        if gib > 0 {
            out.push(format!("{VRAM_CAPABILITY_PREFIX}{gib}"));
        }
    }
    out
}

// ---- measurement (impure) ------------------------------------------------

/// How long a killed `nvidia-smi` is given to be reaped before it is
/// abandoned (a process wedged in a driver call ignores SIGKILL until the
/// call returns).
const REAP_GRACE: Duration = Duration::from_secs(1);

/// Every killed `nvidia-smi` that did not exit within [`REAP_GRACE`] — kept
/// so each can be reaped later, and so NO new one is started while any lives:
/// a driver that wedged one call will wedge the next, and an unbounded pile of
/// stuck processes is worse than an UNKNOWN reading. A list, not one slot:
/// the inventory and `fleet::gpu_sample` can each have a run in flight, and a
/// second park must not drop the first child unreaped (which would also let a
/// spawn through while it is still wedged).
static ABANDONED: std::sync::Mutex<Vec<std::process::Child>> = std::sync::Mutex::new(Vec::new());

/// The queries (`--query-…` arguments) that have timed out with no SUCCESSFUL
/// (exit-0) run of them since. A query that is steadily slow but killable —
/// the dynamic one runs every 30 s — then warns once when it starts timing
/// out, not on every tick. Only an exit-0 run clears it, so the next timeout
/// warns again; a non-zero exit in between does not, or a driver alternating
/// timeouts and failures would warn every other tick.
static TIMED_OUT: std::sync::Mutex<Vec<String>> = std::sync::Mutex::new(Vec::new());

/// Record whether `query`'s run timed out; `true` when that is a CHANGE to
/// timing out (the run that should warn). Fails closed to `true`: a
/// poisoned lock never silences the warning.
fn note_timed_out(query: &str, timed_out: bool) -> bool {
    let Ok(mut g) = TIMED_OUT.lock() else {
        return timed_out;
    };
    let was = g.iter().any(|q| q == query);
    match (timed_out, was) {
        (true, false) => {
            g.push(query.to_owned());
            true
        }
        (false, true) => {
            g.retain(|q| q != query);
            false
        }
        _ => false,
    }
}

/// Whether an abandoned child is still alive (reaping it if it has exited).
fn abandoned_still_alive() -> bool {
    abandoned_alive_in(&ABANDONED)
}

/// [`abandoned_still_alive`] over `slot`: reaps every child that has exited
/// and answers whether any is still running. A poisoned lock is "alive"
/// (fail closed: no new spawn).
fn abandoned_alive_in(slot: &std::sync::Mutex<Vec<std::process::Child>>) -> bool {
    let Ok(mut g) = slot.lock() else {
        return true;
    };
    g.retain_mut(|c| matches!(c.try_wait(), Ok(None)));
    !g.is_empty()
}

/// The most stdout a reading may have (16 rows need well under 8 KiB).
const MAX_STDOUT: u64 = 64 * 1024;

/// What one `nvidia-smi` run produced, before any parse.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum SmiRun {
    /// Exited 0; its whole stdout (at most [`MAX_STDOUT`] bytes, UTF-8).
    Stdout(String),
    /// The binary is not installed (spawn → `NotFound`).
    Absent,
    /// Anything else: an earlier run still wedged or its stdout still held
    /// open, a spawn error, a non-zero exit, a timeout (of the run or of the
    /// post-exit stdout read), stdout over [`MAX_STDOUT`], or non-UTF-8 output.
    Failed,
}

/// Run the query `cmd` under `timeout` and map its stdout through
/// [`parse_nvidia_smi`].
fn run_command(cmd: std::process::Command, timeout: Duration) -> NvidiaReading {
    match run_raw(cmd, timeout) {
        SmiRun::Stdout(s) => parse_nvidia_smi(&s),
        SmiRun::Absent => NvidiaReading::Absent,
        SmiRun::Failed => NvidiaReading::Failed,
    }
}

/// [`run_raw_guarded`] under the process-wide [`ABANDONED`] guard — the only
/// way production code runs `nvidia-smi`.
fn run_raw(cmd: std::process::Command, timeout: Duration) -> SmiRun {
    run_raw_guarded(cmd, timeout, &ABANDONED)
}

/// Run `cmd` under `timeout`. Polls `try_wait` for the child's exit (same
/// shape as `fleet::command_succeeds_within`); the only thread is the
/// post-exit stdout reader of [`read_stdout_within`]. A wedged child is
/// killed and, if it is still not reaped after [`REAP_GRACE`], parked in
/// `abandoned` — never waited on without bound, and while it lives no new
/// child is spawned through the same guard. Output is read only after exit,
/// so a child that fills its pipe simply times out. The post-exit read is
/// bounded too (see [`read_stdout_within`]): an exited child can leave a
/// descendant holding the pipe open, and that must not stall the probe —
/// and while such a reader is parked in [`STUCK_READERS`], no new child is
/// spawned by any caller.
fn run_raw_guarded(
    mut cmd: std::process::Command,
    timeout: Duration,
    abandoned: &std::sync::Mutex<Vec<std::process::Child>>,
) -> SmiRun {
    // Which query this is, for the log lines: the inventory and the sample's
    // dynamic queries share this runner, and a wedge must say which one.
    let query = cmd
        .get_args()
        .filter_map(|a| a.to_str())
        .find(|a| a.starts_with("--query"))
        .unwrap_or("(no --query argument)")
        .to_owned();
    if abandoned_alive_in(abandoned) {
        tracing::debug!(
            "fleet::computer::gpu: an earlier nvidia-smi is still wedged — \
             {query} not run, reading UNKNOWN"
        );
        return SmiRun::Failed;
    }
    if stuck_reader_pending() {
        tracing::debug!(
            "fleet::computer::gpu: an earlier nvidia-smi's stdout is still held open — \
             {query} not run, reading UNKNOWN"
        );
        return SmiRun::Failed;
    }
    let started = std::time::Instant::now();
    cmd.stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null());
    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return SmiRun::Absent,
        Err(e) => {
            tracing::debug!(
                "fleet::computer::gpu: nvidia-smi {query} spawn failed ({e}) — reading UNKNOWN"
            );
            return SmiRun::Failed;
        }
    };
    let give_up = |mut child: std::process::Child| {
        let _ = child.kill();
        let reap_by = std::time::Instant::now() + REAP_GRACE;
        while std::time::Instant::now() < reap_by {
            if !matches!(child.try_wait(), Ok(None)) {
                return;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        tracing::warn!(
            "fleet::computer::gpu: nvidia-smi {query} did not exit after kill — parked; \
             no new nvidia-smi query of any kind until it exits"
        );
        if let Ok(mut g) = abandoned.lock() {
            g.push(child);
        }
    };
    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                if status.success() {
                    note_timed_out(&query, false);
                }
                if !status.success() {
                    tracing::debug!(
                        "fleet::computer::gpu: nvidia-smi {query} exited {:?} — reading UNKNOWN",
                        status.code()
                    );
                    return SmiRun::Failed;
                }
                let Some(stdout) = child.stdout.take() else {
                    return SmiRun::Failed;
                };
                let Some(buf) =
                    read_stdout_within(stdout, timeout.saturating_sub(started.elapsed()), &query)
                else {
                    return SmiRun::Failed;
                };
                // More than MAX_STDOUT is not a reading we would publish whole,
                // and a silent cut on a line boundary would parse as complete.
                if buf.len() as u64 > MAX_STDOUT {
                    return SmiRun::Failed;
                }
                return match String::from_utf8(buf) {
                    Ok(s) => SmiRun::Stdout(s),
                    Err(_) => SmiRun::Failed,
                };
            }
            Ok(None) if started.elapsed() >= timeout => {
                if note_timed_out(&query, true) {
                    tracing::warn!(
                        "fleet::computer::gpu: nvidia-smi {query} exceeded {}s — reading \
                         UNKNOWN until a run of it succeeds",
                        timeout.as_secs()
                    );
                } else {
                    tracing::debug!(
                        "fleet::computer::gpu: nvidia-smi {query} exceeded {}s again",
                        timeout.as_secs()
                    );
                }
                give_up(child);
                return SmiRun::Failed;
            }
            Ok(None) => std::thread::sleep(Duration::from_millis(50)),
            Err(_) => {
                give_up(child);
                return SmiRun::Failed;
            }
        }
    }
}

/// What a post-exit stdout reader sends: the bytes read, or the read error.
type ReaderResult = std::io::Result<Vec<u8>>;

/// The receivers of post-exit stdout readers that outlived their deadline,
/// kept so no new measurement starts until every one of them finishes (see
/// [`read_stdout_within`]). A list, not one slot, for the same reason as
/// [`ABANDONED`]: the inventory and `fleet::gpu_sample` can each have a run
/// in flight, and a second park must not drop the first reader unwatched
/// (which would let a spawn through while it is still blocked).
static STUCK_READERS: std::sync::Mutex<Vec<std::sync::mpsc::Receiver<ReaderResult>>> =
    std::sync::Mutex::new(Vec::new());

/// Whether any parked stdout reader is still blocked (dropping each one
/// that has finished or whose thread is gone). A poisoned lock is "pending"
/// (fail closed: no new spawn).
fn stuck_reader_pending() -> bool {
    let Ok(mut g) = STUCK_READERS.lock() else {
        return true;
    };
    g.retain(|rx| matches!(rx.try_recv(), Err(std::sync::mpsc::TryRecvError::Empty)));
    !g.is_empty()
}

/// The least time the post-exit read is given, even when the child exited
/// right at the deadline: output already in the pipe is read in well under
/// this, so a child that finished in time is not failed for the read.
const MIN_READ_GRACE: Duration = Duration::from_millis(100);

/// Read up to `MAX_STDOUT + 1` bytes of an exited child's stdout, waiting at
/// most `remaining` (floored at [`MIN_READ_GRACE`]) for EOF. `None` on a read
/// error or on expiry — UNKNOWN, never a partial reading. `query` only
/// labels the log line.
///
/// The read runs on its own thread because EOF arrives only when EVERY
/// holder of the pipe's write end has closed it, and an exited child may
/// have left a descendant (`sh -c 'sleep 30 & exit 0'`) holding it while
/// writing nothing. On expiry that thread is abandoned (it ends when the
/// descendant closes the pipe) and its receiver is parked in
/// [`STUCK_READERS`], so — as with [`ABANDONED`] — no new measurement starts
/// while it lives, and stuck readers cannot pile up one per probe.
fn read_stdout_within(
    stdout: std::process::ChildStdout,
    remaining: Duration,
    query: &str,
) -> Option<Vec<u8>> {
    use std::io::Read;
    let (tx, rx) = std::sync::mpsc::sync_channel(1);
    let spawned = std::thread::Builder::new()
        .name("gpu-probe-stdout".into())
        .spawn(move || {
            let mut buf = Vec::new();
            let read = stdout.take(MAX_STDOUT + 1).read_to_end(&mut buf);
            let _ = tx.send(read.map(|_| buf));
        });
    if spawned.is_err() {
        return None;
    }
    match rx.recv_timeout(remaining.max(MIN_READ_GRACE)) {
        Ok(Ok(buf)) => Some(buf),
        Ok(Err(_)) => None,
        Err(_) => {
            tracing::warn!(
                "fleet::computer::gpu: nvidia-smi {query} exited but its stdout stayed open \
                 (a descendant holds it) — reading UNKNOWN; no new nvidia-smi query of any \
                 kind until it closes"
            );
            if let Ok(mut g) = STUCK_READERS.lock() {
                g.push(rx);
            }
            None
        }
    }
}

/// Run `program` with the amendment's query.
fn run_nvidia_smi(program: &std::path::Path, timeout: Duration) -> NvidiaReading {
    let mut cmd = crate::process_helpers::no_window(program);
    cmd.args(QUERY_ARGS);
    run_command(cmd, timeout)
}

/// Run `program` with `args`, returning its raw stdout.
fn run_smi_args(program: &std::path::Path, args: &[&str], timeout: Duration) -> SmiRun {
    let mut cmd = crate::process_helpers::no_window(program);
    cmd.args(args);
    run_raw(cmd, timeout)
}

/// Run `nvidia-smi <args>` through the first installed candidate
/// ([`nvidia_smi_candidates`]) under [`NVIDIA_SMI_TIMEOUT`], the stdout cap
/// and the shared wedged-process guard, and hand back the raw stdout for the
/// caller to parse. Blocking: call it from a blocking thread, never from an
/// async worker. Not cached — each call is one run.
pub(crate) fn nvidia_smi(args: &[&str]) -> SmiRun {
    nvidia_reading_with(&nvidia_smi_candidates(), std::path::Path::exists, |p| {
        run_smi_args(p, args, NVIDIA_SMI_TIMEOUT)
    })
}

/// One candidate's answer, where [`Self::ABSENT`] means "not installed here,
/// try the next candidate". Lets [`nvidia_reading_with`] serve the parsed
/// inventory reading and the raw [`SmiRun`] alike.
trait CandidateAnswer: PartialEq {
    const ABSENT: Self;
}

impl CandidateAnswer for NvidiaReading {
    const ABSENT: Self = NvidiaReading::Absent;
}

impl CandidateAnswer for SmiRun {
    const ABSENT: Self = SmiRun::Absent;
}

/// Where `nvidia-smi` is looked for, in order: PATH (`Command` appends
/// `.exe` on Windows), then on Linux WSL's `/usr/lib/wsl/lib/nvidia-smi`,
/// which a systemd-launched runner's PATH usually lacks.
fn nvidia_smi_candidates() -> Vec<&'static std::path::Path> {
    let mut v = vec![std::path::Path::new("nvidia-smi")];
    if cfg!(target_os = "linux") {
        v.push(std::path::Path::new("/usr/lib/wsl/lib/nvidia-smi"));
    }
    v
}

/// The reading from the first candidate that is installed: a candidate whose
/// run says "absent" ([`NvidiaReading::Absent`] / [`SmiRun::Absent`]) falls
/// through to the next one that `exists`; any other answer is final. PURE
/// given its two callbacks.
fn nvidia_reading_with<T: CandidateAnswer>(
    candidates: &[&std::path::Path],
    exists: impl Fn(&std::path::Path) -> bool,
    run: impl Fn(&std::path::Path) -> T,
) -> T {
    for (i, c) in candidates.iter().enumerate() {
        // The first candidate is a bare name resolved through PATH, so only
        // the absolute fallbacks are pre-checked.
        if i > 0 && !exists(c) {
            continue;
        }
        let r = run(c);
        if r != T::ABSENT {
            return r;
        }
    }
    T::ABSENT
}

fn nvidia_reading() -> NvidiaReading {
    nvidia_reading_with(&nvidia_smi_candidates(), std::path::Path::exists, |p| {
        run_nvidia_smi(p, NVIDIA_SMI_TIMEOUT)
    })
}

/// Every entry of `dir`, or `None` when the directory (absent included) or
/// ANY entry could not be read — a skipped entry, or a missing directory,
/// must never count as evidence of absence.
fn entries(dir: &std::path::Path) -> Option<Vec<std::fs::DirEntry>> {
    std::fs::read_dir(dir)
        .ok()?
        .collect::<Result<Vec<_>, _>>()
        .ok()
}

/// Read the Linux absence evidence under `root` (`/` in production; a
/// temporary tree in tests). Every check that cannot be read is `None`.
pub(crate) fn absence_evidence_at(root: &std::path::Path) -> AbsenceEvidence {
    let exists = |p: &str| -> Option<bool> {
        match std::fs::symlink_metadata(root.join(p)) {
            Ok(_) => Some(true),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Some(false),
            Err(_) => None,
        }
    };
    // `/dev` itself missing is not "no nodes": it is an unreadable check.
    let dev_nvidia = std::fs::read_dir(root.join("dev"))
        .ok()
        .and_then(|rd| rd.collect::<Result<Vec<_>, _>>().ok())
        .map(|v| {
            v.iter()
                .any(|e| e.file_name().to_string_lossy().starts_with("nvidia"))
        });
    let nvidia_driver_present = match (dev_nvidia, exists("proc/driver/nvidia")) {
        (Some(true), _) | (_, Some(true)) => Some(true),
        (Some(false), Some(false)) => Some(false),
        _ => None,
    };
    let read = |p: std::path::PathBuf| std::fs::read_to_string(p).ok();
    // An absent directory is UNKNOWN (no sysfs), never "no devices".
    let gpu_pci_device = entries(&root.join("sys/bus/pci/devices")).and_then(|es| {
        let mut any = false;
        for e in es {
            let class = read(e.path().join("class"))?;
            let vendor = read(e.path().join("vendor"))?;
            any |= pci_device_is_gpu(&class, &vendor)?;
        }
        Some(any)
    });
    let gpu_class_drm_device = entries(&root.join("sys/class/drm")).and_then(|es| {
        let mut any = false;
        for e in es {
            let name = e.file_name().to_string_lossy().into_owned();
            // `card0`, not `card0-HDMI-A-1` (a connector) or `renderD128`.
            let is_card = name
                .strip_prefix("card")
                .is_some_and(|n| !n.is_empty() && n.bytes().all(|c| c.is_ascii_digit()));
            if !is_card {
                continue;
            }
            let vendor = read(e.path().join("device/vendor"))?;
            any |= display_vendor_may_be_gpu(&vendor)?;
        }
        Some(any)
    });
    AbsenceEvidence {
        nvidia_driver_present,
        wsl_gpu_paravirt: exists("dev/dxg"),
        gpu_pci_device,
        gpu_class_drm_device,
    }
}

/// The absence evidence on this host. `None` off Linux.
fn linux_absence_evidence() -> Option<AbsenceEvidence> {
    #[cfg(target_os = "linux")]
    {
        Some(absence_evidence_at(std::path::Path::new("/")))
    }
    #[cfg(not(target_os = "linux"))]
    {
        None
    }
}

/// Measure this host now. Blocking (forks `nvidia-smi`, reads sysfs).
pub(crate) fn measure_host() -> Option<Vec<Gpu>> {
    let reading = nvidia_reading();
    let evidence = if wants_absence_evidence(&reading) {
        linux_absence_evidence()
    } else {
        None
    };
    decide(reading, evidence)
}

/// Absence evidence is read only when NVIDIA was not installed or listed
/// nothing — never after a failure, whose answer is UNKNOWN regardless. PURE.
pub(crate) fn wants_absence_evidence(reading: &NvidiaReading) -> bool {
    match reading {
        NvidiaReading::Gpus(g) => g.is_empty(),
        NvidiaReading::Absent => true,
        NvidiaReading::Failed => false,
    }
}

/// How long the last KNOWN reading keeps backing the capability tokens while
/// the current one is UNKNOWN: one more reading period, so a single slow
/// `nvidia-smi` does not withdraw `gpu:cuda`, while a lasting failure does.
/// A WEDGED `nvidia-smi` withdraws them at once ([`host_gpus_for_capabilities`]):
/// that is exactly when CUDA work would fail.
pub(crate) const LAST_KNOWN_TTL: Duration = Duration::from_secs(2 * 300);

/// The shared host reading.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct GpuCache {
    /// The latest reading (`None` = UNKNOWN).
    pub(crate) reading: Option<Vec<Gpu>>,
    /// When `reading` was taken — or when a measurement was STARTED, which
    /// is what makes the cache single-flight.
    pub(crate) at: std::time::Instant,
    /// The latest non-UNKNOWN reading and when it was taken.
    pub(crate) last_known: Option<(Vec<Gpu>, std::time::Instant)>,
}

impl GpuCache {
    /// Whether a new measurement is due at `now`. PURE.
    pub(crate) fn due(cache: Option<&Self>, now: std::time::Instant) -> bool {
        cache.is_none_or(|c| now.saturating_duration_since(c.at) >= GPU_READING_TTL)
    }

    /// Claim the measurement at `now` if one is due: returns the new state
    /// (with `at` moved to `now`, so later callers see it as fresh and keep
    /// the previous reading) and whether THIS caller must measure. PURE.
    pub(crate) fn claim(cache: Option<Self>, now: std::time::Instant) -> (Self, bool) {
        if !Self::due(cache.as_ref(), now) {
            if let Some(c) = cache {
                return (c, false);
            }
        }
        let mut c = cache.unwrap_or(GpuCache {
            reading: None,
            at: now,
            last_known: None,
        });
        c.at = now;
        (c, true)
    }

    /// Record a finished measurement. PURE.
    pub(crate) fn record(
        cache: Option<Self>,
        v: Option<Vec<Gpu>>,
        now: std::time::Instant,
    ) -> Self {
        let last_known = match &v {
            Some(g) => Some((g.clone(), now)),
            None => cache.and_then(|c| c.last_known),
        };
        GpuCache {
            reading: v,
            at: now,
            last_known,
        }
    }

    /// The reading the capability tokens use: the current one, or while it
    /// is UNKNOWN the last known one if younger than [`LAST_KNOWN_TTL`] —
    /// and nothing at all while `wedged`. PURE.
    pub(crate) fn for_capabilities(
        &self,
        now: std::time::Instant,
        wedged: bool,
    ) -> Option<Vec<Gpu>> {
        if wedged {
            return None;
        }
        self.reading.clone().or_else(|| {
            self.last_known
                .as_ref()
                .filter(|(_, at)| now.saturating_duration_since(*at) < LAST_KNOWN_TTL)
                .map(|(g, _)| g.clone())
        })
    }
}

static HOST_READING: std::sync::Mutex<Option<GpuCache>> = std::sync::Mutex::new(None);

/// Refresh the shared reading if due (single-flight), then hand back a copy.
/// Blocking on a miss for the caller that starts the measurement only.
fn refreshed() -> Option<GpuCache> {
    let now = std::time::Instant::now();
    {
        let Ok(mut g) = HOST_READING.lock() else {
            return None;
        };
        let (state, measure) = GpuCache::claim(g.take(), now);
        *g = Some(state.clone());
        if !measure {
            return Some(state);
        }
    }
    let v = measure_host();
    let Ok(mut g) = HOST_READING.lock() else {
        return None;
    };
    let next = GpuCache::record(g.take(), v, std::time::Instant::now());
    *g = Some(next.clone());
    Some(next)
}

/// The host's `gpus` for the computer report (`None` = UNKNOWN), reused for
/// [`GPU_READING_TTL`] — the reporter (every 300 s) and the 30 s device
/// heartbeat share one reading.
pub(crate) fn host_gpus_cached() -> Option<Vec<Gpu>> {
    refreshed().and_then(|c| c.reading)
}

/// The reading behind the heartbeat's `gpu:*` capability tokens: the current
/// reading, or the last known one while the current is UNKNOWN (see
/// [`LAST_KNOWN_TTL`]), and nothing while an `nvidia-smi` is wedged.
pub(crate) fn host_gpus_for_capabilities() -> Option<Vec<Gpu>> {
    let c = refreshed()?;
    c.for_capabilities(std::time::Instant::now(), abandoned_still_alive())
}

#[cfg(test)]
mod tests {
    use super::*;

    const GIB: u64 = 1024 * 1024 * 1024;

    fn nv(model: &str, mib: u64, driver: &str, cc: Option<&str>) -> Gpu {
        Gpu {
            vendor: "nvidia".into(),
            model: Some(model.into()),
            vram_bytes: Some(mib * 1024 * 1024),
            driver: Some(driver.into()),
            compute_capability: cc.map(str::to_string),
        }
    }

    #[test]
    fn the_query_is_the_amendments_query() {
        assert_eq!(
            QUERY_ARGS,
            [
                "--query-gpu=name,memory.total,driver_version,compute_cap",
                "--format=csv,noheader,nounits"
            ]
        );
    }

    #[test]
    fn several_gpus_parse_with_mib_converted_to_bytes() {
        let out = "Example GPU Model A, 32607, 999.10, 12.0\r\n\
                   Example GPU Model B, 8188, 999.10, 8.6\n";
        assert_eq!(
            parse_nvidia_smi(out),
            NvidiaReading::Gpus(vec![
                nv("Example GPU Model A", 32607, "999.10", Some("12.0")),
                nv("Example GPU Model B", 8188, "999.10", Some("8.6")),
            ])
        );
    }

    #[test]
    fn empty_output_is_zero_gpus_not_a_failure() {
        assert_eq!(parse_nvidia_smi(""), NvidiaReading::Gpus(vec![]));
        assert_eq!(parse_nvidia_smi("\n\r\n  \n"), NvidiaReading::Gpus(vec![]));
    }

    #[test]
    fn any_malformed_row_fails_the_whole_reading() {
        for bad in [
            // too few / too many fields
            "Example GPU, 8188, 999.10\n",
            "Example GPU, 8188, 999.10, 8.6, extra\n",
            // a non-number where MiB belongs
            "Example GPU, lots, 999.10, 8.6\n",
            // a negative / overflowing size
            "Example GPU, -1, 999.10, 8.6\n",
            "Example GPU, 99999999999999999999, 999.10, 8.6\n",
            // a capability that is not major.minor
            "Example GPU, 8188, 999.10, eight\n",
            "Example GPU, 8188, 999.10, 8.\n",
            // no name
            "[N/A], 8188, 999.10, 8.6\n",
            // the human-readable "no devices" text if it ever exits 0
            "No devices were found\n",
        ] {
            assert_eq!(parse_nvidia_smi(bad), NvidiaReading::Failed, "{bad:?}");
        }
        // One good row does not rescue a bad one.
        assert_eq!(
            parse_nvidia_smi("Example GPU, 8188, 999.10, 8.6\nbroken\n"),
            NvidiaReading::Failed
        );
    }

    #[test]
    fn an_na_compute_cap_is_null_not_a_failure() {
        let r = parse_nvidia_smi("Example GPU, [N/A], [N/A], [N/A]\n");
        assert_eq!(
            r,
            NvidiaReading::Gpus(vec![Gpu {
                vendor: "nvidia".into(),
                model: Some("Example GPU".into()),
                vram_bytes: None,
                driver: None,
                compute_capability: None,
            }])
        );
        // ...and such a GPU is not advertised as CUDA-capable.
        let NvidiaReading::Gpus(g) = r else {
            unreachable!()
        };
        assert!(capability_tokens(Some(&g)).is_empty());
    }

    #[test]
    fn an_overlong_model_is_null_and_too_many_gpus_is_unknown() {
        let long = "x".repeat(MAX_GPU_TEXT + 1);
        let NvidiaReading::Gpus(g) = parse_nvidia_smi(&format!("{long}, 1024, 1.0, 7.5\n")) else {
            panic!("an overlong name is a null model, not a malformed row");
        };
        assert_eq!(g[0].model, None);

        let many = "Example GPU, 1024, 1.0, 7.5\n".repeat(MAX_GPUS + 1);
        assert_eq!(parse_nvidia_smi(&many), NvidiaReading::Failed);
        let max = "Example GPU, 1024, 1.0, 7.5\n".repeat(MAX_GPUS);
        assert!(matches!(parse_nvidia_smi(&max), NvidiaReading::Gpus(g) if g.len() == MAX_GPUS));
    }

    #[test]
    fn the_largest_reading_fits_coords_json_bound() {
        // The worst case serde can make of a field `text()` accepts: every
        // byte a `"` or `\\`, each escaped to two bytes on the wire.
        let worst_text = "\"\\".repeat(MAX_GPU_TEXT / 2);
        assert_eq!(worst_text.len(), MAX_GPU_TEXT);
        let worst = Gpu {
            vendor: "nvidia".into(),
            model: Some(worst_text.clone()),
            vram_bytes: Some(u64::MAX),
            driver: Some(worst_text),
            compute_capability: Some("9".repeat(MAX_COMPUTE_CAP_LEN)),
        };
        let v = vec![worst; MAX_GPUS];
        let n = serde_json::to_vec(&v).unwrap().len();
        assert!(n < 11 * 1024, "{n} bytes");
        assert!(n < super::super::MAX_JSON_BYTES, "{n} bytes");
    }

    #[test]
    fn text_is_bounded_in_bytes_and_compute_cap_in_length() {
        // 32 four-byte characters = 128 bytes (accepted); 33 = 132 (null).
        let ok = "\u{1F600}".repeat(32);
        let over = "\u{1F600}".repeat(33);
        let NvidiaReading::Gpus(g) =
            parse_nvidia_smi(&format!("{ok}, 1, 1.0, 7.5\n{over}, 1, 1.0, 7.5\n"))
        else {
            panic!("long names are null models, not malformed rows");
        };
        assert_eq!(g[0].model.as_deref(), Some(ok.as_str()));
        assert_eq!(g[1].model, None);
        assert_eq!(
            parse_nvidia_smi("Example GPU, 1, 1.0, 1234567.0\n"),
            NvidiaReading::Failed
        );
    }

    #[test]
    fn an_absurd_vram_does_not_overflow_the_capability_token() {
        let mut g = nv("Example GPU", 1, "1.0", Some("8.6"));
        g.vram_bytes = Some(u64::MAX);
        let t = capability_tokens(Some(&[g]));
        assert_eq!(t[0], "gpu:cuda");
        assert_eq!(t[1], format!("gpu:vram:{}", u64::MAX / GIB));
    }

    #[test]
    fn pci_class_and_vendor_decide_gpu_presence() {
        assert_eq!(pci_device_is_gpu("0x030000\n", "0x10de\n"), Some(true)); // VGA
        assert_eq!(pci_device_is_gpu("0x030200", "0x10de"), Some(true)); // 3D, no display
        assert_eq!(pci_device_is_gpu("0x038000", "0x1002"), Some(true));
        assert_eq!(pci_device_is_gpu("0x120000", "0x1002"), Some(true)); // accelerator
        assert_eq!(pci_device_is_gpu("0x030000", "0x1a03"), Some(false)); // BMC VGA
        assert_eq!(pci_device_is_gpu("0x020000", "0x8086"), Some(false)); // Intel NIC
                                                                          // Fails closed: an accelerator or 3D controller of ANY vendor, and a
                                                                          // display controller of a vendor not known to be framebuffer-only.
        assert_eq!(pci_device_is_gpu("0x120000", "0x1da3"), Some(true));
        assert_eq!(pci_device_is_gpu("0x030200", "0x1a03"), Some(true));
        assert_eq!(pci_device_is_gpu("0x030000", "0x1ed5"), Some(true));
        assert_eq!(pci_device_is_gpu("garbage", "0x10de"), None);
        assert_eq!(pci_device_is_gpu("0x030000", ""), None);
    }

    /// A synthetic `/` for [`absence_evidence_at`]. Unix-only: real PCI
    /// device directories are named by address (`0000:00:01.0`), and `:` is
    /// not a legal filename character on Windows, where the absence proof
    /// never runs anyway (it is Linux-only in production).
    #[cfg(unix)]
    fn tree(
        pci: &[(&str, &str, &str)],
        drm: &[(&str, Option<&str>)],
        dev: &[&str],
    ) -> tempfile::TempDir {
        let t = tempfile::tempdir().unwrap();
        let r = t.path();
        std::fs::create_dir_all(r.join("dev")).unwrap();
        for d in dev {
            std::fs::write(r.join("dev").join(d), "").unwrap();
        }
        std::fs::create_dir_all(r.join("proc/driver")).unwrap();
        std::fs::create_dir_all(r.join("sys/bus/pci/devices")).unwrap();
        for (addr, class, vendor) in pci {
            let d = r.join("sys/bus/pci/devices").join(addr);
            std::fs::create_dir_all(&d).unwrap();
            std::fs::write(d.join("class"), class).unwrap();
            std::fs::write(d.join("vendor"), vendor).unwrap();
        }
        std::fs::create_dir_all(r.join("sys/class/drm")).unwrap();
        for (card, vendor) in drm {
            let d = r.join("sys/class/drm").join(card).join("device");
            std::fs::create_dir_all(&d).unwrap();
            if let Some(v) = vendor {
                std::fs::write(d.join("vendor"), v).unwrap();
            }
        }
        t
    }

    #[cfg(unix)]
    #[test]
    fn absence_is_proven_only_by_a_clean_tree() {
        // A headless server: a NIC and a BMC display adapter.
        let t = tree(
            &[
                ("0000:00:01.0", "0x020000", "0x8086"),
                ("0000:00:02.0", "0x030000", "0x1a03"),
            ],
            &[("card0", Some("0x1a03"))],
            &["null", "tty"],
        );
        let e = absence_evidence_at(t.path());
        assert!(e.proves_no_gpu(), "{e:?}");

        // A datacenter card with NO driver bound: no DRM card, no /dev node —
        // only PCI sees it, and it must block `[]`.
        let t = tree(&[("0000:41:00.0", "0x030200", "0x10de")], &[], &["null"]);
        let e = absence_evidence_at(t.path());
        assert_eq!(e.gpu_pci_device, Some(true));
        assert!(!e.proves_no_gpu());

        // A platform GPU (DRM card with no PCI vendor) is UNKNOWN.
        let t = tree(&[], &[("card0", None)], &["null"]);
        assert_eq!(absence_evidence_at(t.path()).gpu_class_drm_device, None);

        // The NVIDIA driver's nodes, and WSL's paravirtual device.
        let t = tree(&[], &[], &["nvidiactl", "dxg"]);
        let e = absence_evidence_at(t.path());
        assert_eq!(e.nvidia_driver_present, Some(true));
        assert_eq!(e.wsl_gpu_paravirt, Some(true));

        // The DRM name filter: connectors and render nodes (which have no
        // `device/vendor` of their own) are not cards and are skipped.
        let t = tree(
            &[("0000:00:02.0", "0x030000", "0x1a03")],
            &[
                ("card0", Some("0x1a03")),
                ("card0-HDMI-A-1", None),
                ("renderD128", None),
            ],
            &["null"],
        );
        assert_eq!(
            absence_evidence_at(t.path()).gpu_class_drm_device,
            Some(false)
        );
        // A GPU-vendor DRM card blocks `[]` on its own.
        let t = tree(&[], &[("card1", Some("0x8086"))], &["null"]);
        assert_eq!(
            absence_evidence_at(t.path()).gpu_class_drm_device,
            Some(true)
        );
        // `/proc/driver/nvidia` alone (no /dev nodes yet) is the driver.
        let t = tree(&[], &[], &["null"]);
        std::fs::create_dir_all(t.path().join("proc/driver/nvidia")).unwrap();
        assert_eq!(
            absence_evidence_at(t.path()).nvidia_driver_present,
            Some(true)
        );
        // A PCI entry with no readable class is UNKNOWN, not "not a GPU".
        let t = tree(&[], &[], &["null"]);
        std::fs::create_dir_all(t.path().join("sys/bus/pci/devices/0000:00:03.0")).unwrap();
        assert_eq!(absence_evidence_at(t.path()).gpu_pci_device, None);

        // No sysfs at all is UNKNOWN, never "no devices".
        let empty = tempfile::tempdir().unwrap();
        let e = absence_evidence_at(empty.path());
        assert_eq!(e.gpu_pci_device, None);
        assert_eq!(e.nvidia_driver_present, None);
        assert!(!e.proves_no_gpu());
    }

    /// A stub `nvidia-smi`, run as `sh -c <body>` — never by exec'ing a
    /// freshly written file, which a concurrent fork in this multi-threaded
    /// test binary can make fail with ETXTBSY.
    #[cfg(unix)]
    fn stub(body: &str) -> std::process::Command {
        let mut c = std::process::Command::new("sh");
        c.args(["-c", body]);
        c
    }

    /// Serializes this module's tests that call [`run_command`] (or assert a
    /// successful [`run_raw_guarded`], even under a local `abandoned` guard):
    /// the parked-child test puts a live process in the process-global
    /// [`ABANDONED`], and the held-stdout test parks a reader in the
    /// process-global [`STUCK_READERS`], either of which makes every
    /// concurrent run answer `Failed` by design. Tests elsewhere that reach `run_command` through
    /// `host_gpus_for_capabilities` (the `fleet.rs` capability tests) do NOT
    /// take it, so none of them may assert a `gpu:*` token without taking it.
    #[cfg(unix)]
    static RUN_COMMAND_TESTS: std::sync::Mutex<()> = std::sync::Mutex::new(());

    #[cfg(unix)]
    fn run_command_lock() -> crate::test_env::TestLockGuard {
        crate::test_env::hierarchy_lock(&RUN_COMMAND_TESTS)
    }

    #[cfg(unix)]
    #[test]
    fn running_nvidia_smi_maps_every_outcome() {
        let _serial = run_command_lock();
        let d = tempfile::tempdir().unwrap();
        let t = Duration::from_secs(5);
        assert_eq!(
            run_nvidia_smi(&d.path().join("absent"), t),
            NvidiaReading::Absent
        );
        assert_eq!(
            run_command(stub("printf 'Example GPU, 8188, 999.10, 8.6\\n'"), t),
            NvidiaReading::Gpus(vec![nv("Example GPU", 8188, "999.10", Some("8.6"))])
        );
        // "No devices were found" exits non-zero.
        assert_eq!(
            run_command(stub("echo 'No devices were found'; exit 6"), t),
            NvidiaReading::Failed
        );
        // A wedged binary is killed at the timeout — under a LOCAL guard (see
        // `wedge_under_a_local_guard`).
        wedge_under_a_local_guard();
    }

    /// A wedged binary is killed at the timeout. Run under a LOCAL guard: a
    /// kill not reaped within `REAP_GRACE` parks the child, and parked in the
    /// process-wide [`ABANDONED`] it would block every concurrent test's
    /// query — the published-sample arming test's included — for up to 30 s.
    #[cfg(unix)]
    fn wedge_under_a_local_guard() {
        let local = std::sync::Mutex::new(Vec::new());
        let started = std::time::Instant::now();
        assert_eq!(
            run_raw_guarded(stub("exec sleep 30"), Duration::from_millis(300), &local),
            SmiRun::Failed
        );
        assert!(started.elapsed() < Duration::from_secs(5));
        for c in local.lock().unwrap_or_else(|e| e.into_inner()).iter_mut() {
            let _ = c.kill();
            let _ = c.wait();
        }
    }

    /// A steadily slow query warns once when it starts timing out, not every
    /// tick; only a successful run re-arms the warning. Keyed per query.
    #[test]
    fn a_steady_timeout_warns_once_until_the_query_recovers() {
        let q = "--query-test-only=steady-timeout";
        let other = "--query-test-only=other";
        assert!(note_timed_out(q, true), "the first timeout warns");
        assert!(!note_timed_out(q, true), "a repeat does not");
        assert!(note_timed_out(other, true), "another query is its own key");
        assert!(!note_timed_out(q, false), "a recovery is not a warning");
        assert!(note_timed_out(q, true), "after a recovery it warns again");
        assert!(!note_timed_out(other, false));
        assert!(!note_timed_out(q, false));
    }

    /// The change gate's WIRING in [`run_raw_guarded`]: a timed-out run records
    /// its query, and an exit-0 run of the same query clears it. The extra
    /// argument is `$0` to `sh -c`, which gives this stub a key of its own.
    #[cfg(unix)]
    #[test]
    fn a_timeout_is_recorded_and_a_success_clears_it() {
        let _serial = run_command_lock();
        let key = "--query-test-only=wiring";
        let with_key = |body: &str| {
            let mut c = stub(body);
            c.arg(key);
            c
        };
        let local = std::sync::Mutex::new(Vec::new());
        assert_eq!(
            run_raw_guarded(
                with_key("exec sleep 30"),
                Duration::from_millis(300),
                &local
            ),
            SmiRun::Failed
        );
        for c in local.lock().unwrap_or_else(|e| e.into_inner()).iter_mut() {
            let _ = c.kill();
            let _ = c.wait();
        }
        assert!(!abandoned_alive_in(&local));
        assert!(!note_timed_out(key, true), "the timeout was recorded");
        assert_eq!(
            run_raw_guarded(with_key("printf ok"), Duration::from_secs(5), &local),
            SmiRun::Stdout("ok".into())
        );
        assert!(note_timed_out(key, true), "the exit-0 run cleared it");
        assert!(!note_timed_out(key, false));
    }

    /// The raw runner hands back stdout unparsed, so a query of ANY shape
    /// (`fleet::gpu_sample`'s five-column one) gets the same bounds.
    #[cfg(unix)]
    #[test]
    fn the_raw_runner_returns_stdout_and_maps_failures() {
        let _serial = run_command_lock();
        let d = tempfile::tempdir().unwrap();
        let t = Duration::from_secs(5);
        assert_eq!(
            run_smi_args(&d.path().join("absent"), &["-q"], t),
            SmiRun::Absent
        );
        assert_eq!(
            run_raw(stub("printf '0, 3, 3561, 25.43, 45\\n'"), t),
            SmiRun::Stdout("0, 3, 3561, 25.43, 45\n".into())
        );
        assert_eq!(run_raw(stub("exit 6"), t), SmiRun::Failed);
        // Non-UTF-8 output is a failure.
        assert_eq!(run_raw(stub("printf '\\377\\376'"), t), SmiRun::Failed);
        wedge_under_a_local_guard();
    }

    /// While a parked child is alive, no new `nvidia-smi` is spawned through
    /// the same guard; once it exits, it is reaped and spawning resumes. Run
    /// against a LOCAL guard so a concurrent test is never blocked by it.
    #[cfg(unix)]
    #[test]
    fn a_parked_live_child_blocks_every_later_spawn_until_it_exits() {
        let _serial = run_command_lock();
        let d = tempfile::tempdir().unwrap();
        let marker = d.path().join("spawned");
        let body = format!("touch '{}'; printf ok", marker.display());
        let guard = std::sync::Mutex::new(Vec::new());
        // Whatever fails below, no `sleep 30` outlives the test: every child
        // still in the guard is killed and reaped on the way out. A child the
        // guard already reaped is gone from it, so no recycled pid is signalled.
        struct KillAll<'a>(&'a std::sync::Mutex<Vec<std::process::Child>>);
        impl Drop for KillAll<'_> {
            fn drop(&mut self) {
                let mut g = self.0.lock().unwrap_or_else(|e| e.into_inner());
                for c in g.iter_mut() {
                    let _ = c.kill();
                    let _ = c.wait();
                }
            }
        }
        let _kill_all = KillAll(&guard);
        // Two parked children — one per caller (inventory and dynamic axes).
        for _ in 0..2 {
            let parked = std::process::Command::new("sleep")
                .arg("30")
                .spawn()
                .expect("sleep spawns");
            guard.lock().unwrap().push(parked);
        }

        let t = Duration::from_secs(5);
        assert_eq!(run_raw_guarded(stub(&body), t, &guard), SmiRun::Failed);
        assert!(
            !marker.exists(),
            "nothing may be spawned while one is wedged"
        );
        assert!(abandoned_alive_in(&guard));

        // The first exits; the second still blocks.
        {
            let mut g = guard.lock().unwrap();
            g[0].kill().expect("kill the first parked child");
            let _ = g[0].wait();
        }
        assert!(abandoned_alive_in(&guard), "the second child still lives");
        assert_eq!(guard.lock().unwrap().len(), 1, "the exited one is reaped");
        assert_eq!(run_raw_guarded(stub(&body), t, &guard), SmiRun::Failed);
        assert!(!marker.exists());

        // The last exits: the next check reaps it and spawning resumes.
        guard.lock().unwrap()[0]
            .kill()
            .expect("kill the parked child");
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while abandoned_alive_in(&guard) && std::time::Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(!abandoned_alive_in(&guard), "an exited child is reaped");
        assert!(guard.lock().unwrap().is_empty());
        assert_eq!(
            run_raw_guarded(stub(&body), t, &guard),
            SmiRun::Stdout("ok".into())
        );
        assert!(marker.exists());
    }

    /// Both callers — the inventory ([`run_command`]) and every other query
    /// ([`run_smi_args`], behind [`nvidia_smi`]) — run through [`run_raw`],
    /// and only [`run_raw`] reaches the guarded runner, with the ONE
    /// process-wide [`ABANDONED`] list. So a child either caller parked
    /// blocks the other's next spawn. A lexical guard over the production
    /// half of this file.
    #[test]
    fn every_nvidia_smi_run_goes_through_the_one_process_wide_guard() {
        let src = include_str!("gpu.rs");
        let prod = src.split_once("\n#[cfg(test)]").map_or(src, |(a, _)| a);
        let body_of = |name: &str| -> &'static str {
            let (_, rest) = prod
                .split_once(&format!("fn {name}("))
                .unwrap_or_else(|| panic!("{name} is defined"));
            rest.split_once("\n}\n").map_or(rest, |(b, _)| b)
        };
        assert!(body_of("run_command").contains("run_raw(cmd, timeout)"));
        assert!(body_of("run_smi_args").contains("run_raw(cmd, timeout)"));
        assert!(body_of("run_raw").contains("run_raw_guarded(cmd, timeout, &ABANDONED)"));
        assert!(body_of("nvidia_smi").contains("run_smi_args("));
        // The guarded runner is reached from run_raw alone (its definition
        // plus that one call), and nothing spawns from a second guard list.
        assert_eq!(prod.matches("run_raw_guarded(").count(), 2);
        assert_eq!(prod.matches("static ABANDONED").count(), 1);
        // The held-stdout guard is checked in the one runner both callers
        // share, over the one process-wide list.
        assert!(body_of("run_raw_guarded").contains("stuck_reader_pending()"));
        assert_eq!(prod.matches("static STUCK_READERS").count(), 1);
    }

    /// The held-stdout guard is a LIST, like [`ABANDONED`]: with two readers
    /// parked (one per caller), the first finishing does not let a spawn
    /// through while the second is still blocked — and it blocks a run under
    /// any `abandoned` guard, because both callers share it.
    #[cfg(unix)]
    #[test]
    fn every_parked_stdout_reader_blocks_later_spawns_until_it_finishes() {
        let _serial = run_command_lock();
        /// Clears whatever this test parked, on every exit path — a failed
        /// assertion must not leave every later run answering `Failed`.
        struct Unpark;
        impl Drop for Unpark {
            fn drop(&mut self) {
                STUCK_READERS
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .clear();
            }
        }
        let _unpark = Unpark;
        let d = tempfile::tempdir().unwrap();
        let marker = d.path().join("spawned");
        let body = format!("touch '{}'; printf ok", marker.display());
        let local = std::sync::Mutex::new(Vec::new());
        let t = Duration::from_secs(5);
        let (tx1, rx1) = std::sync::mpsc::sync_channel::<ReaderResult>(1);
        let (tx2, rx2) = std::sync::mpsc::sync_channel::<ReaderResult>(1);
        {
            let mut g = STUCK_READERS.lock().unwrap();
            assert!(g.is_empty(), "a reader was already parked");
            g.push(rx1);
            g.push(rx2);
        }
        assert!(stuck_reader_pending());
        assert_eq!(run_raw_guarded(stub(&body), t, &local), SmiRun::Failed);
        assert!(!marker.exists(), "nothing may be spawned while one is held");

        // The first finishes; the second still blocks.
        tx1.send(Ok(Vec::new())).unwrap();
        assert!(stuck_reader_pending(), "the second reader is still blocked");
        assert_eq!(
            STUCK_READERS.lock().unwrap().len(),
            1,
            "the finished one is dropped"
        );
        assert_eq!(run_raw_guarded(stub(&body), t, &local), SmiRun::Failed);
        assert!(!marker.exists());

        // The last one's thread goes away: spawning resumes.
        drop(tx2);
        assert!(!stuck_reader_pending());
        assert_eq!(
            run_raw_guarded(stub(&body), t, &local),
            SmiRun::Stdout("ok".into())
        );
        assert!(marker.exists());
    }

    /// A stub whose `sh` exits 0 at once while a background writer streams
    /// one valid row followed by `pad` newlines. The background writer is
    /// what lets more than a pipe's capacity reach the reader: a foreground
    /// writer would block on the full pipe and the run would time out
    /// instead, never reaching the `MAX_STDOUT` check. (A single-process
    /// `nvidia-smi` on Linux cannot exit having written more than the 64 KiB
    /// pipe capacity, so production meets this branch only on a platform or
    /// pipe size that allows it — the test covers the branch, not a shape a
    /// real `nvidia-smi` is known to produce.)
    #[cfg(unix)]
    fn row_then_newlines(pad: u64) -> std::process::Command {
        stub(&format!(
            "{{ printf 'Example GPU, 8188, 999.10, 8.6\\n'; \
             head -c {pad} /dev/zero | tr '\\000' '\\n'; }} &"
        ))
    }

    #[cfg(unix)]
    #[test]
    fn output_over_max_stdout_fails_and_is_never_published_truncated() {
        let _serial = run_command_lock();
        let t = Duration::from_secs(10);
        let row = NvidiaReading::Gpus(vec![nv("Example GPU", 8188, "999.10", Some("8.6"))]);
        // Control: the same shape under the bound is read whole and parses,
        // so the failure below is the size check and not the stub.
        assert_eq!(run_command(row_then_newlines(1024), t), row);
        // Over the bound: the first MAX_STDOUT + 1 bytes are one valid row
        // and blank lines, which WOULD parse as a complete one-GPU reading
        // if the cut were accepted. It must be Failed.
        assert_eq!(
            run_command(row_then_newlines(MAX_STDOUT + 4096), t),
            NvidiaReading::Failed
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_timed_out_nvidia_smi_is_killed_and_reaped() {
        let _serial = run_command_lock();
        let d = tempfile::tempdir().unwrap();
        let pidfile = d.path().join("pid");
        let started = std::time::Instant::now();
        assert_eq!(
            // The path rides as `$1`, never spliced into the script.
            // 2 s, not less: on a loaded box `sh` must reach `echo` first.
            run_command(
                {
                    let mut c = stub("echo $$ > \"$1\"; exec sleep 30");
                    c.arg("sh").arg(&pidfile);
                    c
                },
                Duration::from_secs(2),
            ),
            NvidiaReading::Failed
        );
        assert!(started.elapsed() < Duration::from_secs(5));
        let pid: u32 = std::fs::read_to_string(&pidfile)
            .expect("the stub ran far enough to record its pid")
            .trim()
            .parse()
            .unwrap();
        // Reaped, not merely killed: a zombie keeps its /proc entry.
        assert!(
            !std::path::Path::new(&format!("/proc/{pid}")).exists(),
            "the timed-out child {pid} was left running or unreaped"
        );
        // Reaped inside REAP_GRACE, so nothing was parked and the next
        // measurement runs.
        assert!(!abandoned_still_alive());
        assert_eq!(
            run_command(
                stub("printf 'Example GPU, 8188, 999.10, 8.6\\n'"),
                Duration::from_secs(5)
            ),
            NvidiaReading::Gpus(vec![nv("Example GPU", 8188, "999.10", Some("8.6"))])
        );
    }

    /// Finding 32433bba: the post-exit stdout read used to be unbounded. Here
    /// `sh` exits 0 at once while a background `sleep` inherits its stdout
    /// and writes nothing, so EOF never arrives until that `sleep` exits. The
    /// read must give up inside `timeout` and answer UNKNOWN.
    #[cfg(target_os = "linux")]
    #[test]
    fn an_exited_child_whose_descendant_holds_stdout_fails_within_timeout() {
        let _serial = run_command_lock();
        let d = tempfile::tempdir().unwrap();
        let pidfile = d.path().join("pid");
        let started = std::time::Instant::now();
        let reading = run_command(
            {
                // The path rides as `$1`, never spliced into the script.
                let mut c = stub("sleep 30 & echo $! > \"$1\"; exit 0");
                c.arg("sh").arg(&pidfile);
                c
            },
            Duration::from_secs(2),
        );
        let elapsed = started.elapsed();
        // Kill the descendant before asserting, so a failure leaves nothing
        // behind; its exit also closes the pipe and ends the reader thread.
        if let Some(pid) = std::fs::read_to_string(&pidfile)
            .ok()
            .and_then(|s| s.trim().parse::<i32>().ok())
        {
            // SAFETY: kill(2) on a pid this test's own stub spawned.
            unsafe { libc::kill(pid, libc::SIGKILL) };
        }
        // `sh` writes the pid before it exits, so a missing pidfile means it
        // was killed at the timeout and the post-exit read never ran: that
        // would pass below without exercising the bound at all.
        assert!(
            pidfile.exists(),
            "sh did not exit inside the timeout, so the post-exit read was never reached"
        );
        assert_eq!(reading, NvidiaReading::Failed);
        assert!(
            elapsed < Duration::from_secs(5),
            "the post-exit read waited {elapsed:?} on a pipe a descendant held open"
        );
        // While the reader is parked no new measurement starts; once the
        // killed descendant's pipe closes it clears within milliseconds. The
        // 40 s deadline is only a safety margin.
        let deadline = std::time::Instant::now() + Duration::from_secs(40);
        while stuck_reader_pending() {
            assert!(
                std::time::Instant::now() < deadline,
                "the parked stdout reader never finished"
            );
            std::thread::sleep(Duration::from_millis(20));
        }
        assert_eq!(
            run_command(
                stub("printf 'Example GPU, 8188, 999.10, 8.6\\n'"),
                Duration::from_secs(5)
            ),
            NvidiaReading::Gpus(vec![nv("Example GPU", 8188, "999.10", Some("8.6"))])
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_parked_child_blocks_new_measurements_until_it_exits() {
        let _serial = run_command_lock();
        let d = tempfile::tempdir().unwrap();
        let ran = d.path().join("ran");
        let measure = || {
            let mut c = stub("touch \"$1\"; printf 'Example GPU, 8188, 999.10, 8.6\\n'");
            c.arg("sh").arg(&ran);
            c
        };
        /// Kills, reaps and clears whatever is parked, on every exit path —
        /// a failed assertion must not leave a live child making every later
        /// `run_command` test answer `Failed`.
        struct Unpark;
        impl Drop for Unpark {
            fn drop(&mut self) {
                let mut g = ABANDONED
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                for mut c in g.drain(..) {
                    let _ = c.kill();
                    let _ = c.wait();
                }
            }
        }
        let _unpark = Unpark;
        let parked = std::process::Command::new("sleep")
            .arg("30")
            .spawn()
            .unwrap();
        {
            let mut g = ABANDONED.lock().unwrap();
            assert!(g.is_empty(), "a child was already parked");
            g.push(parked);
        }
        // While the parked child lives: UNKNOWN, and no second process.
        assert_eq!(
            run_command(measure(), Duration::from_secs(5)),
            NvidiaReading::Failed
        );
        assert!(
            !ran.exists(),
            "a new nvidia-smi was started beside a parked one"
        );
        // Once it exits it is reaped, and measuring resumes.
        let _ = ABANDONED.lock().unwrap()[0].kill();
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while abandoned_still_alive() {
            assert!(
                std::time::Instant::now() < deadline,
                "the parked child was never reaped"
            );
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(ABANDONED.lock().unwrap().is_empty());
        assert_eq!(
            run_command(measure(), Duration::from_secs(5)),
            NvidiaReading::Gpus(vec![nv("Example GPU", 8188, "999.10", Some("8.6"))])
        );
        assert!(ran.exists());
    }

    #[test]
    fn the_wsl_fallback_is_tried_only_when_path_has_no_nvidia_smi() {
        let path = std::path::Path::new("nvidia-smi");
        let wsl = std::path::Path::new("/usr/lib/wsl/lib/nvidia-smi");
        let listed = NvidiaReading::Gpus(vec![nv("Example GPU", 1, "1.0", Some("8.6"))]);
        let tried = std::cell::RefCell::new(Vec::new());
        let run = |answers: Vec<(&'static std::path::Path, NvidiaReading)>| {
            move |p: &std::path::Path| {
                answers
                    .iter()
                    .find(|(q, _)| *q == p)
                    .map(|(_, r)| r.clone())
                    .unwrap()
            }
        };
        // PATH absent, fallback installed → the fallback's answer.
        let r = nvidia_reading_with(
            &[path, wsl],
            |p| {
                tried.borrow_mut().push(p.to_path_buf());
                true
            },
            run(vec![(path, NvidiaReading::Absent), (wsl, listed.clone())]),
        );
        assert_eq!(r, listed);
        // PATH answered (even with a failure) → the fallback is not run.
        let r = nvidia_reading_with(
            &[path, wsl],
            |_| true,
            run(vec![(path, NvidiaReading::Failed)]),
        );
        assert_eq!(r, NvidiaReading::Failed);
        // Fallback not installed → Absent.
        let r = nvidia_reading_with(
            &[path, wsl],
            |_| false,
            run(vec![(path, NvidiaReading::Absent)]),
        );
        assert_eq!(r, NvidiaReading::Absent);
        // The bare PATH name is never pre-checked with `exists`.
        assert_eq!(*tried.borrow(), vec![wsl.to_path_buf()]);
    }

    #[test]
    fn absence_evidence_is_never_read_after_a_failure() {
        assert!(wants_absence_evidence(&NvidiaReading::Absent));
        assert!(wants_absence_evidence(&NvidiaReading::Gpus(vec![])));
        assert!(!wants_absence_evidence(&NvidiaReading::Failed));
        assert!(!wants_absence_evidence(&NvidiaReading::Gpus(vec![nv(
            "x",
            1,
            "1",
            Some("8.6")
        )])));
    }

    #[test]
    fn a_claim_lets_exactly_one_caller_measure() {
        let t0 = std::time::Instant::now();
        // Cold: the first caller measures; the claim is visible to the next.
        let (c, measure) = GpuCache::claim(None, t0);
        assert!(measure);
        assert_eq!(c.reading, None);
        let (c2, measure) = GpuCache::claim(Some(c.clone()), t0 + Duration::from_millis(1));
        assert!(
            !measure,
            "a second caller during the measurement does not fork"
        );
        assert_eq!(c2, c);

        // Warm and due: the claimant moves `at`, keeping the old reading and
        // last-known for everyone else meanwhile.
        let g = vec![nv("Example GPU", 8188, "1.0", Some("8.6"))];
        let warm = GpuCache::record(None, Some(g.clone()), t0);
        let t1 = t0 + GPU_READING_TTL;
        let (claimed, measure) = GpuCache::claim(Some(warm), t1);
        assert!(measure);
        assert_eq!(claimed.at, t1);
        assert_eq!(claimed.reading, Some(g.clone()));
        let (_, measure) = GpuCache::claim(Some(claimed.clone()), t1);
        assert!(!measure);
        // ...and recording a failure over the claim keeps last-known.
        let failed = GpuCache::record(Some(claimed), None, t1);
        assert_eq!(failed.for_capabilities(t1, false), Some(g));
    }

    #[test]
    fn the_cache_is_single_flight_and_capabilities_outlive_one_failure() {
        let t0 = std::time::Instant::now();
        assert!(GpuCache::due(None, t0));
        let g = vec![nv("Example GPU", 8188, "1.0", Some("8.6"))];
        let c = GpuCache::record(None, Some(g.clone()), t0);
        assert!(!GpuCache::due(Some(&c), t0 + Duration::from_secs(10)));
        assert!(GpuCache::due(Some(&c), t0 + GPU_READING_TTL));

        // A failed measurement: the report says UNKNOWN, the capabilities
        // keep the last known reading for LAST_KNOWN_TTL, then drop it.
        let t1 = t0 + GPU_READING_TTL;
        let failed = GpuCache::record(Some(c), None, t1);
        assert_eq!(failed.reading, None);
        assert_eq!(failed.for_capabilities(t1, false), Some(g.clone()));
        assert_eq!(failed.for_capabilities(t0 + LAST_KNOWN_TTL, false), None);
        // A wedged `nvidia-smi` withdraws the tokens at once — even with a
        // current reading.
        assert_eq!(failed.for_capabilities(t1, true), None);
        let current = GpuCache::record(None, Some(g.clone()), t1);
        assert_eq!(current.for_capabilities(t1, true), None);

        // A measured `[]` is known, and replaces the last known list.
        let none = GpuCache::record(Some(failed), Some(vec![]), t1);
        assert_eq!(none.for_capabilities(t1, false), Some(vec![]));
    }

    fn proven() -> AbsenceEvidence {
        AbsenceEvidence {
            nvidia_driver_present: Some(false),
            wsl_gpu_paravirt: Some(false),
            gpu_pci_device: Some(false),
            gpu_class_drm_device: Some(false),
        }
    }

    #[test]
    fn empty_list_needs_positive_proof_and_failure_is_always_unknown() {
        let g = vec![nv("Example GPU", 8188, "1.0", Some("8.6"))];
        assert_eq!(decide(NvidiaReading::Gpus(g.clone()), None), Some(g));

        assert_eq!(decide(NvidiaReading::Absent, Some(proven())), Some(vec![]));
        assert_eq!(
            decide(NvidiaReading::Gpus(vec![]), Some(proven())),
            Some(vec![])
        );

        // Off Linux there is no evidence: absent binary is UNKNOWN.
        assert_eq!(decide(NvidiaReading::Absent, None), None);
        // A failure is never `[]`, whatever the evidence says.
        assert_eq!(decide(NvidiaReading::Failed, Some(proven())), None);

        // Each single dissenting or unreadable check keeps it UNKNOWN.
        for e in [
            AbsenceEvidence {
                nvidia_driver_present: Some(true),
                ..proven()
            },
            AbsenceEvidence {
                nvidia_driver_present: None,
                ..proven()
            },
            AbsenceEvidence {
                wsl_gpu_paravirt: Some(true),
                ..proven()
            },
            AbsenceEvidence {
                wsl_gpu_paravirt: None,
                ..proven()
            },
            AbsenceEvidence {
                gpu_class_drm_device: Some(true),
                ..proven()
            },
            AbsenceEvidence {
                gpu_class_drm_device: None,
                ..proven()
            },
            AbsenceEvidence {
                gpu_pci_device: Some(true),
                ..proven()
            },
            AbsenceEvidence {
                gpu_pci_device: None,
                ..proven()
            },
        ] {
            assert_eq!(decide(NvidiaReading::Absent, Some(e)), None, "{e:?}");
        }
    }

    #[test]
    fn display_vendors_fail_closed_except_known_framebuffers() {
        assert_eq!(display_vendor_may_be_gpu("0x10de\n"), Some(true));
        assert_eq!(display_vendor_may_be_gpu("0x1002"), Some(true));
        assert_eq!(display_vendor_may_be_gpu("0x8086\n"), Some(true));
        // An unlisted vendor is a possible GPU, not a framebuffer.
        assert_eq!(display_vendor_may_be_gpu("0x1ed5"), Some(true));
        assert_eq!(display_vendor_may_be_gpu("0x1a03\n"), Some(false)); // BMC VGA
        assert_eq!(display_vendor_may_be_gpu("0x1af4\n"), Some(false)); // virtio
        assert_eq!(display_vendor_may_be_gpu(""), None);
        assert_eq!(display_vendor_may_be_gpu("garbage"), None);
    }

    #[test]
    fn a_guest_takes_the_hosts_reading_only_through_dxg() {
        let host = vec![nv("Example GPU", 8188, "1.0", Some("8.6"))];
        assert_eq!(guest_gpus(Some(true), Some(&host)), Some(host.clone()));
        assert_eq!(guest_gpus(Some(true), None), None);
        assert_eq!(guest_gpus(Some(false), Some(&host)), Some(vec![]));
        assert_eq!(guest_gpus(Some(false), None), Some(vec![]));
        assert_eq!(guest_gpus(None, Some(&host)), None);
    }

    #[test]
    fn capability_tokens_name_cuda_and_the_largest_cards_vram() {
        let g = vec![
            nv("Example GPU Model B", 8188, "1.0", Some("8.6")),
            nv("Example GPU Model A", 32607, "1.0", Some("12.0")),
        ];
        assert_eq!(capability_tokens(Some(&g)), vec!["gpu:cuda", "gpu:vram:32"]);
        assert_eq!(
            capability_tokens(Some(&[nv("Example GPU", 24564, "1.0", Some("8.9"))])),
            vec!["gpu:cuda", "gpu:vram:24"]
        );
        // VRAM unknown: CUDA still advertised, no VRAM token.
        let mut no_vram = nv("Example GPU", 1, "1.0", Some("8.6"));
        no_vram.vram_bytes = None;
        assert_eq!(capability_tokens(Some(&[no_vram])), vec!["gpu:cuda"]);
        // Unknown or none: nothing.
        assert!(capability_tokens(None).is_empty());
        assert!(capability_tokens(Some(&[])).is_empty());
        // A sub-half-GiB card rounds to zero and gets no VRAM token.
        assert_eq!(
            capability_tokens(Some(&[Gpu {
                vram_bytes: Some(GIB / 4),
                ..nv("x", 0, "1", Some("5.0"))
            }])),
            vec!["gpu:cuda"]
        );
    }

    #[test]
    fn the_wire_shape_is_the_amendments_shape() {
        let v = serde_json::to_value(vec![nv("Example GPU", 1024, "999.10", Some("8.6"))]).unwrap();
        assert_eq!(
            v,
            serde_json::json!([{
                "vendor": "nvidia",
                "model": "Example GPU",
                "vram_bytes": 1073741824_u64,
                "driver": "999.10",
                "compute_capability": "8.6"
            }])
        );
    }
}
