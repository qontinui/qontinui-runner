//! Health Monitoring Module
//!
//! Provides periodic health monitoring to detect gradual resource exhaustion
//! that could lead to application crashes. Logs memory usage, thread count,
//! and other system metrics.

#![allow(dead_code)]

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU32, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tracing::{debug, error, info, warn};

use crate::window_freeze_notice;
use qontinui_runner_lib::command_lane::{self, RunningCommand};
use qontinui_runner_lib::wedge_diagnostics::{capture_thread_name_census, ThreadNameCensus};

/// Interval between health checks in seconds
const HEALTH_CHECK_INTERVAL_SECS: u64 = 60;

/// Resident-memory threshold in MiB above which the health loop WARNs
/// "possible memory leak". A log line only: no route serves a verdict from
/// this threshold. `/health`'s memory verdict is `spawnAdmission.memory`, from
/// `resource_guard`'s free-commit lane — a different quantity and limit.
///
/// 8 GiB, calibrated 2026-11-11: healthy runners plateau at 3.1-3.6 GiB
/// resident (`qontinui-dev-notes`
/// `devops-data/2026-11-11-runner-rss-nilan/fit.md`), so 8 GiB is 2.2x the
/// highest healthy plateau — the same NUMBER as coord's S12 absolute warn arm
/// (plan `2026-11-11-devops-runner-self-rss-is-absent-from-the-resource-sample`),
/// though not the same quantity: coord grades private bytes (RssAnon + swap),
/// this compares resident memory, so the two need not fire together.
/// The previous 1 GiB sat BELOW every healthy runner at rest, so it fired once
/// a minute forever (~1,440 "possible memory leak" lines a day) and marked a
/// healthy runner unhealthy: a detector that always fires detects nothing.
/// Slow leaks below this level are coord's sustained-slope arm's to catch.
const MEMORY_WARNING_THRESHOLD_MB: u64 = 8 * 1024;

/// The memory-warning predicate the 60 s log loop applies. Its only consumer
/// is that `warn!` line, so this is a leak breadcrumb, not a health verdict:
/// the runner's in-process memory verdict is `resource_guard`'s free-commit
/// lane (on `/health` as `spawnAdmission.memory` while the session guard is
/// enabled), and coord's S12 arm grades the runner's resident memory fleet-side.
fn memory_exceeds_warning(memory_mb: u64) -> bool {
    memory_mb > MEMORY_WARNING_THRESHOLD_MB
}

/// Thread count threshold to trigger a warning.
/// Set to 150 to avoid false positives — the runner legitimately uses 100-130
/// threads during normal operation (tokio runtime, bridges, background tasks).
///
/// **The 100-130 band above is STALE, measured 2026-08-30.** A live, idle
/// runner (debug build, embedded Postgres, full bridge set) sampled every 3 s
/// on the Linux dev box sat at **150-151** threads — at and just over this
/// threshold, so this line now fires as a matter of course rather than on an
/// anomaly. The number is left alone deliberately: this is a LOG threshold,
/// where the cost of a false positive is one line a minute, and re-measuring
/// the band on every platform is not this change's job.
///
/// It is `pub(crate)` so the spawn gate can say what it is NOT: the gate's
/// thread ceilings ([`crate::settings::SHIPPED_WARN_THREAD_CEILING`],
/// [`crate::resource_guard::THREAD_CEILING_MIN`]) must sit strictly ABOVE this
/// number, and a test pins that. A ceiling at a count the process already
/// carries at rest would refuse or warn on every spawn forever — which is what
/// reusing this constant verbatim as the gate's warn ceiling would have done.
pub(crate) const THREAD_WARNING_THRESHOLD: usize = 150;

/// How often the monitor self-probes `/livez`.
const SELF_PROBE_INTERVAL_SECS: u64 = 5;

/// Per-probe timeout. Generous for a handler that returns a literal 200 —
/// anything slower than this is already a symptom, not latency.
const SELF_PROBE_TIMEOUT_SECS: u64 = 5;

/// A `/livez` that SUCCEEDS but takes longer than this is still a fault.
///
/// The handler returns a literal 200 with no IO, so its latency measures one
/// thing only: how long the API runtime took to schedule it. Anything at this
/// scale is starvation, not work. The binary alive/dead detector below cannot
/// see it — a 4.9s answer is "alive" on a 5s timeout — which is how the
/// 2026-08 wedge spent hours degrading before it ever crossed into silence.
const SLOW_PROBE_WARN_MS: u128 = 1_000;

/// Minimum gap between slow-probe WARNs while the API stays slow.
///
/// The probe ticks every 5s; warning on every tick would emit ~720 lines an
/// hour for a condition that is already reported. One line a minute keeps the
/// degradation continuously visible without becoming the log's bulk.
const SLOW_PROBE_REWARN_SECS: u64 = 60;

/// Consecutive failed probes before declaring the backend wedged.
///
/// 3 × 5s ≈ 15s of continuous silence. Above the noise floor of a single
/// dropped connection or a GC pause; far below the 7 hours the 2026-08-08
/// incident went unnoticed.
const WEDGE_FAILURE_THRESHOLD: u32 = 3;

/// Re-escalate every N further consecutive failures (≈5 min at a 5s probe)
/// so a long wedge stays visible without flooding the log.
const WEDGE_REESCALATION_EVERY: u32 = 60;

/// The failed probe at which a wedge is first reported again.
const FIRST_REESCALATION: u32 = WEDGE_FAILURE_THRESHOLD + WEDGE_REESCALATION_EVERY;

/// Per-sample timeout for the native message-loop probe, in milliseconds.
///
/// 3s deliberately matches `mcp::ui_bridge::window_probe`'s
/// `WINDOW_GETTER_TIMEOUT` — the bound this tree already decided a healthy
/// event loop must beat — so the two liveness surfaces cannot disagree about
/// what "slow" means. It must stay strictly below the sample interval, or the
/// probe would stretch the cadence of the loop it rides on; a unit test pins
/// that ordering.
pub const UI_THREAD_PROBE_TIMEOUT_MS: u32 = 3_000;

/// Flag to control the health monitor
static MONITOR_RUNNING: AtomicBool = AtomicBool::new(false);

/// Set while the backend is believed wedged, so other in-process surfaces can
/// read it without waiting on the monitor thread.
static BACKEND_WEDGED: AtomicBool = AtomicBool::new(false);

// ── Watchdog-visible state ───────────────────────────────────────────────────
//
// Plain atomics, published by the monitor thread and read by the watchdog
// thread (below). No lock, no channel, no allocation: the watchdog must be
// able to read them when every other thread in the process is stuck.

/// Milliseconds since [`MONOTONIC_EPOCH`] at the probe thread's last completed
/// probe. `0` before the first — see [`monotonic_now_ms`] for why a live stamp
/// is never 0.
static MONITOR_HEARTBEAT_MS: AtomicI64 = AtomicI64::new(0);

/// Milliseconds since [`MONOTONIC_EPOCH`] at the METRICS loop's last liveness
/// stamp, published **before** `collect_metrics`/`log_metrics` as well as after.
///
/// Item 4 (2026-08-24). Iteration 14 gave the monitor a single heartbeat,
/// published only *after* `wedge.observe(..)` — i.e. after the escalation's
/// `error!` had already handed the record to the tracing subscriber. Tracing
/// is a shared-fate path: a blocked writer parks the thread there, the stamp
/// stops moving, and the watchdog can then only ever say
/// `health-monitor-thread-stalled`. That is precisely what the 11-minute
/// outage produced — every incident a monitor-stall, `backend-wedged` never
/// once, and `consecutive /livez failures` reading **0**, because that store
/// came after the blocking call too.
///
/// Two changes close it: the probe loop gets its OWN thread and its own stamp
/// (so slow or blocked metrics work can no longer suppress wedge detection),
/// and this stamp lets the watchdog name a stalled metrics loop as its own
/// condition instead of mislabelling it as a dead detector.
static METRICS_HEARTBEAT_MS: AtomicI64 = AtomicI64::new(0);

/// Consecutive failed `/livez` probes, published for the watchdog.
static MONITOR_CONSECUTIVE_FAILURES: AtomicU32 = AtomicU32::new(0);

/// `/livez` has never answered, the boot grace is over and the probe is
/// failing NOW. Published for the systemd keepalive only.
///
/// Separate from `BACKEND_WEDGED`, which stays false until a first answer
/// because its readers call it a wedge. The keepalive needs the case all the
/// same: the listener's bind is what sends `READY=1`, so without this a runner
/// that bound and never served would be kept alive for good.
static NEVER_ANSWERED: AtomicBool = AtomicBool::new(false);

/// Fixed reference point for every heartbeat stamp and every age computed from
/// one.
///
/// **Why not the wall clock (Phase 3, 2026-08-30).** The heartbeat ages the
/// watchdog reports are DELTAS between two stamps, so they were never the
/// `count × nominal interval` estimate `WedgeDetector` used — that part was
/// already measured. What they were is wall-clock: `chrono::Utc::now()` on both
/// sides. An NTP step or a suspend/resume moves that clock between the two
/// reads, and the age it yields is off by the step — including negative, which
/// `(now - then) / 1000` renders as a nonsense age rather than an error. A
/// laptop resuming from sleep is exactly the moment a stall report matters, and
/// it is exactly the moment a wall clock lies.
///
/// `Instant` is monotonic and immune to both. It is not directly storable in an
/// atomic, so the stamps carry milliseconds since this process-wide epoch
/// instead; the deltas are then monotonic by construction.
///
/// The RFC3339 timestamps written into the heartbeat and incident FILES stay on
/// the wall clock deliberately — a human correlating those lines against other
/// logs needs a wall-clock time, and that reading is not arithmetic.
static MONOTONIC_EPOCH: once_cell::sync::Lazy<Instant> = once_cell::sync::Lazy::new(Instant::now);

/// Monotonic milliseconds since process start, for the heartbeat atomics.
///
/// Floored at 1, because `0` is the sentinel for "this thread has never
/// ticked". Without the floor, a stamp published in the first millisecond of
/// the process would be indistinguishable from a thread that never started, and
/// the watchdog would silently treat a live loop as not-yet-running.
fn monotonic_now_ms() -> i64 {
    (MONOTONIC_EPOCH.elapsed().as_millis() as i64).saturating_add(1)
}

/// Elapsed since the process clock's epoch — the time base every boot-stage
/// offset, the bind latency and the never-answered grace are measured on.
///
/// `MONOTONIC_EPOCH` is lazy; `main()` anchors it near its first line (through
/// `boot_stage::stamp(ProcessStart)`), so in production this is "since process
/// start" to within the few instructions before that stamp.
pub(crate) fn process_elapsed() -> Duration {
    MONOTONIC_EPOCH.elapsed()
}

/// How long after process start a `/livez` that has NEVER answered is still
/// read as a boot in progress rather than reported.
///
/// Plan `2026-11-04-runner-wedge-detector-reads-a-boot-as-a-wedge-and-never-bound-is-silent`,
/// D2. Warm boots bind 1.26–1.49 s after the monitor starts (n=9; runner logs
/// 2026-10-23..11-03, `Starting health monitor` → `MCP API server listening`).
/// That sample is measured from MONITOR start while this grace runs from
/// PROCESS start, which is earlier by the pre-monitor boot (logging, panic
/// hooks, instance roots); the difference is small next to the grace and only
/// makes it more lenient. The grace is about 40x the median, with headroom for a
/// cold embedded-Postgres bootstrap
/// the sample does not contain. It reuses the cold-boot allowance rather than
/// minting a second number for the same question. The boot-stage markers log
/// the real bind latency on every start, so the figure can be re-derived from
/// evidence.
const NEVER_ANSWERED_GRACE: Duration =
    Duration::from_millis(crate::webview_recovery::COLD_BUNDLE_BOOT_ALLOWANCE_MS);

/// When this process's own boot work resumed after a deliberate wait, if it
/// waited. Unset on every ordinary launch, where the never-answered grace runs
/// from process start.
static NEVER_ANSWERED_GRACE_START: std::sync::OnceLock<Instant> = std::sync::OnceLock::new();

/// Start the never-answered grace NOW instead of at process start.
///
/// Called by a self-managed upgrade's successor once its predecessor has
/// exited: it may wait up to `runner_upgrade::cli::PREDECESSOR_WAIT` (120 s,
/// twice the grace) before booting at all, and that wait is not a slow boot.
/// Only the grace moves; the report still states the real time since process
/// start.
pub(crate) fn restart_never_answered_grace() {
    let _ = NEVER_ANSWERED_GRACE_START.set(Instant::now());
}

/// How often the watchdog thread wakes to write its heartbeat.
const WATCHDOG_TICK_SECS: u64 = 15;

/// The monitor thread is considered STALLED if its heartbeat is older than
/// this. It probes every 5s, so 3 minutes is ~36 missed beats — far outside
/// any scheduling jitter, and the condition the 2026-08-11 freeze produced
/// (10 breadcrumbs for lesser incidents, then none at all for 2h45m).
const WATCHDOG_MONITOR_STALL_SECS: i64 = 180;

/// While a breadcrumb-worthy condition persists, re-append at most this often
/// so a multi-hour wedge leaves a readable trail instead of a 15s-cadence
/// flood.
const WATCHDOG_REPEAT_SECS: i64 = 300;

/// Set while the *native message loop* is believed hung, so other in-process
/// surfaces can read it without waiting on the monitor thread.
static UI_THREAD_WEDGED: AtomicBool = AtomicBool::new(false);

/// Set while one command is believed to hold a command thread (`command_lane`),
/// for the same readers.
static COMMAND_THREAD_WEDGED: AtomicBool = AtomicBool::new(false);

/// Whether the monitor currently believes the HTTP surface is wedged.
///
/// Read by the UI/status surfaces; never blocks.
pub fn backend_wedged() -> bool {
    BACKEND_WEDGED.load(Ordering::SeqCst)
}

/// Upper bound on ONE probe, enforced by the probe loop itself rather than by
/// reqwest.
///
/// Generous next to `SELF_PROBE_TIMEOUT_SECS`, because it is a backstop for the
/// parts of a probe that reqwest's own timeout does not cover, not a second
/// latency target.
const PROBE_HARD_DEADLINE_SECS: u64 = 20;

/// One `/livez` probe's verdict.
///
/// Three-valued because "the probe could not ask" is neither an answer nor a
/// failure. Before 2026-11-04 it was folded into `true` ("not a failure"),
/// which was harmless while every success only reset a streak — but a success
/// is now also what ends the never-answered arm for good, so a prober that
/// could not ask would have latched `answered_once` and silenced `never_bound`
/// for the rest of the process.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LivezObservation {
    /// `/livez` answered 2xx on the bound port.
    Answered,
    /// `/livez` did not answer — refused, timed out, non-2xx, or the listener
    /// has not bound yet.
    Failed,
    /// The probe could not be asked: no prober thread, or the HTTP client
    /// would not build. Never manufactured into a wedge, never into an answer.
    Unknown,
}

/// Run one `/livez` probe under a deadline the probe loop can always enforce.
///
/// **Why reqwest's own timeout is not enough.** Measured on this box
/// 2026-08-24, during a wedge under heavy memory pressure: the watchdog
/// recorded `probe heartbeat 184s old, metrics heartbeat 4s old`. The metrics
/// loop was ticking fine — so the process was scheduled — while the probe loop
/// was stuck *inside a single probe*, well past its 5s request timeout.
/// `Client::builder().timeout(..)` bounds the REQUEST; it does not bound
/// building the blocking client (which spins up its own runtime on a fresh
/// thread) or dropping it (which shuts that runtime down). Under memory
/// pressure those are exactly the slow parts.
///
/// The consequence was not a slow probe, it was a BLIND detector: with the
/// probe loop stuck, `consecutive_failures` never advanced, `BACKEND_WEDGED`
/// stayed false, and the watchdog could only report a monitor stall — the very
/// mislabel Item 4 exists to remove.
///
/// So the probe runs on ONE dedicated prober thread and the loop waits on it
/// with a std `recv_timeout`. A probe that overruns is reported as a FAILURE —
/// the honest reading, since `/livez` did not answer — and the loop then stops
/// queueing work onto a thread that cannot take it, so every later tick reports
/// immediately instead of re-waiting the deadline. One thread, not one per
/// probe: at a 5s cadence an 11-minute wedge would otherwise leave ~130 stuck
/// threads behind, a leak triggered by the very condition being reported.
struct LivezProber {
    req_tx: std::sync::mpsc::SyncSender<()>,
    res_rx: std::sync::mpsc::Receiver<LivezObservation>,
    /// True while the prober still owes an answer we already gave up on.
    outstanding: bool,
    alive: bool,
}

impl LivezProber {
    fn new() -> Self {
        let (req_tx, req_rx) = std::sync::mpsc::sync_channel::<()>(1);
        let (res_tx, res_rx) = std::sync::mpsc::channel::<LivezObservation>();
        // ONE prober thread for the process, not one per probe. A probe every
        // 5s through an 11-minute wedge would otherwise leave ~130 stuck
        // threads behind — a thread leak triggered by the very condition the
        // detector exists to report.
        let alive = std::thread::Builder::new()
            .name("livez-prober".to_string())
            .spawn(move || {
                // Owned by the single prober thread, so the slow-probe throttle
                // needs no static and no lock.
                let mut last_slow_warn: Option<std::time::Instant> = None;
                while req_rx.recv().is_ok() {
                    let started = std::time::Instant::now();
                    let observation = probe_livez_blocking();
                    let elapsed = started.elapsed();
                    // Only a SUCCESSFUL-but-slow probe is reported here; a
                    // failure is already the wedge detector's business, and
                    // double-reporting it would just double the log volume.
                    if observation == LivezObservation::Answered
                        && elapsed.as_millis() >= SLOW_PROBE_WARN_MS
                        && last_slow_warn.is_none_or(|t| {
                            t.elapsed() >= Duration::from_secs(SLOW_PROBE_REWARN_SECS)
                        })
                    {
                        warn!(
                            elapsed_ms = elapsed.as_millis() as u64,
                            threshold_ms = SLOW_PROBE_WARN_MS as u64,
                            "livez self-probe SLOW: the API answered, but scheduling a no-op \
                             200 took this long — the API runtime's workers are \
                             starved. This is the wedge in its degrading phase, \
                             before the probe starts timing out altogether."
                        );
                        last_slow_warn = Some(std::time::Instant::now());
                    }
                    if res_tx.send(observation).is_err() {
                        break;
                    }
                }
            })
            .is_ok();
        if !alive {
            error!(
                "livez self-probe: the livez-prober thread could not be spawned — every \
                 /livez observation is UNKNOWN for the life of this process, so the \
                 backend wedge rung cannot see a wedge; only the never-answered arm's \
                 `never_answered_probe_unknown` report remains"
            );
        }
        Self {
            req_tx,
            res_rx,
            outstanding: false,
            alive,
        }
    }

    /// Mark the prober thread dead, logging the transition ONCE.
    fn mark_dead(&mut self) {
        if self.alive {
            self.alive = false;
            error!(
                "livez self-probe: the livez-prober thread is gone (channel disconnected) — \
                 every /livez observation is UNKNOWN from here on"
            );
        }
    }

    /// One bounded observation. Never blocks longer than
    /// `PROBE_HARD_DEADLINE_SECS`, whatever the prober is doing.
    fn probe(&mut self) -> LivezObservation {
        use std::sync::mpsc::{RecvTimeoutError, TryRecvError, TrySendError};

        if !self.alive {
            // No prober: UNKNOWN, never a wedge manufactured out of our own
            // defect (the same rule as a client that will not build) — and
            // never an answer either.
            return LivezObservation::Unknown;
        }

        if self.outstanding {
            match self.res_rx.try_recv() {
                // A late answer to an abandoned probe. Discard it — it
                // describes a moment we already reported on — and reuse the
                // thread from the next tick.
                Ok(_late) => self.outstanding = false,
                // Still stuck. `/livez` is not answering; say so, and do NOT
                // queue more work onto a thread that cannot take it.
                Err(TryRecvError::Empty) => return LivezObservation::Failed,
                Err(TryRecvError::Disconnected) => {
                    self.mark_dead();
                    return LivezObservation::Unknown;
                }
            }
        }

        match self.req_tx.try_send(()) {
            Ok(()) => {}
            // The request slot is still full: the thread has not taken the
            // last request, i.e. `/livez` is not being answered.
            Err(TrySendError::Full(())) => return LivezObservation::Failed,
            Err(TrySendError::Disconnected(())) => {
                self.mark_dead();
                return LivezObservation::Unknown;
            }
        }
        match self
            .res_rx
            .recv_timeout(Duration::from_secs(PROBE_HARD_DEADLINE_SECS))
        {
            Ok(observation) => observation,
            Err(RecvTimeoutError::Timeout) => {
                self.outstanding = true;
                LivezObservation::Failed
            }
            Err(RecvTimeoutError::Disconnected) => {
                self.mark_dead();
                LivezObservation::Unknown
            }
        }
    }
}

/// Whether the monitor currently believes the native UI thread has stopped
/// pumping messages.
///
/// A plain atomic read: this is the one fact a wedged runner must be able to
/// report from any thread, including one that cannot touch the event loop.
pub fn ui_thread_wedged() -> bool {
    UI_THREAD_WEDGED.load(Ordering::SeqCst)
}

/// Whether the monitor currently believes that one command holds a command
/// thread, so that what was typed or clicked after it waits.
pub fn command_thread_wedged() -> bool {
    COMMAND_THREAD_WEDGED.load(Ordering::SeqCst)
}

/// The URL the `/livez` self-probe dials: the port the listener ACTUALLY
/// bound — and `None` before the bind, when there is nothing of ours to dial.
///
/// Plan `2026-11-04-runner-wedge-detector-reads-a-boot-as-a-wedge-and-never-bound-is-silent`,
/// D3. This used to read `get_mcp_api_port()` (`QONTINUI_PORT` or the default),
/// so a runner whose bind fell back to another port (`instance::api_ports_to_try`)
/// probed a port it did not hold.
///
/// **No fallback to the configured port, deliberately** (unlike
/// [`crate::mcp::types::bound_port`], which its other callers keep). The bind
/// loop's `+1`/`+2` fallback exists because the configured port can be held by
/// ANOTHER live process; a pre-bind probe of it would get that process's `200`,
/// latch `answered_once`, and silence `never_bound` for a runner that never
/// bound at all. Before the bind the honest reading is "not answering".
fn livez_probe_url() -> Option<String> {
    crate::mcp::types::recorded_bound_port()
        .map(|port| format!("{}/livez", crate::mcp::types::runner_loopback_base(port)))
}

/// Blocking `/livez` probe.
///
/// Deliberately a plain blocking HTTP call on its own OS thread, NOT a
/// `block_on` against the app runtime: routing the probe through the runtime
/// under test would make it hang exactly when it needs to report, and would
/// consume a worker from the pool it is trying to measure.
///
/// Call it through [`probe_livez_bounded`], never directly from the probe
/// loop — on its own it can outlast its own timeout (see there).
fn probe_livez_blocking() -> LivezObservation {
    // Not bound yet: nothing of ours is listening, so this tick is a failure —
    // see `livez_probe_url` for why the configured port is not dialled.
    let Some(url) = livez_probe_url() else {
        return LivezObservation::Failed;
    };
    let client = match reqwest::blocking::Client::builder()
        .timeout(Duration::from_secs(SELF_PROBE_TIMEOUT_SECS))
        .build()
    {
        Ok(c) => c,
        Err(e) => {
            // Cannot build a client: UNKNOWN, rather than manufacturing a
            // wedge (or an answer) out of our own defect.
            warn!("livez self-probe client build failed: {e}");
            return LivezObservation::Unknown;
        }
    };
    match client.get(&url).send() {
        Ok(resp) if resp.status().is_success() => LivezObservation::Answered,
        _ => LivezObservation::Failed,
    }
}

// ───────────────── native message-loop liveness (Phase 4) ─────────────────
//
// Plan: `2026-08-19-runner-blocked-ui-thread-cannot-be-closed.md`, Phase 4.
//
// # This probe is the ONLY detector for the failure it watches
//
// That is not rhetoric, it is the vetted finding, and it is the reason this
// rung exists at all rather than being folded into an existing one:
//
// * `/livez` and `/health` keep answering `200` while the native loop is
//   wedged — measured 2026-08-19 on PID 148320, `Responding: False` with
//   `/health` still returning `200`. So [`probe_livez_blocking`], the
//   2026-08-07 detector, is blind here **by construction**.
// * The WebView2 `ProcessFailed` push event (`webview_recovery`, 2026-08-01)
//   cannot fire: **no process died**.
// * The shipped `ui_stale` / `UI_DEAD_AFTER_MS` backstop is blind too. The
//   frontend runs an *unconditional* 3s HTTP pong
//   (`src/hooks/useUIBridgeEventHandler.ts` → `POST /ui-bridge/pong` →
//   `mcp/ui_bridge/capabilities.rs`), and WebView2 services `fetch` in the
//   browser/network process, not on the host's UI thread. So
//   `ui_bridge_last_pong` stays fresh throughout the hang and
//   `derived_status` stays `healthy`. Giving that atom provenance is a
//   separate, later change — do not assume it has landed.
//
// There is therefore no 90s floor under this on Windows: without this probe
// the condition is not detected late, it is **never detected**.

/// One observation of the native message loop.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct UiThreadSample {
    /// The loop answered a `WM_NULL` round-trip inside the timeout.
    pub pumping: bool,
    /// `IsHungAppWindow`'s independent verdict, sampled in the same tick as a
    /// free cross-check. Its threshold is OS-internal and untunable, which is
    /// why it corroborates rather than decides. `None` where the OS cannot be
    /// asked at all.
    pub os_reports_hung: Option<bool>,
    /// `GetLastError` after a failed round-trip. Used only to tell a genuine
    /// hang from *our own* defect — see [`ui_thread_pumping`].
    pub last_error: u32,
}

/// Warn once, not every 5s, when the probe cannot ask the question.
///
/// `cfg(windows)` because its only reader is [`ui_thread_pumping`]'s Windows
/// arm; without the gate it is `dead_code` on every other platform.
#[cfg(windows)]
static UI_THREAD_PROBE_DEFECT_LOGGED: AtomicBool = AtomicBool::new(false);

/// Blocking native message-loop probe.
///
/// `SendMessageTimeoutW(hwnd, WM_NULL, …, SMTO_ABORTIFHUNG, timeout_ms, …)`.
/// `WM_NULL` is defined to be ignored by every window procedure, so the round
/// trip observes the loop without perturbing the application: it succeeds iff
/// the thread that owns `hwnd` reached `GetMessage`/`DispatchMessage` within
/// the timeout.
///
/// Deliberately a *blocking* call on the health monitor's own OS thread —
/// bounded by `timeout_ms` and by `SMTO_ABORTIFHUNG`, which returns
/// immediately when Windows has already flagged the window hung. Routing it
/// through the async runtime (as `window_probe` does, correctly, on the async
/// side) would make the detector share fate with the process it is measuring.
#[cfg(windows)]
fn probe_ui_thread_blocking(hwnd: isize, timeout_ms: u32) -> UiThreadSample {
    use windows_sys::Win32::Foundation::{GetLastError, HWND};
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        IsHungAppWindow, SendMessageTimeoutW, SMTO_ABORTIFHUNG, WM_NULL,
    };

    let hwnd = hwnd as HWND;
    let mut round_trip_result: usize = 0;

    // SAFETY: `hwnd` is the main window's handle, cached on the UI thread at
    // startup by `ui_thread_probe` (never fetched via the unbounded
    // `window.hwnd()` getter, which would park this thread during exactly the
    // hang it is detecting). `round_trip_result` is a live stack local for the
    // duration of the call. Both functions are read-only Win32 queries.
    unsafe {
        let lresult = SendMessageTimeoutW(
            hwnd,
            WM_NULL,
            0,
            0,
            SMTO_ABORTIFHUNG,
            timeout_ms,
            &mut round_trip_result as *mut usize,
        );
        let last_error = if lresult == 0 { GetLastError() } else { 0 };
        UiThreadSample {
            pumping: lresult != 0,
            os_reports_hung: Some(IsHungAppWindow(hwnd) != 0),
            last_error,
        }
    }
}

/// Sample the native message loop, or report UNKNOWN.
///
/// `None` means "could not ask" — no cached HWND yet (startup, server mode,
/// or a headless build) or a handle the OS rejects. UNKNOWN is **never** folded
/// into the wedge detector: manufacturing a hang out of our own defect is the
/// same failure `probe_livez_blocking` guards against when its client build
/// fails.
///
/// Only `ERROR_INVALID_WINDOW_HANDLE` is read as our defect, and only when
/// `IsHungAppWindow` disagrees. Everything else — including a `GetLastError`
/// of `0`, which is what an `SMTO_ABORTIFHUNG` abort can leave behind — counts
/// as a hang. The asymmetry is deliberate: under-reporting this failure means
/// nobody ever learns of it, and over-reporting is already fenced off by the
/// 3-consecutive-sample threshold.
#[cfg(windows)]
pub fn ui_thread_pumping() -> Option<UiThreadSample> {
    use windows_sys::Win32::Foundation::ERROR_INVALID_WINDOW_HANDLE;

    let hwnd = crate::ui_thread_probe::main_hwnd()?;
    let sample = probe_ui_thread_blocking(hwnd, UI_THREAD_PROBE_TIMEOUT_MS);

    if !sample.pumping
        && sample.last_error == ERROR_INVALID_WINDOW_HANDLE
        && !sample.os_reports_hung.unwrap_or(false)
    {
        if !UI_THREAD_PROBE_DEFECT_LOGGED.swap(true, Ordering::SeqCst) {
            warn!(
                hwnd,
                last_error = sample.last_error,
                "UI-thread probe: the cached main-window handle is no longer valid (a window \
                 recreate, most likely). Reporting UNKNOWN rather than a hang."
            );
        }
        return None;
    }

    Some(sample)
}

/// Non-Windows stub — **a deliberate no-op, not an oversight.**
///
/// There is no portable equivalent of `SendMessageTimeoutW`: the probe asks a
/// Win32 message loop a Win32 question. This matches the precedent already set
/// by the 2026-08-01 `ProcessFailed` detector in `webview_recovery`, which is
/// `#[cfg(windows)]` with a stub for the same reason.
///
/// **What other platforms fall back to, stated so nobody has to guess:** the
/// already-shipped, already-cross-platform heartbeat-staleness arm —
/// `ui_error::ui_dead_now` at `UI_DEAD_AFTER_MS` (90s), consumed by
/// `heartbeat.rs`, which calls `webview_recovery::trigger_ui_recovery` with
/// `RecoveryReason::HeartbeatStale`. On macOS/Linux that arm really does cover
/// this failure, because the webview's JS runs on the same blocked main
/// thread, so a blocked loop stops the HTTP pong as well. The Windows-specific
/// hole this probe fills is WebView2's out-of-process `fetch`, which keeps
/// ponging while the host thread is dead. So off Windows the detection is
/// **90s-latency, not absent**.
#[cfg(not(windows))]
pub fn ui_thread_pumping() -> Option<UiThreadSample> {
    None
}

/// Whether the window's commands are being answered, given the one that has been
/// running longest. The bound is the one of the window's own probe: before
/// commands had threads of their own, this command would have held the window,
/// and that probe would have reported it.
fn commands_answering(running: Option<&RunningCommand>) -> bool {
    running.is_none_or(|command| command.running_ms < u64::from(UI_THREAD_PROBE_TIMEOUT_MS))
}

/// One look at the command threads. It waits neither for them nor for the
/// window: the page is told on another thread.
fn look_at_commands(
    detector: &mut WedgeDetector,
    lanes: Option<&command_lane::CommandLanes>,
    at: Instant,
) {
    let Some(lanes) = lanes else {
        return detector.observe_unknown_at(at);
    };
    detector.observe_at(commands_answering(lanes.running().as_ref()), at);
    lanes.tell_if_held_up(false);
}

/// Which liveness rung an observation belongs to.
///
/// The rungs share **one** state machine on purpose. The noise-floor
/// argument is identical for all — [`WEDGE_FAILURE_THRESHOLD`] consecutive
/// samples, so a single dropped connection or a single long repaint cannot
/// escalate — and a second hand-rolled copy of it would be free to drift.
/// Only the side effects at the escalation edge differ.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
enum WedgeKind {
    /// `/livez` stopped answering: the async HTTP surface is starved
    /// (2026-08-07 incident). The Rust backend cannot serve.
    #[default]
    Backend,
    /// The native message loop stopped pumping (2026-08-19 incident). The
    /// window does not repaint and the X button does nothing, while `/livez`
    /// and `/health` keep answering `200`.
    UiThread,
    /// A command thread (`command_lane`) is held: what was typed or clicked
    /// after the running command waits for it. By itself that stops neither the
    /// window nor `/health`.
    Commands,
}

impl WedgeKind {
    /// Stable machine-readable token written into `wedge-incidents.log`.
    ///
    /// **Do not reword these.** The breadcrumb file is the thing someone greps
    /// after an unexplained outage, precisely because the logs that would have
    /// answered the 2026-08-19 incident were destroyed within a day —
    /// `runner-lifecycle.log` is truncated at every runner startup, so a
    /// restart erases the record of the wedge that provoked it.
    const fn breadcrumb_reason(self) -> &'static str {
        match self {
            Self::Backend => "backend_wedged",
            Self::UiThread => "ui_thread_wedged",
            Self::Commands => "command_thread_wedged",
        }
    }

    /// The token of the line that says it is over, and after how long.
    const fn recovered_reason(self) -> &'static str {
        match self {
            Self::Backend => "backend_recovered",
            Self::UiThread => "ui_thread_recovered",
            Self::Commands => "command_thread_recovered",
        }
    }
}

/// Escalation state machine for consecutive probe failures on one rung.
///
/// Pure and side-effect free apart from the escalation callbacks, so the
/// thresholds can be tested without a runtime, a socket, or a clock. The clock
/// the incident's elapsed time is measured against is THREADED IN
/// ([`WedgeDetector::step_at`]) rather than read inside, which is what keeps
/// that property true now that the elapsed time is real (Phase 3, below).
#[derive(Default)]
struct WedgeDetector {
    kind: WedgeKind,
    consecutive_failures: u32,
    escalated: bool,
    /// Monotonic instant of the FIRST failed probe of the current incident.
    ///
    /// **This field is Phase 3 (2026-08-30).** The reported "silent for Ns"
    /// figure used to be `consecutive_failures × SELF_PROBE_INTERVAL_SECS` —
    /// i.e. it ASSUMED every cycle took exactly the nominal 5s. Under the very
    /// load the watchdog exists to report on, that assumption is false: one
    /// probe can occupy up to `PROBE_HARD_DEADLINE_SECS` (20s) inside
    /// `LivezProber::probe`, on top of the loop's own sleep and whatever
    /// scheduling delay the sick box adds. The estimate therefore degrades in
    /// exactly the direction that hides the outage, and a ~68-minute UNDERCOUNT
    /// of the true onset was measured during the 2026-08-30 incident.
    ///
    /// Monotonic (`Instant`), not wall clock: an NTP step or a suspend/resume
    /// must not be able to move an incident's measured onset.
    ///
    /// Reset on recovery, so a second incident measures its own onset rather
    /// than inheriting the first one's.
    first_failure_at: Option<Instant>,
    /// Phase 4's capture rig.
    ///
    /// `Option` for ONE reason only: `WedgeDetector::default()` — which every
    /// unit test below uses — must stay free of threads and file IO. The
    /// production detector is built by [`WedgeDetector::with_diagnostics`] and
    /// carries a live rig from the moment the monitor starts; see that
    /// constructor for why it is not created lazily.
    diagnostics: Option<qontinui_runner_lib::wedge_diagnostics::WedgeDiagnostics>,
    /// Backend rung only: `/livez` has answered at least once in this process.
    ///
    /// Plan `2026-11-04-runner-wedge-detector-reads-a-boot-as-a-wedge-and-never-bound-is-silent`,
    /// D1. The monitor starts long before the listener binds, so a failure
    /// before the first answer is a boot that has not finished — not the
    /// starved-runtime wedge `backend_wedged` names, whose wording (every
    /// session affected, coord-mcp writes lost) is false when nothing has ever
    /// served. While this is false, failures go to the never-answered arm
    /// ([`WedgeDetector::step_before_first_answer`]) instead.
    answered_once: bool,
    /// The never-answered arm has reported. Latched for the life of the
    /// process: a boot that never binds gets ONE line, not one per period.
    never_answered_reported: bool,
    /// The never-answered arm's CURRENT verdict, published as
    /// [`NEVER_ANSWERED`]: past the grace, and the latest observation is a
    /// failure at or over the threshold. Not the one-shot report latch above.
    unanswered_past_grace: bool,
    /// The instant the never-answered grace is measured from. `None` means
    /// the process clock's epoch (`MONOTONIC_EPOCH`), which is production;
    /// tests inject one.
    process_start: Option<Instant>,
    /// Test-only stand-in for [`NEVER_ANSWERED_GRACE_START`]. `None` in
    /// production.
    grace_start: Option<Instant>,
}

/// What the caller should do about this observation.
///
/// The elapsed times are carried BY VALUE, captured at the moment the
/// observation was folded in. Nothing downstream re-derives them: the
/// breadcrumb writer, the diagnostics capture and the `error!` all sit on paths
/// that can themselves be delayed for minutes, and a figure recomputed there
/// would time the reporting rather than the outage.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum WedgeAction {
    /// Healthy, or not yet past the threshold.
    None,
    /// Cross the threshold for the first time in this incident.
    Escalate {
        consecutive_failures: u32,
        /// Real elapsed since the first failed probe of this incident.
        unresponsive_for: Duration,
    },
    /// Still wedged — periodic reminder.
    ReEscalate {
        consecutive_failures: u32,
        unresponsive_for: Duration,
    },
    /// Recovered after having escalated.
    Recovered {
        was_failing_for: u32,
        /// Real elapsed from the first failed probe to the recovery.
        unresponsive_for: Duration,
    },
    /// The probe went UNKNOWN while this rung was latched, so the latch is
    /// released for want of evidence — **not** because recovery was observed.
    ///
    /// Without this the latch is a one-way door: `observe()` is only reached
    /// with a real sample, so a rung that escalates and then loses its probe
    /// (a destroyed window, a handle the OS rejects) can never see the
    /// `Recovered` arm again. `derived_status` would stay pinned `errored` and
    /// `close-request` would answer 503 for the rest of the process's life,
    /// including long after the loop came back.
    LatchReleasedUnknown {
        was_failing_for: u32,
        /// Real elapsed from the first failed probe to the latch release.
        unresponsive_for: Duration,
    },
    /// Backend rung: `/livez` has not answered ONCE since process start, the
    /// boot grace has elapsed and the failure threshold is met. Fires at most
    /// once per process.
    NeverAnswered {
        consecutive_failures: u32,
        /// Real elapsed since the first failed probe.
        unresponsive_for: Duration,
        /// Real elapsed since process start — what the report states.
        since_process_start: Duration,
    },
    /// Backend rung: the boot grace has elapsed with no `/livez` answer, but the
    /// probe could not be ASKED (UNKNOWN) — so the failure threshold may never
    /// be met. Reports the absence of an answer without claiming failures.
    /// Shares the never-answered latch: at most one of the two fires.
    NeverAnsweredProbeUnknown {
        consecutive_failures: u32,
        unresponsive_for: Duration,
        since_process_start: Duration,
    },
    /// Backend rung: `/livez` answered for the first time in this process.
    FirstAnswer {
        since_process_start: Duration,
        /// The never-answered arm had already reported before this answer.
        after_never_answered: bool,
    },
}

/// What the person is told about the window at one step of its detector.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FreezeNotice {
    Froze(Duration),
    StillFrozen(Duration),
    Over(Duration),
}

impl WedgeAction {
    /// The window rung only: of a busy command the page tells by itself, and a
    /// silent HTTP surface is nothing the person at the window can see. Two
    /// notifications per freeze, however long it lasts.
    fn notice(self, kind: WedgeKind) -> Option<FreezeNotice> {
        if kind != WedgeKind::UiThread {
            return None;
        }
        match self {
            Self::Escalate {
                unresponsive_for, ..
            } => Some(FreezeNotice::Froze(unresponsive_for)),
            Self::ReEscalate {
                consecutive_failures: FIRST_REESCALATION,
                unresponsive_for,
            } => Some(FreezeNotice::StillFrozen(unresponsive_for)),
            Self::Recovered {
                unresponsive_for, ..
            } => Some(FreezeNotice::Over(unresponsive_for)),
            Self::ReEscalate { .. }
            | Self::LatchReleasedUnknown { .. }
            | Self::NeverAnswered { .. }
            | Self::NeverAnsweredProbeUnknown { .. }
            | Self::FirstAnswer { .. }
            | Self::None => None,
        }
    }

    /// The line `wedge-incidents.log` gets: its token and its text. None for a
    /// released latch, because nothing was observed, and for a first answer,
    /// which ends no incident. The never-answered reports write their own line
    /// ([`WedgeDetector::report_never_answered`]): it names how far the boot got.
    fn incident(self, kind: WedgeKind) -> Option<(&'static str, String)> {
        match self {
            Self::Escalate {
                unresponsive_for, ..
            }
            | Self::ReEscalate {
                unresponsive_for, ..
            } => Some((
                kind.breadcrumb_reason(),
                wedge_detail(kind, unresponsive_for.as_secs()),
            )),
            Self::Recovered {
                unresponsive_for, ..
            } => Some((
                kind.recovered_reason(),
                format!(
                    "answering again after {}s (measured from the first failed probe)",
                    unresponsive_for.as_secs()
                ),
            )),
            Self::LatchReleasedUnknown { .. }
            | Self::NeverAnswered { .. }
            | Self::NeverAnsweredProbeUnknown { .. }
            | Self::FirstAnswer { .. }
            | Self::None => None,
        }
    }
}

impl WedgeDetector {
    /// A detector for one rung. `Default` is the backend rung, which is what
    /// the pre-existing call sites and tests mean.
    fn new(kind: WedgeKind) -> Self {
        Self {
            kind,
            ..Self::default()
        }
    }

    /// Test-only: a backend detector that has already seen `/livez` answer —
    /// the state every test of the ordinary `backend_wedged` arm describes.
    /// `answered_after_a_real_first_success_matches_a_stepped_one` pins that
    /// this is the state a real first success leaves behind.
    #[cfg(test)]
    fn answered() -> Self {
        Self {
            answered_once: true,
            ..Self::default()
        }
    }

    /// Fold one probe result into the state machine and return the action.
    ///
    /// `now` is the instant the observation describes. The probe loop passes
    /// the instant the probe STARTED, not the instant it returned: a probe can
    /// occupy the full 20s hard deadline, and attributing an incident's onset
    /// to the end of the probe that discovered it discards up to that whole
    /// window on every incident.
    fn step_at(&mut self, alive: bool, now: Instant) -> WedgeAction {
        if self.kind == WedgeKind::Backend && !self.answered_once {
            return self.step_before_first_answer(alive, now);
        }
        if alive {
            let was = self.consecutive_failures;
            let had_escalated = self.escalated;
            let unresponsive_for = self.elapsed_since_first_failure(now);
            self.consecutive_failures = 0;
            self.escalated = false;
            // Reset the onset, or a later incident would report the first
            // one's start.
            self.first_failure_at = None;
            return if had_escalated {
                WedgeAction::Recovered {
                    was_failing_for: was,
                    unresponsive_for,
                }
            } else {
                WedgeAction::None
            };
        }

        // Captured at the FIRST failure and never moved for the life of the
        // incident.
        if self.first_failure_at.is_none() {
            self.first_failure_at = Some(now);
        }
        let unresponsive_for = self.elapsed_since_first_failure(now);

        self.consecutive_failures = self.consecutive_failures.saturating_add(1);
        let n = self.consecutive_failures;

        if n == WEDGE_FAILURE_THRESHOLD {
            self.escalated = true;
            WedgeAction::Escalate {
                consecutive_failures: n,
                unresponsive_for,
            }
        } else if self.escalated
            && n > WEDGE_FAILURE_THRESHOLD
            && (n - WEDGE_FAILURE_THRESHOLD).is_multiple_of(WEDGE_REESCALATION_EVERY)
        {
            WedgeAction::ReEscalate {
                consecutive_failures: n,
                unresponsive_for,
            }
        } else {
            WedgeAction::None
        }
    }

    /// The never-answered arm: the backend rung before `/livez` has EVER
    /// answered (D1).
    ///
    /// No escalation until BOTH the boot grace ([`NEVER_ANSWERED_GRACE`],
    /// see [`Self::never_answered_grace_elapsed`]) has elapsed AND the ordinary
    /// failure threshold is met — the grace answers "is this still a normal
    /// boot?", the threshold keeps the same noise floor as every other rung. Then exactly
    /// one [`WedgeAction::NeverAnswered`], latched for the life of the process.
    /// The first success ends the arm for good: from then on this rung is the
    /// ordinary `backend_wedged` detector, unchanged.
    fn step_before_first_answer(&mut self, alive: bool, now: Instant) -> WedgeAction {
        let since_process_start = self.since_process_start(now);
        if alive {
            self.answered_once = true;
            self.unanswered_past_grace = false;
            self.consecutive_failures = 0;
            self.escalated = false;
            self.first_failure_at = None;
            return WedgeAction::FirstAnswer {
                since_process_start,
                after_never_answered: self.never_answered_reported,
            };
        }

        if self.first_failure_at.is_none() {
            self.first_failure_at = Some(now);
        }
        self.consecutive_failures = self.consecutive_failures.saturating_add(1);

        self.unanswered_past_grace = self.consecutive_failures >= WEDGE_FAILURE_THRESHOLD
            && self.never_answered_grace_elapsed(now);
        if self.unanswered_past_grace && !self.never_answered_reported {
            self.never_answered_reported = true;
            WedgeAction::NeverAnswered {
                consecutive_failures: self.consecutive_failures,
                unresponsive_for: self.elapsed_since_first_failure(now),
                since_process_start,
            }
        } else {
            WedgeAction::None
        }
    }

    /// Real elapsed since process start, saturating like
    /// [`Self::elapsed_since_first_failure`].
    fn since_process_start(&self, now: Instant) -> Duration {
        now.saturating_duration_since(self.process_start.unwrap_or(*MONOTONIC_EPOCH))
    }

    /// Whether the boot has had its whole [`NEVER_ANSWERED_GRACE`], measured
    /// from process start or, for an upgrade successor, from the end of its
    /// wait for the predecessor ([`restart_never_answered_grace`]).
    fn never_answered_grace_elapsed(&self, now: Instant) -> bool {
        let restarted = self
            .grace_start
            .or_else(|| NEVER_ANSWERED_GRACE_START.get().copied());
        let elapsed = match restarted {
            Some(start) => now.saturating_duration_since(start),
            None => self.since_process_start(now),
        };
        elapsed >= NEVER_ANSWERED_GRACE
    }

    /// Thin production wrapper: `step_at` against the real monotonic clock.
    fn step(&mut self, alive: bool) -> WedgeAction {
        self.step_at(alive, Instant::now())
    }

    /// Real elapsed since this incident's first failed probe.
    ///
    /// `saturating_duration_since` rather than subtraction: `Instant` arithmetic
    /// panics on a reversed pair, and an injected or coarse clock must degrade
    /// to zero, never take down the detector.
    fn elapsed_since_first_failure(&self, now: Instant) -> Duration {
        self.first_failure_at
            .map(|t| now.saturating_duration_since(t))
            .unwrap_or_default()
    }

    /// Publish everything the watchdog reads, using non-blocking stores only.
    ///
    /// Called before any reporting side effect, so the watchdog can name
    /// `backend-wedged` even if the very next line parks this thread forever.
    fn publish(&self) {
        let wedged = self.consecutive_failures >= WEDGE_FAILURE_THRESHOLD;
        match self.kind {
            WedgeKind::Backend => {
                // Never before the first `/livez` answer: a boot that has not
                // bound is not a wedge, and this flag is what the
                // runtime-independent watchdog turns into its own
                // `WATCHDOG backend-wedged` line. The never-answered arm
                // reports that case itself, once, under its own name.
                BACKEND_WEDGED.store(wedged && self.answered_once, Ordering::SeqCst);
                NEVER_ANSWERED.store(self.unanswered_past_grace, Ordering::SeqCst);
                // Only the backend rung publishes the watchdog's view of the
                // probe loop. Both rungs ride ONE thread, so a second stamp
                // per tick would not add liveness — it would only make a
                // stalled backend detector look alive.
                MONITOR_CONSECUTIVE_FAILURES.store(self.consecutive_failures, Ordering::SeqCst);
                MONITOR_HEARTBEAT_MS.store(monotonic_now_ms(), Ordering::SeqCst);
            }
            WedgeKind::UiThread => UI_THREAD_WEDGED.store(wedged, Ordering::SeqCst),
            WedgeKind::Commands => COMMAND_THREAD_WEDGED.store(wedged, Ordering::SeqCst),
        }
    }

    /// Fold in an UNKNOWN observation — "the probe could not ask".
    ///
    /// UNKNOWN is NOT a failure (it must never accumulate toward an
    /// escalation) and it is NOT a success (nothing was observed, so it must
    /// not be reported as recovery). What it must do is release a latch it can
    /// no longer justify: see [`WedgeAction::LatchReleasedUnknown`].
    ///
    /// Takes an explicit clock for the same reason [`Self::step_at`] does: the
    /// released latch reports how long the rung was actually failing for, and
    /// that figure must be measured, not estimated.
    fn step_unknown_at(&mut self, now: Instant) -> WedgeAction {
        // Before the first `/livez` answer an UNKNOWN is not the answer that
        // ends the never-answered arm, and it must not reset the failures the
        // arm is counting either — a prober that can ask only intermittently
        // would otherwise postpone `never_bound` forever. Nothing is latched
        // in this arm, so there is nothing to release.
        if self.kind == WedgeKind::Backend && !self.answered_once {
            // An UNKNOWN never justifies withholding the systemd keepalive.
            self.unanswered_past_grace = false;

            // It does earn one report when it is all the arm will ever see: a dead prober
            // makes every tick UNKNOWN, the failure threshold is never met, and
            // a never-binding runner would otherwise be reported by nothing.
            // Once the grace has elapsed with no answer, report THAT — the
            // absence of evidence, under its own token — once.
            let since_process_start = self.since_process_start(now);
            if !self.never_answered_reported && self.never_answered_grace_elapsed(now) {
                self.never_answered_reported = true;
                // The failed ticks already met the threshold: the probe WAS
                // asked and was refused, so this boot is `never_bound` /
                // `bound_never_answered`. One transient UNKNOWN landing first
                // after the grace must not relabel it as "could not be asked".
                if self.consecutive_failures >= WEDGE_FAILURE_THRESHOLD {
                    return WedgeAction::NeverAnswered {
                        consecutive_failures: self.consecutive_failures,
                        unresponsive_for: self.elapsed_since_first_failure(now),
                        since_process_start,
                    };
                }
                return WedgeAction::NeverAnsweredProbeUnknown {
                    consecutive_failures: self.consecutive_failures,
                    unresponsive_for: self.elapsed_since_first_failure(now),
                    since_process_start,
                };
            }
            return WedgeAction::None;
        }
        let was = self.consecutive_failures;
        let unresponsive_for = self.elapsed_since_first_failure(now);
        self.consecutive_failures = 0;
        // Reset the onset here too — the same reasoning as `step_at`'s
        // recovery arm: a later incident on this rung must measure its own
        // start, not inherit the one the latch just released.
        self.first_failure_at = None;
        if !self.escalated {
            return WedgeAction::None;
        }
        self.escalated = false;
        WedgeAction::LatchReleasedUnknown {
            was_failing_for: was,
            unresponsive_for,
        }
    }

    /// Thin production wrapper: `step_unknown_at` against the real monotonic
    /// clock.
    fn step_unknown(&mut self) -> WedgeAction {
        self.step_unknown_at(Instant::now())
    }

    /// Fold in an observation, **publish the watchdog-visible state**, and
    /// only then perform the escalation side effects.
    ///
    /// The ordering is the Item 4 fix and it is load-bearing. Iteration 14
    /// stored `BACKEND_WEDGED` inside the escalation arm and left
    /// `MONITOR_CONSECUTIVE_FAILURES` / `MONITOR_HEARTBEAT_MS` to the caller,
    /// *after* this function returned — i.e. after `error!` had already handed
    /// the record to the tracing subscriber. One blocked writer and the thread
    /// stops here having published nothing, which is why an 11-minute outage
    /// showed `consecutive /livez failures 0` and never named `backend-wedged`.
    ///
    /// Atomics are stores to plain memory: they cannot block, so they go
    /// first. Then the on-disk breadcrumb. Tracing last, because it is the
    /// only step that shares fate with the subsystem being reported.
    fn observe(&mut self, alive: bool) {
        self.observe_at(alive, Instant::now());
    }

    /// [`WedgeDetector::observe`] against an explicit clock. The seam the probe
    /// loop uses to attribute an observation to the moment its probe STARTED.
    fn observe_at(&mut self, alive: bool, now: Instant) {
        let action = self.step_at(alive, now);
        self.dispatch(action);
    }

    /// Fold in an UNKNOWN observation and perform its side effects.
    fn observe_unknown(&mut self) {
        self.observe_unknown_at(Instant::now());
    }

    /// [`WedgeDetector::observe_unknown`] against an explicit clock.
    fn observe_unknown_at(&mut self, now: Instant) {
        let action = self.step_unknown_at(now);
        self.dispatch(action);
    }

    /// Fold in one `/livez` probe's verdict.
    fn observe_livez(&mut self, observation: LivezObservation, now: Instant) {
        match observation {
            LivezObservation::Answered => self.observe_at(true, now),
            LivezObservation::Failed => self.observe_at(false, now),
            LivezObservation::Unknown => self.observe_unknown_at(now),
        }
    }

    /// The side effects for one [`WedgeAction`].
    ///
    /// **Publishes the watchdog-visible state first**, for every action and
    /// both entry points. Atomics are stores to plain memory: they cannot
    /// block, so they go first. Then the on-disk breadcrumb, then the
    /// structured diagnostics census, then tracing last — tracing is the only
    /// step that shares fate with the subsystem being reported, which is
    /// precisely why an 11-minute outage showed `consecutive /livez failures 0`
    /// and never named `backend-wedged`: the publish sat behind an `error!`
    /// whose subscriber was parked.
    fn dispatch(&mut self, action: WedgeAction) {
        self.publish();
        // Breadcrumb FIRST, log second. `error!` goes through the
        // tracing subscriber — a writer, a bounded channel, a file
        // mutex — none of which is guaranteed to be schedulable in the
        // condition we are reporting. The durable record must not sit
        // behind it.
        if let Some((reason, detail)) = action.incident(self.kind) {
            append_wedge_incident(reason, &detail);
        }
        match action {
            WedgeAction::None => {}
            WedgeAction::Escalate {
                consecutive_failures,
                unresponsive_for,
            }
            | WedgeAction::ReEscalate {
                consecutive_failures,
                unresponsive_for,
            } => {
                // The MEASURED elapsed since the first failed probe, carried in
                // from `step_at`. Never `consecutive_failures × 5s`, and never
                // recomputed here — this function sits behind an unbounded
                // `error!`, so a figure derived at this point would time the
                // reporting rather than the outage.
                let secs = unresponsive_for.as_secs();
                // Then the structured census (Phase 4). Also ahead of `error!`,
                // and bounded per step so the detector's own thread keeps
                // ticking. Runs on THIS thread — the dedicated OS thread the
                // detector already owns — never a tokio task. Both rungs share
                // the one capture rig: it captures process/thread state, which
                // is not specific to which rung noticed the wedge.
                self.capture_diagnostics(
                    if consecutive_failures == WEDGE_FAILURE_THRESHOLD {
                        "escalate"
                    } else {
                        "re-escalate"
                    },
                    consecutive_failures,
                    unresponsive_for,
                );
                match self.kind {
                    WedgeKind::Backend => {
                        error!(
                            consecutive_failures,
                            unresponsive_for_secs = secs,
                            "BACKEND WEDGED: /livez has not answered for {secs}s. The HTTP \
                             surface is not serving — every agent session on this box is \
                             affected, and coord-mcp writes issued through this runner are \
                             being LOST. Not restarting: a process restart destroys in-flight \
                             sessions and is an explicit non-goal.",
                        );
                    }
                    WedgeKind::UiThread => {
                        error!(
                            consecutive_failures,
                            unresponsive_for_secs = secs,
                            "UI THREAD WEDGED: the native message loop has not answered a \
                             WM_NULL round-trip for {secs}s. The window will not repaint and \
                             the X button does nothing, while /livez and /health keep \
                             answering 200 — this probe is the ONLY detector for that state. \
                             Not restarting: a process restart destroys in-flight sessions \
                             and is an explicit non-goal.",
                        );
                    }
                    WedgeKind::Commands => {
                        error!(
                            consecutive_failures,
                            unresponsive_for_secs = secs,
                            commands = ?command_lane::started().map(|lanes| lanes.report()),
                            "COMMAND THREAD WEDGED: one command, or several in a row, have \
                             kept a command thread busy for {secs}s. The sessions keep \
                             running, but what is typed or clicked waits."
                        );
                    }
                }
            }
            WedgeAction::Recovered {
                was_failing_for,
                unresponsive_for,
            } => {
                let secs = unresponsive_for.as_secs();
                match self.kind {
                    WedgeKind::Backend => {
                        BACKEND_WEDGED.store(false, Ordering::SeqCst);
                        warn!(
                            was_failing_for_secs = secs,
                            "Backend recovered: /livez is answering again after {secs}s of \
                             silence"
                        );
                    }
                    WedgeKind::UiThread => {
                        UI_THREAD_WEDGED.store(false, Ordering::SeqCst);
                        warn!(
                            was_failing_for_secs = secs,
                            "UI thread recovered: the native message loop is pumping again \
                             after {secs}s"
                        );
                    }
                    WedgeKind::Commands => {
                        COMMAND_THREAD_WEDGED.store(false, Ordering::SeqCst);
                        warn!(
                            was_failing_for_secs = secs,
                            "Command thread recovered: commands are answered again after {secs}s"
                        );
                    }
                }
            }
            WedgeAction::LatchReleasedUnknown {
                was_failing_for,
                unresponsive_for,
            } => {
                let secs = unresponsive_for.as_secs();
                match self.kind {
                    WedgeKind::Backend => BACKEND_WEDGED.store(false, Ordering::SeqCst),
                    WedgeKind::UiThread => UI_THREAD_WEDGED.store(false, Ordering::SeqCst),
                    WedgeKind::Commands => COMMAND_THREAD_WEDGED.store(false, Ordering::SeqCst),
                }
                // Deliberately NOT phrased as a recovery, and deliberately no
                // breadcrumb: nothing was observed. The latch is released
                // because the evidence for it expired, which is a different
                // fact from "the loop is pumping again".
                warn!(
                    was_failing_for_secs = secs,
                    kind = ?self.kind,
                    "Wedge latch released after {secs}s of failures: the probe can no longer \
                     be asked (UNKNOWN). NOT an observed recovery — the surfaces that read \
                     the latch now report UNKNOWN instead of a wedge nobody is still watching."
                );
            }
            WedgeAction::NeverAnswered {
                consecutive_failures,
                unresponsive_for,
                since_process_start,
            } => self.report_never_answered(
                false,
                consecutive_failures,
                unresponsive_for,
                since_process_start,
            ),
            WedgeAction::NeverAnsweredProbeUnknown {
                consecutive_failures,
                unresponsive_for,
                since_process_start,
            } => self.report_never_answered(
                true,
                consecutive_failures,
                unresponsive_for,
                since_process_start,
            ),
            WedgeAction::FirstAnswer {
                since_process_start,
                after_never_answered,
            } => {
                let ms = since_process_start.as_millis() as u64;
                if after_never_answered {
                    warn!(
                        since_process_start_ms = ms,
                        "First /livez answer {ms} ms after process start — AFTER the \
                         never-answered report; the boot was slow, not stuck for good"
                    );
                    // Phase 4 (D5): close the never-answered dialog here, so it
                    // never outlives the condition it reports.
                } else {
                    info!(
                        since_process_start_ms = ms,
                        "First /livez answer {ms} ms after process start"
                    );
                }
            }
        }
        // Tell the person, and attempt no recovery: every rung of
        // `webview_recovery`'s ladder dispatches through the loop that is
        // wedged. No `AppHandle` means no Tauri runtime (still starting, or a
        // unit-test context); the breadcrumb is on disk either way.
        let notice = action.notice(self.kind);
        if let (Some(notice), Some(app)) = (notice, crate::tauri_app_handle::current()) {
            match notice {
                FreezeNotice::Froze(so_far) => window_freeze_notice::froze(&app, so_far),
                FreezeNotice::StillFrozen(so_far) => {
                    window_freeze_notice::still_frozen(&app, so_far);
                }
                FreezeNotice::Over(after) => window_freeze_notice::over(&app, after),
            }
        }
    }

    /// The side effects shared by both never-answered reports.
    fn report_never_answered(
        &mut self,
        probe_unknown: bool,
        consecutive_failures: u32,
        unresponsive_for: Duration,
        since_process_start: Duration,
    ) {
        // Read the two facts the report names at the moment of the
        // report: they are process-globals the boot writes, not
        // detector state. STAGE FIRST: `mcp_api` records the port and
        // only then stamps `ApiListenerBound` (a SeqCst RMW, ordered
        // after the port store), so a stage read that sees
        // `ApiListenerBound` guarantees the port read after it sees the
        // port — the report can never say `never_bound` at stage
        // `api_listener_bound`. The converse (port seen, stamp not yet)
        // reads `bound_never_answered` at `api_bind_loop`, which is
        // true.
        let boot_stage = crate::boot_stage::furthest();
        let report = NeverAnsweredReport {
            probe_unknown,
            bound_port: crate::mcp::types::recorded_bound_port(),
            boot_stage,
            since_process_start_secs: since_process_start.as_secs(),
            consecutive_failures,
        };
        // Same order as every other escalation: durable breadcrumb,
        // then the census, then tracing last.
        append_wedge_incident(report.reason(), &report.detail());
        self.capture_diagnostics("never-answered", consecutive_failures, unresponsive_for);
        error!(
            reason = report.reason(),
            boot_stage = report.boot_stage.as_str(),
            since_process_start_secs = report.since_process_start_secs,
            consecutive_failures,
            "RUNNER API NEVER ANSWERED: {}",
            report.detail()
        );
        surface_never_answered(&report);
    }

    /// Capture one structured diagnostic record (Phase 4).
    ///
    /// The rig is normally already present — [`WedgeDetector::with_diagnostics`]
    /// builds it at monitor start. The `get_or_insert_with` here is the fallback
    /// for a detector built by `default()` (the unit tests, which never reach
    /// this path) and NOT the intended production route: see that constructor.
    ///
    /// Best-effort and silent by contract, like every other reporting step on
    /// this path.
    fn capture_diagnostics(
        &mut self,
        event: &'static str,
        consecutive_failures: u32,
        unresponsive_for: Duration,
    ) {
        let kind = self.kind;
        let rig = self.diagnostics.get_or_insert_with(|| {
            qontinui_runner_lib::wedge_diagnostics::WedgeDiagnostics::new(
                crate::paths::get_dev_logs_dir(),
                kind.breadcrumb_reason(),
            )
        });
        rig.capture_and_append(event, consecutive_failures, unresponsive_for);
    }

    /// The PRODUCTION constructor: build the Phase-4 rig now, at monitor start.
    ///
    /// **Why eagerly, at the cost of one idle thread for the life of the
    /// process.** The rig owns a `BoundedCapturer`, whose constructor spawns the
    /// single `wedge-capture` worker thread. Building it on the first escalation
    /// means building it *during* the incident — and the incident this whole
    /// module exists for is thread exhaustion. If `std::thread::Builder::spawn`
    /// fails there, `BoundedCapturer` records `alive = false`, never retries, and
    /// every capture for the rest of the process's life returns
    /// `"capture_thread_unavailable"`. The diagnostic would be permanently
    /// disabled by exactly the condition it was written to diagnose, and the
    /// resulting record would be indistinguishable from a healthy-but-empty one.
    ///
    /// Constructing it at start — when threads are plentiful and the dev-logs
    /// path resolves without contention — makes the rig's existence a property of
    /// startup rather than of the sick machine's ability to allocate a thread.
    ///
    /// `default()` is deliberately left alone: it must keep spawning no thread
    /// and touching no file, because that is what lets every test in this module
    /// drive the state machine without side effects.
    ///
    /// Takes `kind` because BOTH rungs are now built this way: the capture
    /// rig captures process/thread state, which is not specific to which rung
    /// noticed the wedge, so the UI-thread rung gets the same eager-build
    /// guarantee as the backend rung.
    fn with_diagnostics(kind: WedgeKind) -> Self {
        Self {
            kind,
            diagnostics: Some(
                qontinui_runner_lib::wedge_diagnostics::WedgeDiagnostics::new(
                    crate::paths::get_dev_logs_dir(),
                    kind.breadcrumb_reason(),
                ),
            ),
            ..Self::default()
        }
    }
}

/// The never-answered arm's one report: what is known when `/livez` has not
/// answered once since process start.
///
/// Its wording states only that — the listener has not bound, or bound and not
/// answered, how long after process start, and how far the boot got. It never
/// says a session is affected or a write was lost: nobody has measured either.
/// (Sessions can exist by then: `.setup` adopts panes that outlived the previous
/// runner before the API server is spawned.) Nor does it say the boot is still
/// waiting: a bind that failed is not retried.
#[derive(Debug, Clone, PartialEq, Eq)]
struct NeverAnsweredReport {
    /// The probe could not be ASKED for the whole grace (dead prober, no HTTP
    /// client), so this reports an absence of evidence, not counted failures.
    probe_unknown: bool,
    /// The port the listener bound, `None` when it never bound.
    bound_port: Option<u16>,
    /// The furthest boot stage reached (`boot_stage`).
    boot_stage: crate::boot_stage::BootStage,
    since_process_start_secs: u64,
    consecutive_failures: u32,
}

impl NeverAnsweredReport {
    /// Stable, greppable `wedge-incidents.log` token. **Do not reword.**
    ///
    /// `never_bound`: nothing is listening — the boot stopped (or is still
    /// going) before the bind. `bound_never_answered`: this process holds its
    /// listener, but not one `/livez` has been served. The boot stage says which
    /// half to suspect: before `api_listener_bound` the routes are not installed
    /// yet (an inherited listener is held from early boot and answers
    /// `503 RUNNER_BOOTING` until they are), so it is the boot; at
    /// `api_listener_bound` it is the runtime that serves them.
    ///
    /// `never_answered_probe_unknown`: the self-probe could not be asked at all,
    /// so neither of the other two can be claimed — only that nothing has
    /// answered.
    fn reason(&self) -> &'static str {
        match (self.probe_unknown, self.bound_port) {
            (true, _) => "never_answered_probe_unknown",
            (false, None) => "never_bound",
            (false, Some(_)) => "bound_never_answered",
        }
    }

    /// The prose after the token.
    fn detail(&self) -> String {
        let secs = self.since_process_start_secs;
        let grace = NEVER_ANSWERED_GRACE.as_secs();
        let n = self.consecutive_failures;
        let stage = self.boot_stage;
        if self.probe_unknown {
            let bind = match self.bound_port {
                Some(port) => format!("the listener bound port {port}"),
                None => "the listener has not bound".to_string(),
            };
            return format!(
                "no /livez answer {secs}s after process start (grace {grace}s), and the \
                 self-probe could not be asked (prober thread or HTTP client unavailable; \
                 {n} consecutive /livez failures seen); {bind}; furthest boot stage \
                 reached: {stage}."
            );
        }
        match self.bound_port {
            None => format!(
                "runner API listener has not bound {secs}s after process start (grace \
                 {grace}s, {n} consecutive /livez failures); furthest boot stage reached: \
                 {stage}."
            ),
            Some(port) => {
                let routes = if stage < crate::boot_stage::BootStage::ApiListenerBound {
                    " (the boot has not installed the API routes yet)"
                } else {
                    ""
                };
                format!(
                    "runner API listener bound port {port} but /livez has not answered once, \
                     {secs}s after process start (grace {grace}s, {n} consecutive /livez \
                     failures); furthest boot stage reached: {stage}{routes}."
                )
            }
        }
    }
}

/// THE hook point for showing a never-answered boot to the USER.
///
/// Phase 4 of plan
/// `2026-11-04-runner-wedge-detector-reads-a-boot-as-a-wedge-and-never-bound-is-silent`
/// (D5) fills this in: the `NotificationOnly` toast through
/// `webview_recovery::surface_incident_to_user` when an `AppHandle` exists, a
/// native `MessageBoxW` on its own OS thread when one does not, gated off in
/// server mode, latched once per process, and closed on the first `/livez`
/// answer (the `FirstAnswer { after_never_answered: true }` arm of
/// `WedgeDetector::dispatch`). Until then the report reaches
/// `wedge-incidents.log` and the runner log only — a user has no supervisor to
/// read either, which is the gap Phase 4 closes.
///
/// Called exactly once per process, from the detector's own OS thread, after
/// the breadcrumb is on disk.
fn surface_never_answered(_report: &NeverAnsweredReport) {}

/// The text of a wedge's durable on-disk record.
///
/// **This is the load-bearing half of the escalation, not the log line.** The
/// monitor already logged a thread-leak warning every 60s for days before
/// 2026-08-11 and nobody saw it; a WARN in a 12,000-line/hour file is not a
/// signal. This breadcrumb survives the process, sits in a file whose only
/// content is incidents, and is the first thing to read after an unexplained
/// outage.
fn wedge_detail(kind: WedgeKind, unresponsive_for_secs: u64) -> String {
    // "measured from the first failed probe" is not decoration. Until Phase 3
    // this figure was `consecutive_failures × 5s` — a nominal estimate that
    // undercounted the real onset by ~68 minutes during the 2026-08-30
    // incident — and every historical line in this file carries that estimate.
    // The wording is what tells a reader which of the two they are looking at.
    match kind {
        WedgeKind::Backend => format!(
            "runner backend wedged — /livez silent for {unresponsive_for_secs}s (measured \
             from the first failed probe)"
        ),
        WedgeKind::UiThread => format!(
            "native UI thread wedged — no WM_NULL round-trip for {unresponsive_for_secs}s \
             (the HTTP surface, including /livez, was still answering; measured from the \
             first failed probe)"
        ),
        WedgeKind::Commands => {
            let running = command_lane::started().and_then(|lanes| lanes.running());
            format!(
                "command thread wedged — busy for {unresponsive_for_secs}s (measured from the \
                 first failed probe), and the commands behind wait; running now: {}",
                running.map_or_else(
                    || "nothing".to_string(),
                    |r| format!("{} for {} ms", r.command, r.running_ms)
                )
            )
        }
    }
}

/// Append one line to `wedge-incidents.log`.
///
/// **The single writer for that file — with one deliberate exception.** Every
/// rung with an incident worth surviving the process goes through here: the
/// backend and UI-thread wedge detectors in this module, `webview_recovery`'s
/// latched-recovery report (`recovery_wedged`), and `coord_outside_observer`'s
/// four coord-liveness classes (`coord_unreachable`, `coord_worker_dead`,
/// `coord_no_leader`, `coord_liveness_unknown` — plan
/// `2026-09-12-merge-train-alerts-page-a-reader-and-act-on-nothing`
/// Phase 3b).
///
/// Two writers bypass this function. `append_watchdog_incident` (the
/// runtime-independent watchdog) writes its own `WATCHDOG` lines; and
/// `qontinui_runner_lib::alloc_breadcrumb` writes through a handle it opened at
/// startup — tokens
/// `alloc_failure`, `commit_exhaustion`, `commit_exhaustion_suspected`,
/// `resource_exhaustion`, `resource_exhaustion_suspected`, and each episode
/// token's `_closed` twin (`commit_exhaustion_closed`, …). It cannot come
/// through here: its `alloc_failure` line is written from inside a failing
/// allocator, and this function allocates (`format!`, `chrono`). EVERY writer
/// keeps the `<RFC 3339> <TOKEN> … (pid N)` shape — the timestamp first and
/// the pid LAST — because the next boot's crash harvest
/// (`crash_observability::find_prior_exhaustion`) attributes lines to a run by
/// that trailing pid; a line without it cannot be attributed to any run. Plan
/// `2026-09-23-resource-guard-floors-are-constants-and-the-runners-own-git-spawns-are-ungated`
/// Phase 0. A second incident file would be one more observability
/// channel nobody greps — and this one is already the first thing to read after
/// an unexplained outage, because `runner-lifecycle.log` is truncated at every
/// startup.
///
/// Note the two FAMILIES that now share the file, because the distinction
/// decides what a reader does next: the wedge reasons are about THIS RUNNER
/// (it is sick, and the line explains why it stopped answering), while the
/// `coord_*` reasons are about COORD (this runner is healthy and is reporting
/// what it can see of a fleet service it has no lever on) — except
/// `coord_liveness_unknown`, which is about NEITHER: it is this runner saying
/// it has no view of coord at all, which is not a verdict on coord's health
/// and must not be read as one.
///
/// `reason` is the stable, greppable token (`backend_wedged`,
/// `ui_thread_wedged`, `command_thread_wedged`, the `_recovered` of each,
/// `never_bound`, `bound_never_answered`, `never_answered_probe_unknown`,
/// `recovery_wedged`, `coord_unreachable`,
/// `coord_worker_dead`, `coord_no_leader`, `coord_liveness_unknown`; plus,
/// through `alloc_breadcrumb`'s own handle, the exhaustion tokens listed
/// above);
/// `detail` is the prose after it.
///
/// Best-effort by contract: the process is already sick, so a failure to write
/// must never make it worse.
pub(crate) fn append_wedge_incident(reason: &str, detail: &str) {
    let path = wedge_incidents_path(&crate::paths::get_dev_logs_dir());
    let line = format!(
        "{} {} {} (pid {})\n",
        chrono::Utc::now().to_rfc3339(),
        reason,
        detail,
        std::process::id()
    );
    use std::io::Write;
    if let Ok(mut f) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&path)
    {
        let _ = f.write_all(line.as_bytes());
    }
}

// ── Runtime-independent wedge watchdog (Item 4) ──────────────────────────────
//
// **Why the detector could not report the worst freeze it ever saw.** The
// monitor thread already runs off the tokio runtime, but its *reporting* path
// did not: the escalation called `error!` before the breadcrumb, and `error!`
// hands the record to the tracing subscriber — a writer behind a lock, a
// bounded channel, a file handle — any of which can be held by a task the
// starved runtime will never schedule again. One blocked `error!` and the
// monitor thread stops at the top of its own escalation, having produced
// nothing. That is consistent with the observed evidence: 10 breadcrumbs for
// lesser incidents, then total silence across a 2h45m freeze.
//
// The fix is a SECOND dedicated OS thread whose only job is to put bytes on
// disk. It:
//
//   * never calls `tracing` (that is the shared-fate path),
//   * never calls into the async runtime, reqwest, or any app subsystem,
//   * resolves its output directory ONCE at start, so a later stall in path
//     or settings resolution cannot silence it,
//   * reads its inputs from plain atomics, so it cannot block on a lock,
//   * rewrites a fixed-size heartbeat file every tick (bounded), and appends
//     to the incident log only on a state change or every
//     `WATCHDOG_REPEAT_SECS` (bounded).
//
// It also watches the MONITOR THREAD ITSELF. A stalled monitor is now an
// incident in its own right — the failure mode that produced no evidence last
// time now produces the line that names it.

/// Everything the watchdog needs to decide, sampled without taking a lock.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct WatchdogSample {
    /// Monotonic ms since [`MONOTONIC_EPOCH`]. Every age and every rate-limit
    /// window below is a delta against this, so all of them are immune to an
    /// NTP step or a suspend/resume.
    now_ms: i64,
    /// Monotonic ms at the PROBE thread's last completed probe (`0` = never).
    monitor_heartbeat_ms: i64,
    /// Monotonic ms at the METRICS loop's last liveness stamp (`0` = never).
    metrics_heartbeat_ms: i64,
    backend_wedged: bool,
    /// [`NEVER_ANSWERED`]. Read by the systemd keepalive only: the detector's
    /// own thread writes the incident line for this case.
    never_answered: bool,
    consecutive_failures: u32,
}

/// Why the watchdog is writing an incident line.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum WatchdogReason {
    /// The monitor says `/livez` is silent.
    BackendWedged,
    /// The probe thread itself has stopped ticking — the case that produced
    /// no evidence at all on 2026-08-11.
    MonitorStalled,
    /// The metrics loop has stopped ticking while the probe thread is still
    /// healthy. Deliberately distinct from `MonitorStalled`: it means the
    /// detector is intact and something in `collect_metrics` or tracing is
    /// stuck — a real finding, and no longer a mislabel that hides a wedge.
    HealthMetricsStalled,
}

impl WatchdogReason {
    fn as_str(self) -> &'static str {
        match self {
            WatchdogReason::BackendWedged => "backend-wedged",
            WatchdogReason::MonitorStalled => "health-monitor-thread-stalled",
            WatchdogReason::HealthMetricsStalled => "health-metrics-thread-stalled",
        }
    }
}

/// Rate-limiting state machine for the watchdog. Pure — no clock, no IO.
#[derive(Debug, Default)]
struct WatchdogState {
    active: Option<WatchdogReason>,
    last_written_ms: i64,
}

impl WatchdogState {
    /// Fold one sample in and return the incident to append, if any.
    fn step(&mut self, s: WatchdogSample) -> Option<WatchdogReason> {
        // A thread that never started (heartbeat 0) is not yet stalled.
        let monitor_stalled = s.monitor_heartbeat_ms > 0
            && (s.now_ms - s.monitor_heartbeat_ms) / 1000 > WATCHDOG_MONITOR_STALL_SECS;
        let metrics_stalled = s.metrics_heartbeat_ms > 0
            && (s.now_ms - s.metrics_heartbeat_ms) / 1000 > WATCHDOG_MONITOR_STALL_SECS;

        // Precedence — each rank is a claim about EVIDENCE, not severity:
        //
        //   1. Probe thread stalled → its `backend_wedged` flag is stale by
        //      definition, so nothing it says can be trusted.
        //   2. Backend wedged → the probe thread is live and reporting silence
        //      on `/livez`. **This arm has to be reachable.** Before Item 4 it
        //      never was: the probe shared a thread with the metrics work and
        //      published its stamp only after a blocking `error!`, so any real
        //      wedge presented as a monitor-stall instead.
        //   3. Metrics loop stalled → detector healthy, backend answering, but
        //      something in `collect_metrics`/tracing is stuck.
        let reason = if monitor_stalled {
            Some(WatchdogReason::MonitorStalled)
        } else if s.backend_wedged {
            Some(WatchdogReason::BackendWedged)
        } else if metrics_stalled {
            Some(WatchdogReason::HealthMetricsStalled)
        } else {
            None
        };

        match (self.active, reason) {
            (_, None) => {
                self.active = None;
                None
            }
            (Some(prev), Some(now)) if prev == now => {
                if s.now_ms - self.last_written_ms >= WATCHDOG_REPEAT_SECS * 1000 {
                    self.last_written_ms = s.now_ms;
                    Some(now)
                } else {
                    None
                }
            }
            (_, Some(now)) => {
                // First observation of this condition — always write.
                self.active = Some(now);
                self.last_written_ms = s.now_ms;
                Some(now)
            }
        }
    }
}

/// Path of the always-rewritten liveness stamp.
fn watchdog_heartbeat_path(dir: &Path) -> PathBuf {
    dir.join("wedge-watchdog.txt")
}

/// Path of the append-only incident log (shared with the monitor's own
/// breadcrumb, so one file answers "what happened to this runner"). Also
/// handed to `alloc_breadcrumb::install` at startup and read back by the
/// next boot's crash harvest (`crash_observability`).
pub(crate) fn wedge_incidents_path(dir: &Path) -> PathBuf {
    dir.join("wedge-incidents.log")
}

/// Rewrite the fixed-size heartbeat stamp. Best-effort, blocking, no tracing.
fn write_watchdog_heartbeat(dir: &Path, s: WatchdogSample) {
    use std::io::Write;
    let monitor_age = if s.monitor_heartbeat_ms > 0 {
        ((s.now_ms - s.monitor_heartbeat_ms) / 1000).to_string()
    } else {
        "never".to_string()
    };
    let metrics_age = if s.metrics_heartbeat_ms > 0 {
        ((s.now_ms - s.metrics_heartbeat_ms) / 1000).to_string()
    } else {
        "never".to_string()
    };
    let line = format!(
        "{} pid={} monitor_heartbeat_age_secs={} metrics_heartbeat_age_secs={} \
         backend_wedged={} consecutive_failures={}\n",
        chrono::Utc::now().to_rfc3339(),
        std::process::id(),
        monitor_age,
        metrics_age,
        s.backend_wedged,
        s.consecutive_failures
    );
    if let Ok(mut f) = std::fs::File::create(watchdog_heartbeat_path(dir)) {
        let _ = f.write_all(line.as_bytes());
        let _ = f.flush();
    }
}

/// Append one incident line. Best-effort, blocking, no tracing.
fn append_watchdog_incident(dir: &Path, reason: WatchdogReason, s: WatchdogSample) {
    use std::io::Write;
    let monitor_age = if s.monitor_heartbeat_ms > 0 {
        ((s.now_ms - s.monitor_heartbeat_ms) / 1000).to_string()
    } else {
        "never".to_string()
    };
    let metrics_age = if s.metrics_heartbeat_ms > 0 {
        ((s.now_ms - s.metrics_heartbeat_ms) / 1000).to_string()
    } else {
        "never".to_string()
    };
    let line = format!(
        "{} WATCHDOG {} — pid {}, probe heartbeat {}s old, metrics heartbeat {}s old, \
         consecutive /livez failures {}. Written by the runtime-independent watchdog \
         thread, so this line survives a fully parked runtime. (pid {})\n",
        chrono::Utc::now().to_rfc3339(),
        reason.as_str(),
        std::process::id(),
        monitor_age,
        metrics_age,
        s.consecutive_failures,
        std::process::id()
    );
    if let Ok(mut f) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(wedge_incidents_path(dir))
    {
        let _ = f.write_all(line.as_bytes());
        let _ = f.flush();
    }
}

/// The watchdog loop. Blocking by design; call it from a dedicated OS thread.
fn watchdog_loop<S>(dir: PathBuf, tick: Duration, stop: Arc<AtomicBool>, sample: S)
where
    S: Fn() -> WatchdogSample,
{
    watchdog_loop_with_hook(dir, tick, stop, sample, |_, _| {})
}

/// [`watchdog_loop`] plus a per-tick hook that runs AFTER the heartbeat and
/// incident writes, on the same OS thread. Production passes
/// [`SdWatchdogFeed::tick`]; the tests drive the hookless form.
fn watchdog_loop_with_hook<S, H>(
    dir: PathBuf,
    tick: Duration,
    stop: Arc<AtomicBool>,
    sample: S,
    mut on_tick: H,
) where
    S: Fn() -> WatchdogSample,
    H: FnMut(&Path, WatchdogSample),
{
    let mut state = WatchdogState::default();
    while !stop.load(Ordering::SeqCst) {
        let s = sample();
        write_watchdog_heartbeat(&dir, s);
        if let Some(reason) = state.step(s) {
            append_watchdog_incident(&dir, reason, s);
        }
        on_tick(&dir, s);
        std::thread::sleep(tick);
    }
}

/// Is the self-probe thread's heartbeat fresh enough that its
/// `backend_wedged` flag can be trusted? Same threshold as
/// [`WatchdogState::step`]'s `monitor_stalled`. A thread that has never
/// ticked gets the same allowance measured from `started_ms` (the feed's
/// first sample) — but NOT forever: for systemd a probe thread that never
/// starts must eventually read stale, or its keepalive would be unconditional.
fn sd_monitor_heartbeat_fresh(s: WatchdogSample, started_ms: i64) -> bool {
    let since = if s.monitor_heartbeat_ms > 0 {
        s.monitor_heartbeat_ms
    } else {
        started_ms
    };
    (s.now_ms - since) / 1000 <= WATCHDOG_MONITOR_STALL_SECS
}

/// Feeds systemd's `WatchdogSec=` from the wedge-watchdog thread (plan
/// `2026-10-19-ci-nodes-run-the-tauri-runner-always-on-as-ci-node-role`
/// Phase 2b). Inert without `NOTIFY_SOCKET` — see [`crate::sd_notify`].
#[derive(Debug, Default)]
struct SdWatchdogFeed {
    /// Monotonic ms of the first sample (`0` = no tick yet).
    started_ms: i64,
    /// The last decision, so a transition into `Withhold` is recorded once.
    last: Option<crate::sd_notify::WatchdogDecision>,
}

impl SdWatchdogFeed {
    fn tick(&mut self, dir: &Path, s: WatchdogSample) {
        self.tick_with(dir, s, crate::sd_notify::watchdog_tick);
    }

    /// [`Self::tick`] with the decide-and-send step injected — the test seam.
    /// `decide(not_serving, monitor_fresh)` returns `None` when there is no
    /// service manager to notify; `not_serving` is a backend wedge or a boot
    /// past its grace that has never answered.
    fn tick_with<D>(&mut self, dir: &Path, s: WatchdogSample, decide: D)
    where
        D: FnOnce(bool, bool) -> Option<crate::sd_notify::WatchdogDecision>,
    {
        use crate::sd_notify::WatchdogDecision;
        if self.started_ms == 0 {
            self.started_ms = s.now_ms;
        }
        let fresh = sd_monitor_heartbeat_fresh(s, self.started_ms);
        let Some(decision) = decide(s.backend_wedged || s.never_answered, fresh) else {
            return;
        };
        if self.last != Some(decision)
            && decision != WatchdogDecision::Keepalive(crate::sd_notify::KeepaliveReason::Healthy)
        {
            append_sd_watchdog_line(dir, decision, s, fresh);
        }
        self.last = Some(decision);
    }
}

/// One `wedge-incidents.log` line per transition of the systemd keepalive
/// away from healthy — the record the plan names beside `NRestarts`.
fn append_sd_watchdog_line(
    dir: &Path,
    decision: crate::sd_notify::WatchdogDecision,
    s: WatchdogSample,
    monitor_fresh: bool,
) {
    use crate::sd_notify::{KeepaliveReason, WatchdogDecision};
    use std::io::Write;
    let what = match decision {
        WatchdogDecision::Withhold => concat!(
            "WITHHOLDING WATCHDOG=1 (no CI build in flight, restart-readiness snapshot ",
            "reads safe) — systemd will restart this runner when WatchdogSec= expires"
        ),
        WatchdogDecision::Keepalive(KeepaliveReason::HostingWork) => concat!(
            "keeping WATCHDOG=1, API not shown to be serving: a CI build is in flight or the ",
            "readiness snapshot counts live work"
        ),
        WatchdogDecision::Keepalive(KeepaliveReason::ReadinessUnknown) => concat!(
            "keeping WATCHDOG=1, API not shown to be serving: the readiness snapshot is UNKNOWN ",
            "(never ran, contended, or stale)"
        ),
        WatchdogDecision::Keepalive(KeepaliveReason::Healthy) => "WATCHDOG=1 (healthy)",
    };
    let line = format!(
        concat!(
            "{} SD_WATCHDOG {} — pid {}, backend_wedged={}, never_answered={}, ",
            "probe heartbeat fresh={}, consecutive /livez failures {}\n"
        ),
        chrono::Utc::now().to_rfc3339(),
        what,
        std::process::id(),
        s.backend_wedged,
        s.never_answered,
        monitor_fresh,
        s.consecutive_failures,
    );
    if let Ok(mut f) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(wedge_incidents_path(dir))
    {
        let _ = f.write_all(line.as_bytes());
        let _ = f.flush();
    }
}

/// Sample the live process state.
fn live_watchdog_sample() -> WatchdogSample {
    WatchdogSample {
        // Monotonic, matching the stamps it is differenced against. Phase 3
        // (2026-08-30): these ages were already MEASURED deltas rather than the
        // `count × nominal interval` estimate `WedgeDetector` used, so they did
        // not share that defect — but both sides were wall-clock, so a clock
        // step between the two reads distorted the age and could even make it
        // negative. `MONOTONIC_EPOCH` removes that whole class.
        now_ms: monotonic_now_ms(),
        monitor_heartbeat_ms: MONITOR_HEARTBEAT_MS.load(Ordering::SeqCst),
        metrics_heartbeat_ms: METRICS_HEARTBEAT_MS.load(Ordering::SeqCst),
        backend_wedged: BACKEND_WEDGED.load(Ordering::SeqCst),
        never_answered: NEVER_ANSWERED.load(Ordering::SeqCst),
        consecutive_failures: MONITOR_CONSECUTIVE_FAILURES.load(Ordering::SeqCst),
    }
}

/// Start the watchdog on its own OS thread, with an explicit output dir, tick
/// and stop flag. The seam the tests drive.
fn start_wedge_watchdog_with<S>(dir: PathBuf, tick: Duration, stop: Arc<AtomicBool>, sample: S)
where
    S: Fn() -> WatchdogSample + Send + 'static,
{
    start_wedge_watchdog_with_hook(dir, tick, stop, sample, |_, _| {});
}

/// [`start_wedge_watchdog_with`] with a per-tick hook (see
/// [`watchdog_loop_with_hook`]).
fn start_wedge_watchdog_with_hook<S, H>(
    dir: PathBuf,
    tick: Duration,
    stop: Arc<AtomicBool>,
    sample: S,
    on_tick: H,
) where
    S: Fn() -> WatchdogSample + Send + 'static,
    H: FnMut(&Path, WatchdogSample) + Send + 'static,
{
    // `std::thread::spawn`, NOT a tokio task. This is the entire point of the
    // item: the thread must be schedulable by the OS when the runtime is not.
    let _ = std::thread::Builder::new()
        .name("wedge-watchdog".to_string())
        .spawn(move || watchdog_loop_with_hook(dir, tick, stop, sample, on_tick));
}

/// Guard so `stop_health_monitor` also stops the watchdog.
static WATCHDOG_STOP: once_cell::sync::Lazy<Arc<AtomicBool>> =
    once_cell::sync::Lazy::new(|| Arc::new(AtomicBool::new(false)));

/// Start the production watchdog. Idempotent alongside the monitor's own
/// `MONITOR_RUNNING` latch (this is only ever called from `start_health_monitor`).
fn start_wedge_watchdog() {
    // Resolve the directory ONCE, here, on a healthy thread — never inside the
    // loop, where a stall in settings/path resolution would silence us.
    let dir = crate::paths::get_dev_logs_dir();
    WATCHDOG_STOP.store(false, Ordering::SeqCst);
    // The systemd keepalive rides THIS thread's tick (plan 2026-10-19
    // Phase 2b), never the tokio-hosted self-probe loop: a stalled probe loop
    // then reads as a stale heartbeat, i.e. a readiness-GATED kill.
    let mut feed = SdWatchdogFeed::default();
    // A tick longer than half systemd's `WatchdogSec=` would leave no slack
    // for one late wake, so it is shortened to fit (and said once).
    let (tick, shortened) = crate::sd_notify::tick_for_watchdog(
        Duration::from_secs(WATCHDOG_TICK_SECS),
        crate::sd_notify::watchdog_interval(),
    );
    if shortened {
        warn!(
            "sd_notify: wedge-watchdog tick {}s exceeds half of WATCHDOG_USEC ({:?}) — ticking every {:?} instead",
            WATCHDOG_TICK_SECS,
            crate::sd_notify::watchdog_interval(),
            tick
        );
    }
    start_wedge_watchdog_with_hook(
        dir,
        tick,
        WATCHDOG_STOP.clone(),
        live_watchdog_sample,
        move |dir, s| feed.tick(dir, s),
    );
}

/// Health metrics snapshot
#[derive(Debug, Clone)]
pub struct HealthMetrics {
    /// Resident memory in bytes — `WorkingSetSize` on Windows, `statm`
    /// field 2 × page size on Linux (0 where `/proc` is absent, e.g. macOS).
    /// Both measuring arms report the same quantity.
    pub memory_bytes: u64,
    /// Number of threads
    pub thread_count: usize,
    /// Agents whose log queue the process-wide agent-log emitter service
    /// currently holds ([`crate::claude_session::coord_register::agent_log_emitter_agents`]).
    /// Sits beside `thread_count` because the two used to move together — the
    /// emitter spawned a thread and a runtime per session and never released
    /// them; this gauge is what says the replacement service is draining.
    pub agent_log_emitter_agents: usize,
    /// Process uptime in seconds
    pub uptime_secs: u64,
}

impl HealthMetrics {
    /// Memory usage in megabytes
    pub fn memory_mb(&self) -> u64 {
        self.memory_bytes / (1024 * 1024)
    }
}

/// Get current process memory usage in bytes — the working set (resident),
/// the same quantity the `/proc/self/statm` arm below reads on Linux.
#[cfg(target_os = "windows")]
fn get_memory_usage() -> u64 {
    use windows_sys::Win32::System::Threading::GetCurrentProcess;

    // SAFETY: the current-process pseudo-handle is always valid and needs no close.
    let handle = unsafe { GetCurrentProcess() };
    process_memory_counters(handle)
        .map(|c| c.WorkingSetSize as u64)
        .unwrap_or(0)
}

/// The one per-process memory reader on Windows: `GetProcessMemoryInfo` into
/// the `_EX` struct, so a caller can take either the working set (resident —
/// [`get_memory_usage`]) or `PrivateUsage` (the process's COMMIT charge —
/// `fleet::top_consumers`, which ranks processes on the commit-limit axis).
///
/// `handle` must carry `PROCESS_QUERY_LIMITED_INFORMATION` (or be the
/// current-process pseudo-handle). The caller owns and closes it. `None` when
/// the call fails — UNKNOWN, never a zero reading.
#[cfg(target_os = "windows")]
pub(crate) fn process_memory_counters(
    handle: windows_sys::Win32::Foundation::HANDLE,
) -> Option<windows_sys::Win32::System::ProcessStatus::PROCESS_MEMORY_COUNTERS_EX> {
    use std::mem::MaybeUninit;
    use windows_sys::Win32::System::ProcessStatus::{
        GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS, PROCESS_MEMORY_COUNTERS_EX,
    };

    let mut counters = MaybeUninit::<PROCESS_MEMORY_COUNTERS_EX>::zeroed();
    let size = std::mem::size_of::<PROCESS_MEMORY_COUNTERS_EX>() as u32;
    // SAFETY: the buffer is `size` bytes and `_EX` is a layout-compatible
    // superset of `PROCESS_MEMORY_COUNTERS`; `cb == size_of::<_EX>()` is how the
    // API is told to fill the extended fields.
    let ok = unsafe {
        GetProcessMemoryInfo(
            handle,
            counters.as_mut_ptr().cast::<PROCESS_MEMORY_COUNTERS>(),
            size,
        )
    };
    if ok == 0 {
        return None;
    }
    // SAFETY: zero-initialised and filled by a successful call.
    Some(unsafe { counters.assume_init() })
}

/// Get current process memory usage in bytes — the RESIDENT set, from
/// `/proc/self/statm`, so this arm measures the same quantity as the Windows
/// arm's `WorkingSetSize` (also resident).
///
/// ## Why resident and not the first field
///
/// `statm`'s first field is `size` — total VIRTUAL pages, which counts every
/// reserved mapping (thread stacks, `mmap`ed but untouched arenas, the
/// tokio/reqwest runtimes' address-space reservations) whether or not a byte
/// of it is backed. Until 2026-09-07 this arm read that field and multiplied
/// by a literal 4096, and on a Linux runner with a 2.0 GB RSS it logged
/// `memory_mb=97893` — a number no threshold in this module can be sized
/// against, and one that disagreed with the Windows arm by a factor of ~50 on
/// the same workload. Field 2 (`resident`) times the kernel's actual page
/// size is what `ps`/`top` call RSS, and what the memory ceilings here mean.
#[cfg(not(target_os = "windows"))]
fn get_memory_usage() -> u64 {
    // SAFETY: `sysconf` takes an integer selector, touches no caller memory
    // and has no preconditions; every return value is handled below.
    let page_size = match unsafe { libc::sysconf(libc::_SC_PAGESIZE) } {
        n if n > 0 => n as u64,
        // `sysconf` answers -1 only for an unsupported name, which
        // `_SC_PAGESIZE` never is on a unix target; keep the historical
        // constant rather than turning a reading into a zero.
        _ => 4096,
    };
    std::fs::read_to_string("/proc/self/statm")
        .ok()
        .and_then(|content| resident_bytes_from_statm(&content, page_size))
        .unwrap_or(0)
}

/// Parse one `/proc/self/statm` line and return the resident set in bytes.
///
/// The line is seven space-separated page counts —
/// `size resident shared text lib data dt` — and the answer is field 2
/// (`resident`) times `page_size`. Pure so the field choice is unit-testable
/// without procfs; `None` when the line is too short or the field is not a
/// number, which the caller reports as an unreadable `0`.
#[cfg(not(target_os = "windows"))]
fn resident_bytes_from_statm(line: &str, page_size: u64) -> Option<u64> {
    let resident_pages = line.split_whitespace().nth(1)?.parse::<u64>().ok()?;
    Some(resident_pages.saturating_mul(page_size))
}

/// This process's OS thread count, or `None` when the count is genuinely
/// UNREADABLE.
///
/// ## Why an `Option` and not the `0` its caller used to get
///
/// Every arm below has a failure path, and a live process always owns at least
/// the thread asking the question — so `0` is not a low reading, it is a
/// sensor failure wearing a reading's clothes. That distinction is load-bearing
/// now that [`crate::resource_guard`] compares this number against a CEILING:
/// read as a quantity, `0` is the most reassuring value the type can hold, and
/// a guard that silently reads "perfectly idle" out of a failed snapshot is a
/// guard that is missing on exactly the boxes whose instrumentation is already
/// suffering. `None` is UNKNOWN, and this fleet's guards fail OPEN on UNKNOWN
/// (`resource_guard`'s "Fail OPEN, always").
///
/// ## Cost, because this now runs on the spawn path
///
/// [`crate::resource_guard::probe_for_spawn`] calls this synchronously on a
/// tokio worker immediately before a PTY opens, so whatever this touches, a
/// runtime worker waits for. Both arms are in-process reads of an OS table: no
/// subprocess, no WMI, no network, no `sysinfo` refresh. The Windows arm is the
/// more expensive of the two — `CreateToolhelp32Snapshot(TH32CS_SNAPTHREAD)`
/// snapshots the SYSTEM-wide thread table and this walks it filtering on our
/// PID — but it is the same call the health monitor has made every 60 s since
/// this module shipped, it allocates nothing on the heap, and it is bounded by
/// the number of threads on the box (thousands, not millions). It is still
/// cheaper than the WMI query whose UNTIMED variant wedged the runner on
/// 2026-08-29, which is the incident this lane exists to keep from repeating.
pub(crate) fn thread_count_reading() -> Option<usize> {
    #[cfg(target_os = "windows")]
    {
        use std::mem::MaybeUninit;
        use windows_sys::Win32::System::Diagnostics::ToolHelp::{
            CreateToolhelp32Snapshot, Thread32First, Thread32Next, TH32CS_SNAPTHREAD, THREADENTRY32,
        };
        use windows_sys::Win32::System::Threading::GetCurrentProcessId;

        unsafe {
            let current_pid = GetCurrentProcessId();
            let snapshot = CreateToolhelp32Snapshot(TH32CS_SNAPTHREAD, 0);
            if snapshot == windows_sys::Win32::Foundation::INVALID_HANDLE_VALUE {
                // The snapshot handle failed — under memory pressure, which is
                // precisely when the caller most wants an answer. UNKNOWN.
                return None;
            }

            let mut te32 = MaybeUninit::<THREADENTRY32>::uninit();
            (*te32.as_mut_ptr()).dwSize = std::mem::size_of::<THREADENTRY32>() as u32;

            let mut count = 0usize;

            if Thread32First(snapshot, te32.as_mut_ptr()) != 0 {
                loop {
                    let entry = te32.assume_init_ref();
                    if entry.th32OwnerProcessID == current_pid {
                        count += 1;
                    }
                    if Thread32Next(snapshot, te32.as_mut_ptr()) == 0 {
                        break;
                    }
                }
            }

            windows_sys::Win32::Foundation::CloseHandle(snapshot);
            // A zero count means `Thread32First` failed or the walk never saw
            // this process — impossible for a live process, so it is the
            // enumeration that failed, not the thread count that is zero.
            (count > 0).then_some(count)
        }
    }

    #[cfg(not(target_os = "windows"))]
    {
        // Linux: `/proc/self/task` has one entry per thread. An unreadable
        // `/proc` (macOS, which has no procfs at all, or a container that
        // hides it) is UNKNOWN rather than zero — same argument as above, and
        // the arm that keeps this lane harmless off Windows exactly as the
        // free-commit lane is harmless there.
        let count = std::fs::read_dir("/proc/self/task").ok()?.count();
        (count > 0).then_some(count)
    }
}

/// How long one successful thread reading is reused before another snapshot is
/// taken — **250 ms**.
///
/// ## Why the reading needs a memo at all
///
/// [`crate::resource_guard::probe_for_spawn`] is reached **twice per spawn** on
/// both paths that matter: `commands::terminal::precheck_spawn` and then
/// `terminal::session`'s `admit_spawn` for an operator terminal;
/// `agent_runtime`'s continuation guard and then `admit_spawn` for a
/// continuation. Before the thread lane existed each of those was one
/// `GlobalMemoryStatusEx` — microseconds, no allocation, which is what
/// `resource_guard`'s "the smallest reading that answers the question" section
/// promises about that seam. Each is now that plus a walk of the SYSTEM-wide
/// thread table ([`thread_count_reading`]), synchronously on a tokio worker.
///
/// `CreateToolhelp32Snapshot(TH32CS_SNAPTHREAD, 0)` snapshots the whole system
/// thread database, so concurrent snapshots contend with each other *and* with
/// the `CreateProcess` calls this gate exists to protect — the cost is highest
/// exactly where the guard's value is highest. Under the burst this lane is
/// sized against (~130 concurrent continuation dispatches on 2026-08-29) an
/// unmemoized reading lands ~130 system-wide snapshots at the instant the
/// machine is already thread-starved: the guard amplifying the burst it exists
/// to damp.
///
/// ## Why 250 ms is safe, and not a fudge
///
/// Two facts bound how much freshness this can honestly be asked for:
///
/// - **The published fleet sample already tolerates 30 s of staleness for this
///   same quantity.** `fleet::resource_sample` publishes `thread_count` on a
///   30 s loop and coord grades it against the shipped 256/400 ceilings. A verdict
///   taken from a reading up to 250 ms old is two orders of magnitude fresher
///   than the number the fleet dashboard renders for the identical decision.
/// - **The gate structurally cannot close the read-to-PTY race anyway.**
///   [`crate::settings::SHIPPED_CRITICAL_THREAD_CEILING`]'s own doc
///   sizes 400 around exactly this: the reading is taken before the PTY opens,
///   and a burst of concurrent admissions can each pass the ceiling and only
///   then create their threads. A memo of 0 ms would not make the verdict
///   atomic with the spawn; it would only make the snapshot more expensive.
///
/// So the question is not "how fresh can this be" but "how much staleness costs
/// nothing", and 250 ms is below the interval at which anything on this fleet
/// changes its thread count by a margin the ceilings care about (~3 threads per
/// continuation session) while still collapsing a whole admission burst — and
/// the precheck/admit pair, which are milliseconds apart by construction — onto
/// one snapshot.
///
/// The health monitor's own 60 s sampling deliberately stays on the LIVE path
/// ([`get_thread_count`] → [`thread_count_reading`]): its log line names the
/// count at the instant it sampled, a memo entry 250 ms old could only make that
/// line quietly approximate, and one snapshot a minute is not a cost worth
/// optimising.
pub(crate) const THREAD_READING_TTL: Duration = Duration::from_millis(250);

/// One memoized reading and the instant it was taken. Generic over the value
/// so the thread COUNT (a `usize`, 250 ms) and the thread-NAME census (a
/// [`ThreadNameCensus`], 30 s) share one memo mechanism rather than two.
#[derive(Debug, Clone)]
struct ReadingMemo<T> {
    taken_at: std::time::Instant,
    value: T,
}

/// Process-global slot behind [`thread_count_reading_memoized`].
///
/// `None` means "nothing read yet"; an entry older than [`THREAD_READING_TTL`]
/// is present but never served, so a stale entry is inert rather than wrong.
fn thread_reading_memo() -> &'static std::sync::Mutex<Option<ReadingMemo<usize>>> {
    static MEMO: std::sync::OnceLock<std::sync::Mutex<Option<ReadingMemo<usize>>>> =
        std::sync::OnceLock::new();
    MEMO.get_or_init(|| std::sync::Mutex::new(None))
}

/// How long one thread-NAME census is served before the next walk (plan
/// `2026-09-21-runner-blocking-pool-ratchets-to-peak-because-transcript-tails-
/// rotate-every-idle-thread`, Phase 0).
///
/// The walk opens a handle per thread (~450 on the operator box, a few
/// milliseconds), and every consumer of it — the `/health` object, the 60 s
/// "possible thread leak" line, and the spawn gate's graded reading, which is
/// polled many times a second under a continuation burst — is answering a
/// question whose true value moves on a scale of minutes: the pool the census
/// exists to see is the one that never shrinks. Thirty seconds keeps a health
/// poll and a log line from ever paying for a walk the other just did, and is
/// still well inside the 60 s health tick, so the leak WARN's `top=` field is
/// never more than one tick stale.
pub(crate) const THREAD_NAME_CENSUS_TTL: Duration = Duration::from_secs(30);

/// Process-global slot behind [`thread_name_census_memoized`].
fn thread_name_census_memo() -> &'static std::sync::Mutex<Option<ReadingMemo<ThreadNameCensus>>> {
    static MEMO: std::sync::OnceLock<std::sync::Mutex<Option<ReadingMemo<ThreadNameCensus>>>> =
        std::sync::OnceLock::new();
    MEMO.get_or_init(|| std::sync::Mutex::new(None))
}

/// The memo, PURE over its injected slot, clock, TTL and reader — the same shape
/// `resource_guard::evaluate` uses, and for the same reason: the caching
/// decisions below are arguable in a test rather than only in production.
///
/// ## The lock is held ACROSS the read, deliberately
///
/// Releasing it before calling `read` would let a cold-memo burst take one
/// snapshot per caller, which is the exact cost this memo exists to remove —
/// "share one snapshot" needs the mutex to be the thing that serialises them.
/// So the first caller of a cold window walks the table while the rest of the
/// burst blocks on the mutex, and each of them then finds the fresh entry and
/// returns it. The wait is bounded by ONE snapshot; the alternative is N
/// concurrent system-wide snapshots contending in the kernel with the
/// `CreateProcess` calls the gate is protecting. `read` never re-enters here, so
/// there is no reentrancy hazard to trade against that.
///
/// `now` is the CALLER's instant, taken before it acquired the lock, so an entry
/// is stamped very slightly earlier than the read that produced it. That errs
/// toward expiring sooner, which is the safe direction, and
/// `saturating_duration_since` keeps a caller whose `now` predates the entry
/// (it blocked while another caller wrote it) reading a 0-length age rather than
/// underflowing.
///
/// ## An UNKNOWN reading is NOT memoized — it is retried on the very next call
///
/// `None` from [`thread_count_reading`] is a sensor failure, not a reading, and
/// under `resource_guard`'s fail-open doctrine it means the gate has no opinion
/// at all — i.e. the lane is *off*. Caching that for 250 ms would extend the
/// one state in which the guard is not guarding, across a window in which the
/// sensor may already have recovered: it is the single direction where the memo
/// could mask a recovery, and it is the direction where being wrong means
/// missing the burst this lane was built for. The cost of not caching it is
/// bounded and small — the `None` arms are the cheap ones (an
/// `INVALID_HANDLE_VALUE` return that walks nothing, an unreadable `/proc`), and
/// the one expensive `None` (a completed Windows walk that saw zero threads of
/// our own PID) describes a process that cannot exist. A failing sensor
/// therefore costs repeated cheap failures instead of a guard that stays blind
/// for a further quarter second after it came back.
///
/// A `None` also leaves any previous entry in the slot untouched. That entry is
/// necessarily expired (a live one would have returned above), and the freshness
/// test runs first, so it can never be served — writing `None` over it would be
/// the same behaviour for an extra store.
///
/// ## Fail OPEN on a poisoned lock
///
/// A panic while the lock was held must not disable this lane: the guard would
/// then be missing on exactly the process whose instrumentation is already
/// suffering. The lock is recovered with `into_inner`, the crate-wide
/// poison-recovering idiom, so a poisoned mutex costs nothing and the next
/// caller either serves a live entry or takes a fresh reading. Nothing on any
/// failure path fabricates a count.
fn memoized_reading<T: Clone>(
    memo: &std::sync::Mutex<Option<ReadingMemo<T>>>,
    now: std::time::Instant,
    ttl: Duration,
    read: &dyn Fn() -> Option<T>,
) -> Option<T> {
    let mut slot = memo.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    if let Some(entry) = slot.as_ref() {
        if now.saturating_duration_since(entry.taken_at) < ttl {
            return Some(entry.value.clone());
        }
    }
    let value = read()?;
    *slot = Some(ReadingMemo {
        taken_at: now,
        value: value.clone(),
    });
    Some(value)
}

/// [`thread_count_reading`], memoized for [`THREAD_READING_TTL`].
///
/// **This is the form the spawn gate reads.** `resource_guard`'s
/// `thread_lane_verdict` is the single call site, which is what keeps every
/// consumer of the thread lane — the continuation guard, `precheck_spawn` and
/// `admit_spawn` alike — behind one snapshot per window. Anything that wants the
/// count at a specific instant (the health monitor's own 60 s line, the fleet
/// publisher's 30 s sample) calls [`thread_count_reading`] directly and pays for
/// its own reading.
pub(crate) fn thread_count_reading_memoized() -> Option<usize> {
    memoized_reading(
        thread_reading_memo(),
        std::time::Instant::now(),
        THREAD_READING_TTL,
        &thread_count_reading,
    )
}

/// [`capture_thread_name_census`], memoized for [`THREAD_NAME_CENSUS_TTL`].
///
/// **This is the form every consumer reads** — `/health`'s `threadCensus`,
/// the leak WARN's `top=` field, and `resource_guard`'s graded thread reading.
/// Nothing in the runner calls the walk directly on a timer; a fresh walk is
/// paid at most once per TTL, whoever asks first. UNKNOWN (`None`) is not
/// memoized, exactly as for the count: a failed enumeration is retried on the
/// next call rather than cached as blindness.
pub(crate) fn thread_name_census_memoized() -> Option<ThreadNameCensus> {
    memoized_reading(
        thread_name_census_memo(),
        std::time::Instant::now(),
        THREAD_NAME_CENSUS_TTL,
        &capture_thread_name_census,
    )
}

/// The memoized census as the `/health` object serves it under `threadCensus`:
/// `{ total, byName: [{name, count}], sessionThreads, sampledAt }`, or JSON
/// `null` when the
/// census is UNKNOWN — never an empty list (served policy
/// `verification-and-evidence` `silent-empty-is-unknown`).
pub(crate) fn thread_name_census_json() -> serde_json::Value {
    match thread_name_census_memoized() {
        Some(census) => thread_name_census_to_json(&census),
        None => serde_json::Value::Null,
    }
}

/// PURE projection of a census onto the wire shape, so the key names and the
/// timestamp format are pinned by a test rather than by a reader.
fn thread_name_census_to_json(census: &ThreadNameCensus) -> serde_json::Value {
    let sampled_at = chrono::DateTime::<chrono::Utc>::from(census.sampled_at).to_rfc3339();
    serde_json::json!({
        "total": census.total,
        "byName": census
            .by_name
            .iter()
            .map(|row| serde_json::json!({ "name": row.name, "count": row.count }))
            .collect::<Vec<_>>(),
        // The UNCAPPED per-session tally (`terminal-reader` + `terminal-waiter`,
        // plus `pty-holder-ctl` + `pty-holder-pump` on holder-backed panes) the
        // thread guard subtracts — `byName` is capped and must never be summed
        // for it. `holderSessionThreads` is the holder-family subset.
        "sessionThreads": census.session_threads,
        "holderSessionThreads": census.holder_session_threads,
        "sampledAt": sampled_at,
    })
}

/// The top rows of a census as one log field: `name=count,name=count,…`, or
/// `"unknown"` for an UNKNOWN census. PURE; [`log_metrics`] feeds it the
/// memoized census so a 60 s log loop never pays for a walk the 30 s memo
/// already did.
fn census_top_field(census: Option<&ThreadNameCensus>, rows: usize) -> String {
    match census {
        None => "unknown".to_string(),
        Some(c) => c
            .by_name
            .iter()
            .take(rows)
            .map(|row| format!("{}={}", row.name, row.count))
            .collect::<Vec<_>>()
            .join(","),
    }
}

/// How many census rows the leak WARN carries inline.
const LEAK_WARN_TOP_ROWS: usize = 3;

/// Get current thread count, with an unreadable sensor rendered as `0`.
///
/// The health monitor's own surface ([`HealthMetrics`]) is a `usize` and
/// compares against a warning threshold, where a `0`
/// on a failed read is merely a missing warning. Anything making a DECISION
/// from this number must use [`thread_count_reading`] instead and handle the
/// `None`.
///
/// Reads LIVE, not through [`thread_count_reading_memoized`]: this feeds a log
/// line that names the count at the instant of the 60 s sample, and the memo
/// exists for a spawn path that takes the same reading many times a second, not
/// for a loop that takes it once a minute.
fn get_thread_count() -> usize {
    thread_count_reading().unwrap_or(0)
}

/// Get process start time
fn get_start_time() -> Option<std::time::Instant> {
    // We use a static to track when the monitor was started
    use std::sync::OnceLock;
    static START_TIME: OnceLock<std::time::Instant> = OnceLock::new();
    Some(*START_TIME.get_or_init(std::time::Instant::now))
}

/// Collect current health metrics
pub fn collect_metrics() -> HealthMetrics {
    let uptime = get_start_time()
        .map(|start| start.elapsed().as_secs())
        .unwrap_or(0);

    HealthMetrics {
        memory_bytes: get_memory_usage(),
        thread_count: get_thread_count(),
        agent_log_emitter_agents: crate::claude_session::coord_register::agent_log_emitter_agents(),
        uptime_secs: uptime,
    }
}

/// Log health metrics
fn log_metrics(metrics: &HealthMetrics) {
    let memory_mb = metrics.memory_mb();
    let threads = metrics.thread_count;

    // Always log at debug level
    debug!(
        memory_mb = memory_mb,
        threads = threads,
        agent_log_emitter_agents = metrics.agent_log_emitter_agents,
        uptime_secs = metrics.uptime_secs,
        "Health check"
    );

    // Warn if thresholds are exceeded
    if memory_exceeds_warning(memory_mb) {
        warn!(
            memory_mb = memory_mb,
            threshold_mb = MEMORY_WARNING_THRESHOLD_MB,
            "Memory usage exceeds warning threshold - possible memory leak"
        );
    }

    if threads > THREAD_WARNING_THRESHOLD {
        // `top=` names WHAT the threads are, on the same line as how many —
        // `tokio-rt-worker=325` beside `threads=441` is the difference between
        // a leak hunt and a one-line diagnosis. Memoized read: the 30 s census
        // memo is what a 60 s loop consults, never a fresh walk.
        let census = thread_name_census_memoized();
        warn!(
            threads = threads,
            threshold = THREAD_WARNING_THRESHOLD,
            top = %census_top_field(census.as_ref(), LEAK_WARN_TOP_ROWS),
            "Thread count exceeds warning threshold - possible thread leak"
        );
    }
}

/// Start the health monitoring background task
pub fn start_health_monitor() {
    // Check if already running
    if MONITOR_RUNNING.swap(true, Ordering::SeqCst) {
        info!("Health monitor already running");
        return;
    }

    info!(
        "Starting health monitor (interval: {}s, memory_threshold: {}MB, thread_threshold: {}, \
         livez_probe_every: {}s, ui_thread_probe_timeout: {}ms)",
        HEALTH_CHECK_INTERVAL_SECS,
        MEMORY_WARNING_THRESHOLD_MB,
        THREAD_WARNING_THRESHOLD,
        SELF_PROBE_INTERVAL_SECS,
        UI_THREAD_PROBE_TIMEOUT_MS
    );

    // Everything below runs on DEDICATED OS THREADS, never tokio tasks — and
    // that is load-bearing, not incidental. These threads are the only things
    // that keep observing when the async runtime they watch is starved, which
    // is exactly the condition they exist to detect. Measured on 2026-08-08:
    // during a 25-minute wedge that silenced the entire HTTP surface, this
    // loop kept its cadence throughout. Never move any of them onto the
    // runtime they monitor.

    // The runtime-independent escape hatch. Started first so a stall in the
    // monitor threads themselves is still reported.
    start_wedge_watchdog();

    // TWO threads, not one. Item 4 (2026-08-24).
    //
    // Iteration 14 ran the metrics tick and the `/livez` probe on the same
    // loop, metrics first. `collect_metrics` walks process state and
    // `log_metrics` goes through the tracing subscriber — both can block when
    // the process is sick, and when they did, the probe below them simply
    // never ran. The watchdog then saw a stale probe stamp and reported
    // `health-monitor-thread-stalled` for an 11-minute outage whose actual
    // condition was `backend-wedged`, with `consecutive /livez failures`
    // stuck at 0.
    //
    // Splitting them means a stall in the metrics path costs metrics only:
    // the probe keeps its 5s cadence, the wedge detector keeps escalating, and
    // the watchdog can name what is actually wrong. Each loop stamps its own
    // liveness, so a stall in either is still *counted* rather than inferred.

    // ── The probe loop: the wedge detector, and nothing that can block it ──
    std::thread::spawn(|| {
        // `with_diagnostics`, not `default()`: the Phase-4 capture rig (and its
        // worker thread) is built HERE, at start, not on the first escalation —
        // see the constructor for why building it mid-incident can disable the
        // diagnostic permanently.
        let mut wedge = WedgeDetector::with_diagnostics(WedgeKind::Backend);
        // The SECOND rung rides the SAME thread and the SAME cadence on
        // purpose. A dedicated monitor thread for the UI probe would double
        // the thing whose survival is the entire point, and this loop is
        // already proved to keep its cadence through a wedge. It gets its own
        // eager diagnostics rig too — a UI-thread wedge is exactly as
        // undiagnosable after the fact as a backend one.
        let mut ui_wedge = WedgeDetector::with_diagnostics(WedgeKind::UiThread);
        let mut command_wedge = WedgeDetector::with_diagnostics(WedgeKind::Commands);
        let mut prober = LivezProber::new();
        // Phase 1 marker: the first WM_NULL round-trip the UI thread answers,
        // logged once with its latency — the figure that says how long the
        // main thread was unavailable after `.setup` returned.
        let mut ui_first_round_trip_logged = false;
        while MONITOR_RUNNING.load(Ordering::SeqCst) {
            std::thread::sleep(Duration::from_secs(SELF_PROBE_INTERVAL_SECS));
            if !MONITOR_RUNNING.load(Ordering::SeqCst) {
                break;
            }
            // The instant the probe STARTED, taken before it runs. A probe can
            // occupy the full `PROBE_HARD_DEADLINE_SECS`, so timing an incident
            // from the moment the probe RETURNED would discard up to 20s of the
            // outage on every incident — the same undercount Phase 3 exists to
            // remove, just smaller. Both rungs ride the same tick, so they
            // share this one timestamp.
            let probe_started = Instant::now();
            // `observe_livez` publishes the heartbeat, the failure count and
            // BACKEND_WEDGED *before* it writes the breadcrumb, captures the
            // census or logs, so a blocked subscriber can no longer erase the
            // evidence.
            wedge.observe_livez(prober.probe(), probe_started);

            // UNKNOWN (no cached HWND yet, non-Windows, a rejected
            // handle) never accumulates toward an escalation — but it is
            // not simply skipped either. `observe_unknown_at` releases an
            // already-latched wedge, because a latch is only honest while
            // something is still observing it: the raw skip this replaces
            // made the latch a ONE-WAY door, pinning `derived_status` at
            // `errored` and `close-request` at 503 for the rest of the
            // process's life if the probe went permanently UNKNOWN after
            // escalating.
            match ui_thread_pumping() {
                Some(sample) => {
                    if !sample.pumping {
                        debug!(
                            os_reports_hung = ?sample.os_reports_hung,
                            last_error = sample.last_error,
                            "UI-thread probe: no WM_NULL round-trip within \
                             {UI_THREAD_PROBE_TIMEOUT_MS}ms"
                        );
                    }
                    if sample.pumping && !ui_first_round_trip_logged {
                        ui_first_round_trip_logged = true;
                        log_first_ui_round_trip();
                    }
                    ui_wedge.observe_at(sample.pumping, probe_started);
                }
                None => ui_wedge.observe_unknown_at(probe_started),
            }

            look_at_commands(&mut command_wedge, command_lane::started(), probe_started);
        }
        info!("Health monitor livez probe stopped");
    });

    // ── The metrics loop: leak trends, on a coarse cadence ──
    std::thread::spawn(|| {
        while MONITOR_RUNNING.load(Ordering::SeqCst) {
            // Stamp BEFORE the work as well as after. A stamp published only
            // afterwards cannot distinguish "this loop is stuck inside
            // collect_metrics" from "this loop was never scheduled"; with
            // both, a stall anywhere in the tick is bounded by one interval.
            METRICS_HEARTBEAT_MS.store(monotonic_now_ms(), Ordering::SeqCst);
            let metrics = collect_metrics();
            log_metrics(&metrics);
            // glibc allocator: a reading every tick (served on `/health`),
            // `malloc_trim(0)` hourly, an INFO `allocator` line every 10 min.
            // A no-op off linux-gnu. Plan
            // `2026-11-11-runner-glibc-arena-retention-and-whole-log-tail` Phase 3.
            qontinui_runner_lib::malloc_tuning::on_metrics_tick(get_memory_usage);
            METRICS_HEARTBEAT_MS.store(monotonic_now_ms(), Ordering::SeqCst);

            let mut slept = 0;
            while slept < HEALTH_CHECK_INTERVAL_SECS && MONITOR_RUNNING.load(Ordering::SeqCst) {
                std::thread::sleep(Duration::from_secs(SELF_PROBE_INTERVAL_SECS));
                slept += SELF_PROBE_INTERVAL_SECS;
                // Sleeping is liveness too — otherwise a 60s interval with a
                // 180s stall threshold leaves only three ticks of margin.
                METRICS_HEARTBEAT_MS.store(monotonic_now_ms(), Ordering::SeqCst);
            }
        }

        info!("Health monitor stopped");
    });
}

/// Log the first successful UI-thread `WM_NULL` round-trip with its latency
/// from process start and from `.setup` returning.
///
/// An upper bound, not a measurement of the instant the loop resumed: the
/// monitor samples every `SELF_PROBE_INTERVAL_SECS` (5 s), and the `/livez`
/// probe runs first on the same tick and can hold it for up to
/// `PROBE_HARD_DEADLINE_SECS` (20 s), so the slack is up to 5 s + 20 s (+ the
/// 3 s round-trip timeout itself). It says when the monitor first SAW the loop
/// pumping.
fn log_first_ui_round_trip() {
    let since_start = process_elapsed();
    let since_start_ms = since_start.as_millis() as u64;
    match crate::boot_stage::reached_at(crate::boot_stage::BootStage::SetupComplete) {
        Some(setup) => {
            let after_setup_ms = since_start.saturating_sub(setup).as_millis() as u64;
            info!(
                since_process_start_ms = since_start_ms,
                after_setup_complete_ms = after_setup_ms,
                "First UI-thread WM_NULL round-trip: {since_start_ms} ms after process start, \
                 {after_setup_ms} ms after Tauri setup completed"
            );
        }
        None => info!(
            since_process_start_ms = since_start_ms,
            "First UI-thread WM_NULL round-trip: {since_start_ms} ms after process start \
             (Tauri setup has not completed)"
        ),
    }
}

/// Stop the health monitoring background task.
///
/// **Clears the wedge latches too, and that is not tidiness.** The atoms are
/// read by surfaces that outlive the monitor: `ui_error::native_ui_probe_verdict`
/// (→ every `derived_status` sink) and `mcp/ui_bridge/page.rs`'s
/// `event_loop_verdict` (→ the `close-request` 503). Leaving `UI_THREAD_WEDGED`
/// set with no thread left to ever clear it means those surfaces keep asserting
/// a wedge that nobody is observing any more — permanently, since only the
/// monitor's `Recovered` arm clears it. A stopped monitor knows nothing; the
/// honest state is UNKNOWN, which is what a cleared atom plus the
/// `is_running()` guard produces.
pub fn stop_health_monitor() {
    info!("Stopping health monitor");
    MONITOR_RUNNING.store(false, Ordering::SeqCst);
    WATCHDOG_STOP.store(true, Ordering::SeqCst);
    BACKEND_WEDGED.store(false, Ordering::SeqCst);
    NEVER_ANSWERED.store(false, Ordering::SeqCst);
    UI_THREAD_WEDGED.store(false, Ordering::SeqCst);
    COMMAND_THREAD_WEDGED.store(false, Ordering::SeqCst);
}

/// Check if the health monitor is running
pub fn is_running() -> bool {
    MONITOR_RUNNING.load(Ordering::SeqCst)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Serialises every test that STORES the process-global wedge atomics
    /// (`BACKEND_WEDGED`, `NEVER_ANSWERED`, `UI_THREAD_WEDGED`,
    /// `MONITOR_CONSECUTIVE_FAILURES`).
    /// Module-scoped on purpose: a `static` local to one test fn serialises
    /// nothing against a second test that writes the same atom, which is how
    /// `observe_publishes_the_failure_count_before_it_reports` read a `true`
    /// that `stopping_the_monitor_clears_the_wedge_latches` had just stored.
    static WEDGE_ATOMS_SERIAL: std::sync::Mutex<()> = std::sync::Mutex::new(());

    /// Pins the calibrated value (fit.md: 8 GiB) so a change to it is a
    /// deliberate re-calibration; the behaviour is pinned by the two below.
    #[test]
    fn memory_warning_threshold_is_the_calibrated_8_gib() {
        assert_eq!(MEMORY_WARNING_THRESHOLD_MB, 8192);
    }

    #[test]
    fn a_healthy_plateau_does_not_raise_the_memory_warning() {
        // The highest healthy plateau measured (3.6 GiB), rounded up.
        assert!(
            !memory_exceeds_warning(3_687),
            "a 3.6 GiB healthy runner warned"
        );
        // And the old 1 GiB threshold's territory is quiet too.
        assert!(!memory_exceeds_warning(1025));
        assert!(!memory_exceeds_warning(4 * 1024));
    }

    #[test]
    fn the_memory_warning_boundary_is_exclusive_at_8_gib() {
        assert!(
            !memory_exceeds_warning(8 * 1024),
            "exactly 8 GiB must not warn"
        );
        assert!(
            memory_exceeds_warning(8 * 1024 + 1),
            "8 GiB + 1 MiB must warn"
        );
    }

    /// The loop feeds the predicate `memory_mb()`, which truncates bytes to
    /// whole MiB: a byte count just under 8 GiB + 1 MiB must still read as
    /// 8 GiB and stay quiet, and 8 GiB + 1 MiB in bytes must warn.
    #[test]
    fn the_memory_warning_reads_bytes_through_memory_mb() {
        const GIB: u64 = 1024 * 1024 * 1024;
        let at = |memory_bytes| HealthMetrics {
            memory_bytes,
            thread_count: 0,
            agent_log_emitter_agents: 0,
            uptime_secs: 0,
        };
        assert!(!memory_exceeds_warning(
            at(8 * GIB + 1024 * 1024 - 1).memory_mb()
        ));
        assert!(memory_exceeds_warning(
            at(8 * GIB + 1024 * 1024).memory_mb()
        ));
    }

    // sysinfo's per-process introspection (memory + thread count) returns 0
    // on macOS CI runners because the runner process lacks the entitlement
    // to read its own /proc-equivalent. The functions still don't panic, so
    // the meaningful smoke-test on macOS is "doesn't crash"; quantitative
    // assertions are skipped.
    #[test]
    #[cfg_attr(target_os = "macos", ignore = "sysinfo returns 0 on macOS CI runners")]
    fn test_collect_metrics() {
        let metrics = collect_metrics();
        assert!(metrics.memory_bytes > 0);
        assert!(metrics.thread_count >= 1);
    }

    /// F7 regression (plan `2026-08-28-runner-thread-and-socket-leak-wedges-the-accept-path`): the
    /// statm parser must use field 2 (`resident`), not field 1 (`size`, virtual).
    /// The fixture's first field is ~46× its second, the ratio measured on the
    /// runner that logged `memory_mb=97893` for a 2.0 GB RSS.
    #[cfg(not(target_os = "windows"))]
    #[test]
    fn statm_parser_reads_resident_pages_not_virtual() {
        let line = "23898211 520321 12345 1 0 987654 0";
        assert_eq!(
            resident_bytes_from_statm(line, 4096),
            Some(520_321 * 4096),
            "field 2 (resident) times the page size is the RSS"
        );
        // The page size is a parameter, not a baked-in 4096.
        assert_eq!(
            resident_bytes_from_statm(line, 16384),
            Some(520_321 * 16384)
        );
        // A truncated or non-numeric line is unreadable, never a guessed value.
        assert_eq!(resident_bytes_from_statm("23898211", 4096), None);
        assert_eq!(resident_bytes_from_statm("23898211 lots", 4096), None);
        assert_eq!(resident_bytes_from_statm("", 4096), None);
    }

    // ---- The thread-reading memo (`2026-08-30-load-aware-spawn-admission-control`) ----
    //
    // Exercised through `memoized_reading`, which takes its slot, clock, TTL and
    // reader as arguments: a test can then COUNT snapshots, which is the only
    // property that matters here and the one an `Instant::now()`-driven,
    // process-global version could not express.

    // ---- The thread-NAME census memo and its projections (plan
    // `2026-09-21-runner-blocking-pool-ratchets-to-peak-because-transcript-tails-
    // rotate-every-idle-thread`, Phase 0) ----

    use qontinui_runner_lib::wedge_diagnostics::ThreadNameCount;

    fn census(rows: &[(&str, usize)]) -> ThreadNameCensus {
        ThreadNameCensus {
            total: rows.iter().map(|(_, n)| n).sum(),
            by_name: rows
                .iter()
                .map(|(name, count)| ThreadNameCount {
                    name: name.to_string(),
                    count: *count,
                })
                .collect(),
            session_threads: rows
                .iter()
                .filter(|(name, _)| name.starts_with("terminal-"))
                .map(|(_, n)| n)
                .sum(),
            holder_session_threads: 0,
            sampled_at: std::time::UNIX_EPOCH + Duration::from_secs(1_800_000_000),
        }
    }

    /// The generic memo serves a census the same way it serves a count: one
    /// walk inside the TTL, a second one past it, and an UNKNOWN never cached.
    #[test]
    fn the_census_memo_walks_once_per_ttl_and_never_caches_unknown() {
        let memo = std::sync::Mutex::new(None);
        let calls = Arc::new(AtomicU32::new(0));
        let counter = Arc::clone(&calls);
        let read = move || {
            let n = counter.fetch_add(1, Ordering::SeqCst);
            match n {
                0 => Some(census(&[("tokio-rt-worker", 325)])),
                1 => None,
                _ => Some(census(&[("app-rt", 16)])),
            }
        };
        let t0 = std::time::Instant::now();

        let first = memoized_reading(&memo, t0, THREAD_NAME_CENSUS_TTL, &read);
        assert_eq!(first.as_ref().map(|c| c.total), Some(325));
        let again = memoized_reading(
            &memo,
            t0 + THREAD_NAME_CENSUS_TTL - Duration::from_millis(1),
            THREAD_NAME_CENSUS_TTL,
            &read,
        );
        assert_eq!(again, first, "inside the TTL the same census is served");
        assert_eq!(calls.load(Ordering::SeqCst), 1, "one walk for two reads");

        // Past the TTL the reader fails (UNKNOWN): served as None, NOT cached,
        // and the next call walks again and gets the fresh census.
        let expired = t0 + THREAD_NAME_CENSUS_TTL;
        assert_eq!(
            memoized_reading(&memo, expired, THREAD_NAME_CENSUS_TTL, &read),
            None
        );
        let fresh = memoized_reading(&memo, expired, THREAD_NAME_CENSUS_TTL, &read);
        assert_eq!(fresh.map(|c| c.total), Some(16));
        assert_eq!(calls.load(Ordering::SeqCst), 3);
    }

    /// The wire shape `/health` serves: camelCase keys, RFC 3339 stamp, and an
    /// UNKNOWN census is `null` rather than `{ byName: [] }`.
    #[test]
    fn the_census_json_shape_is_pinned() {
        let c = census(&[("tokio-rt-worker", 325), ("terminal-reader-*", 19)]);
        let v = thread_name_census_to_json(&c);
        assert_eq!(v["total"], 344);
        assert_eq!(v["byName"][0]["name"], "tokio-rt-worker");
        assert_eq!(v["byName"][0]["count"], 325);
        assert_eq!(v["byName"][1]["name"], "terminal-reader-*");
        assert_eq!(v["byName"].as_array().map(Vec::len), Some(2));
        assert_eq!(v["sampledAt"], "2027-01-15T08:00:00+00:00");
        assert_eq!(v["sessionThreads"], 19);
        assert_eq!(v["holderSessionThreads"], 0);
        assert!(v.get("by_name").is_none(), "wire keys are camelCase");
    }

    /// `top=` carries the first three rows as `name=count`, and reads
    /// `unknown` for an UNKNOWN census — never an empty string, which would
    /// look like "no threads have names".
    #[test]
    fn the_leak_warn_top_field_names_three_rows_or_unknown() {
        let c = census(&[
            ("tokio-rt-worker", 325),
            ("notify-rs windows loop", 19),
            ("terminal-reader-*", 19),
            ("terminal-waiter-*", 19),
        ]);
        assert_eq!(
            census_top_field(Some(&c), LEAK_WARN_TOP_ROWS),
            "tokio-rt-worker=325,notify-rs windows loop=19,terminal-reader-*=19"
        );
        assert_eq!(
            census_top_field(Some(&census(&[("app-rt", 16)])), LEAK_WARN_TOP_ROWS),
            "app-rt=16"
        );
        assert_eq!(census_top_field(None, LEAK_WARN_TOP_ROWS), "unknown");
    }

    /// A counting reader: hands back `values[n]` for the nth call and records
    /// how many times it was asked. `usize::MAX` entries stand for an UNKNOWN
    /// (`None`) reading — a sensor failure, not a count.
    fn counting_reader(values: &[usize]) -> (impl Fn() -> Option<usize> + '_, Arc<AtomicU32>) {
        let calls = Arc::new(AtomicU32::new(0));
        let counter = Arc::clone(&calls);
        let read = move || {
            let n = counter.fetch_add(1, Ordering::SeqCst) as usize;
            let v = values[n.min(values.len() - 1)];
            (v != usize::MAX).then_some(v)
        };
        (read, calls)
    }

    /// Two reads inside the TTL take ONE snapshot, and the second one gets the
    /// first one's number.
    ///
    /// This is the whole point of the memo: `precheck_spawn` and `admit_spawn`
    /// are milliseconds apart on every spawn, and a burst of continuation
    /// admissions is tighter still.
    #[test]
    fn two_reads_inside_the_ttl_take_one_snapshot() {
        let memo = std::sync::Mutex::new(None);
        let (read, calls) = counting_reader(&[151, 999]);
        let t0 = std::time::Instant::now();

        assert_eq!(
            memoized_reading(&memo, t0, THREAD_READING_TTL, &read),
            Some(151)
        );
        assert_eq!(
            memoized_reading(
                &memo,
                t0 + THREAD_READING_TTL - Duration::from_millis(1),
                THREAD_READING_TTL,
                &read
            ),
            Some(151),
            "a read one millisecond inside the window must reuse the reading, \
             not take a second snapshot"
        );
        assert_eq!(
            calls.load(Ordering::SeqCst),
            1,
            "the system-wide thread walk must have happened exactly once"
        );
    }

    /// A read after the TTL takes a FRESH snapshot. A memo that never expired
    /// would be a guard reporting a machine's load at boot forever.
    ///
    /// The boundary is `elapsed < ttl`, so a read exactly ON the TTL is already
    /// expired — the same strictly-outside convention `resource_guard`'s verdict
    /// boundaries use, and for the same reason: an entry exactly at its TTL has
    /// lived its whole advertised life.
    #[test]
    fn a_read_after_the_ttl_takes_a_fresh_snapshot() {
        let memo = std::sync::Mutex::new(None);
        let (read, calls) = counting_reader(&[151, 540]);
        let t0 = std::time::Instant::now();

        assert_eq!(
            memoized_reading(&memo, t0, THREAD_READING_TTL, &read),
            Some(151)
        );
        assert_eq!(
            memoized_reading(&memo, t0 + THREAD_READING_TTL, THREAD_READING_TTL, &read),
            Some(540),
            "exactly at the TTL the entry has expired — take a new reading"
        );
        assert_eq!(calls.load(Ordering::SeqCst), 2);
    }

    /// An UNKNOWN reading is NOT cached: the very next call retries the sensor.
    ///
    /// Caching `None` would hold the lane's fail-open (i.e. not-guarding) state
    /// across a window in which the sensor had already recovered. The recovery
    /// must be visible on the next call, not a quarter second later — see
    /// [`memoized_reading`]'s doc for the full argument.
    #[test]
    fn an_unknown_reading_is_retried_rather_than_cached() {
        let memo = std::sync::Mutex::new(None);
        let (read, calls) = counting_reader(&[usize::MAX, 151]);
        let t0 = std::time::Instant::now();

        assert_eq!(
            memoized_reading(&memo, t0, THREAD_READING_TTL, &read),
            None,
            "an unreadable sensor is UNKNOWN, never a fabricated count"
        );
        // Same instant — well inside the TTL — and yet the sensor is asked
        // again, because nothing was stored.
        assert_eq!(
            memoized_reading(&memo, t0, THREAD_READING_TTL, &read),
            Some(151),
            "the recovery is visible immediately, not after the TTL"
        );
        assert_eq!(calls.load(Ordering::SeqCst), 2);
    }

    /// FAIL OPEN on a poisoned lock: a panic while the memo was held must not
    /// take the thread lane out of service.
    ///
    /// The lock is recovered with `into_inner` (the crate-wide idiom), so the
    /// call after the panic still answers — with the live entry if one is fresh,
    /// otherwise with a new reading. What it must never do is propagate the
    /// poison as a panic or invent a count.
    #[test]
    fn the_memo_is_fail_open_on_a_poisoned_lock() {
        let memo = std::sync::Mutex::new(None);
        let (read, calls) = counting_reader(&[151, 300]);
        let t0 = std::time::Instant::now();

        // Poison it deliberately, with nothing cached yet.
        let poisoner = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _held = memo.lock().unwrap();
            panic!("poison the memo");
        }));
        assert!(poisoner.is_err(), "the helper must actually have panicked");
        assert!(memo.is_poisoned(), "…and the mutex must be poisoned");

        // A poisoned, empty memo still takes a reading.
        assert_eq!(
            memoized_reading(&memo, t0, THREAD_READING_TTL, &read),
            Some(151),
            "a poisoned lock must not disable the lane"
        );
        // …and the entry it wrote is still served inside the window.
        assert_eq!(
            memoized_reading(&memo, t0, THREAD_READING_TTL, &read),
            Some(151)
        );
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }

    /// The process-global entry point is wired to the process-global slot and
    /// answers the same way the live sensor does.
    ///
    /// Deliberately weak on the VALUE (a CI box's thread count is not a
    /// constant): memoized and live agree about whether the sensor is readable
    /// at all, and a reading the entry point returned was stored in the
    /// process-global slot.
    ///
    /// It inspects the slot rather than timing a second call. Asserting that two
    /// calls return the same number races the 250 ms window on a loaded box: an
    /// entry is stamped with the caller's pre-read instant, so a slow read alone
    /// can expire it. What this pins without a clock: a `Some` reading leaves an
    /// entry that was live when the call began, and an entry stamped before the
    /// call began is the one the call was served (any later writer stamps an
    /// instant after this call's, because the entry was live for every earlier
    /// one). The memo's caching decisions are pinned, with an injected clock, by
    /// the tests above.
    #[test]
    fn the_memoized_entry_point_agrees_with_the_live_sensor() {
        let called_at = std::time::Instant::now();
        let memoized = thread_count_reading_memoized();
        if let Some(value) = memoized {
            let slot = thread_reading_memo()
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let entry = slot
                .as_ref()
                .expect("a reading the entry point returned is stored in the process-global slot");
            assert!(
                called_at.saturating_duration_since(entry.taken_at) < THREAD_READING_TTL,
                "the stored entry was live when the call began, or stamped since"
            );
            if entry.taken_at <= called_at {
                assert_eq!(
                    entry.value, value,
                    "an entry older than the call is the one it was served"
                );
            }
        }
        assert_eq!(
            memoized.is_some(),
            thread_count_reading().is_some(),
            "the memo must not change whether this sensor is readable"
        );
    }

    // ---- Phase 2: wedge escalation state machine ----
    //
    // Pure `step()` tests: no socket, no runtime, no clock. The thresholds are
    // the whole contract, so they get pinned rather than eyeballed.

    #[test]
    fn healthy_probes_never_escalate() {
        let mut d = WedgeDetector::answered();
        for _ in 0..100 {
            assert_eq!(d.step(true), WedgeAction::None);
        }
    }

    /// A fake clock: probe `n` of an incident lands `n × spacing` after the
    /// first. Threading the clock in is what keeps `step_at` testable without a
    /// runtime, a socket or a real clock now that it measures elapsed time.
    fn at(t0: Instant, spacing: Duration, n: u32) -> Instant {
        t0 + spacing * n
    }

    #[test]
    fn escalates_exactly_once_at_the_threshold() {
        let mut d = WedgeDetector::answered();
        let t0 = Instant::now();
        let tick = Duration::from_secs(SELF_PROBE_INTERVAL_SECS);
        for i in 1..WEDGE_FAILURE_THRESHOLD {
            assert_eq!(
                d.step_at(false, at(t0, tick, i - 1)),
                WedgeAction::None,
                "escalated too early"
            );
        }
        assert_eq!(
            d.step_at(false, at(t0, tick, WEDGE_FAILURE_THRESHOLD - 1)),
            WedgeAction::Escalate {
                consecutive_failures: WEDGE_FAILURE_THRESHOLD,
                unresponsive_for: tick * (WEDGE_FAILURE_THRESHOLD - 1),
            }
        );
        // Immediately after, it must go quiet rather than firing every probe.
        assert_eq!(
            d.step_at(false, at(t0, tick, WEDGE_FAILURE_THRESHOLD)),
            WedgeAction::None
        );
    }

    #[test]
    fn a_single_success_resets_the_streak() {
        // The failure count must be CONSECUTIVE. An intermittently-accepting
        // runner (the observed 401 -> TIMEOUT -> REFUSED -> 401 fingerprint)
        // must not accumulate scattered failures into a false wedge.
        let mut d = WedgeDetector::answered();
        for _ in 0..(WEDGE_FAILURE_THRESHOLD - 1) {
            d.step(false);
        }
        assert_eq!(d.step(true), WedgeAction::None);
        for _ in 0..(WEDGE_FAILURE_THRESHOLD - 1) {
            assert_eq!(d.step(false), WedgeAction::None, "streak did not reset");
        }
    }

    #[test]
    fn re_escalates_periodically_while_still_wedged() {
        let mut d = WedgeDetector::answered();
        for _ in 0..WEDGE_FAILURE_THRESHOLD {
            d.step(false);
        }
        let mut reescalations = 0;
        for _ in 0..(WEDGE_REESCALATION_EVERY * 2) {
            if matches!(d.step(false), WedgeAction::ReEscalate { .. }) {
                reescalations += 1;
            }
        }
        assert_eq!(reescalations, 2, "expected one reminder per period");
    }

    #[test]
    fn recovery_is_reported_only_if_we_had_escalated() {
        // Recovering from a sub-threshold blip is not an incident and must
        // not produce a "recovered" line for an outage nobody saw.
        let mut d = WedgeDetector::answered();
        let t0 = Instant::now();
        let tick = Duration::from_secs(SELF_PROBE_INTERVAL_SECS);
        d.step_at(false, t0);
        assert_eq!(d.step_at(true, at(t0, tick, 1)), WedgeAction::None);

        // A SECOND incident, starting well after the first. Its reported onset
        // must be its own — inheriting the first incident's `first_failure_at`
        // would report an outage that started minutes before it did.
        let t1 = at(t0, tick, 100);
        for i in 0..WEDGE_FAILURE_THRESHOLD {
            d.step_at(false, at(t1, tick, i));
        }
        assert_eq!(
            d.step_at(true, at(t1, tick, WEDGE_FAILURE_THRESHOLD)),
            WedgeAction::Recovered {
                was_failing_for: WEDGE_FAILURE_THRESHOLD,
                unresponsive_for: tick * WEDGE_FAILURE_THRESHOLD,
            },
            "recovery reported the wrong incident's onset"
        );
        // And the next healthy probe is silent again.
        assert_eq!(
            d.step_at(true, at(t1, tick, WEDGE_FAILURE_THRESHOLD + 1)),
            WedgeAction::None
        );
    }

    // ---- Phase 3 (2026-08-30): the reported elapsed must be MEASURED ----

    /// **The load-bearing Phase 3 test.** The old arithmetic was
    /// `consecutive_failures × SELF_PROBE_INTERVAL_SECS`, which assumes every
    /// probe cycle took exactly the nominal 5s. Under the load the watchdog
    /// exists to report on that is false — one probe can burn the full 20s
    /// `PROBE_HARD_DEADLINE_SECS` before the loop's own sleep and the sick
    /// box's scheduling delay — and the estimate degrades in the direction that
    /// HIDES the outage. A ~68-minute undercount was measured on 2026-08-30.
    ///
    /// Here the failures are spaced 90s apart, six times the nominal cadence.
    ///
    /// Neuter check: restore `consecutive_failures as u64 *
    /// SELF_PROBE_INTERVAL_SECS` and the reported figure collapses to 15s
    /// against a real 180s — this test fails on the equality AND on the
    /// explicit "strictly greater than the old estimate" assertion below.
    #[test]
    fn the_reported_elapsed_is_measured_not_multiplied() {
        let mut d = WedgeDetector::answered();
        let t0 = Instant::now();
        let spacing = Duration::from_secs(90);

        for i in 1..WEDGE_FAILURE_THRESHOLD {
            assert_eq!(d.step_at(false, at(t0, spacing, i - 1)), WedgeAction::None);
        }
        let action = d.step_at(false, at(t0, spacing, WEDGE_FAILURE_THRESHOLD - 1));

        let WedgeAction::Escalate {
            consecutive_failures,
            unresponsive_for,
        } = action
        else {
            panic!("expected an escalation, got {action:?}");
        };
        assert_eq!(consecutive_failures, WEDGE_FAILURE_THRESHOLD);
        assert_eq!(
            unresponsive_for,
            spacing * (WEDGE_FAILURE_THRESHOLD - 1),
            "the reported elapsed must be the real spacing between the first failed probe and \
             now, not a count multiplied by a nominal interval"
        );

        let old_arithmetic = consecutive_failures as u64 * SELF_PROBE_INTERVAL_SECS;
        assert!(
            unresponsive_for.as_secs() > old_arithmetic,
            "the reported {}s is not above the old {}s estimate — the nominal-interval \
             arithmetic is back",
            unresponsive_for.as_secs(),
            old_arithmetic
        );
    }

    /// Every re-escalation of a long wedge must keep measuring from the SAME
    /// onset. A figure re-derived per reminder would time the reminder cadence
    /// instead of the outage.
    #[test]
    fn re_escalations_keep_measuring_from_the_original_onset() {
        let mut d = WedgeDetector::answered();
        let t0 = Instant::now();
        let spacing = Duration::from_secs(30);

        let total = WEDGE_FAILURE_THRESHOLD + WEDGE_REESCALATION_EVERY;
        let mut seen = None;
        for i in 0..total {
            if let WedgeAction::ReEscalate {
                consecutive_failures,
                unresponsive_for,
            } = d.step_at(false, at(t0, spacing, i))
            {
                seen = Some((consecutive_failures, unresponsive_for));
            }
        }
        let (n, elapsed) = seen.expect("a re-escalation must have fired");
        assert_eq!(n, total);
        assert_eq!(
            elapsed,
            spacing * (total - 1),
            "the reminder re-derived its own elapsed instead of measuring from the incident's \
             first failed probe"
        );
    }

    /// The onset is captured at the FIRST failure and never moved, so a
    /// sub-threshold blip that later grows into a real wedge is timed from the
    /// blip — the moment `/livez` actually stopped answering.
    #[test]
    fn the_onset_is_the_first_failed_probe_not_the_threshold_crossing() {
        let mut d = WedgeDetector::answered();
        let t0 = Instant::now();
        let spacing = Duration::from_secs(45);
        for i in 1..WEDGE_FAILURE_THRESHOLD {
            d.step_at(false, at(t0, spacing, i - 1));
        }
        let action = d.step_at(false, at(t0, spacing, WEDGE_FAILURE_THRESHOLD - 1));
        assert!(
            matches!(
                action,
                WedgeAction::Escalate { unresponsive_for, .. }
                    if unresponsive_for == spacing * (WEDGE_FAILURE_THRESHOLD - 1)
            ),
            "the incident was timed from the escalation, not from its first failed probe: \
             {action:?}"
        );
    }

    /// A reversed clock (a coarse or injected `Instant` source) must degrade to
    /// zero, never panic. `Instant` subtraction panics on a reversed pair, and
    /// the detector must not be the thing that takes the process down.
    #[test]
    fn a_reversed_clock_degrades_to_zero_rather_than_panicking() {
        let mut d = WedgeDetector::answered();
        let t0 = Instant::now() + Duration::from_secs(600);
        d.step_at(false, t0);
        let action = d.step_at(true, t0 - Duration::from_secs(300));
        assert_eq!(action, WedgeAction::None);
    }

    // ---- 2026-11-04 Phase 2: a boot that has never answered is not a wedge ----
    //
    // Plan `2026-11-04-runner-wedge-detector-reads-a-boot-as-a-wedge-and-never-bound-is-silent`.
    // The literals below (60 s grace, 5 s probes, threshold 3) are the contract
    // the plan sized; they are spelled out rather than read from the constants
    // so a change to either constant has to change a test too.

    /// A backend detector at process start `t0`, as production builds it but
    /// with an injected clock.
    fn booting(t0: Instant) -> WedgeDetector {
        WedgeDetector {
            process_start: Some(t0),
            ..WedgeDetector::default()
        }
    }

    /// (a) Failures with no prior success escalate `never_bound` only once the
    /// 60 s boot grace has elapsed — never as `backend_wedged`, and only once.
    ///
    /// Mutation check: drop the `never_answered_grace_elapsed` term and the third failure
    /// (+15 s) reports instead of `None`; drop the `answered_once` gate in
    /// `step_at` and the third failure is a `backend_wedged` `Escalate`.
    #[test]
    fn before_any_answer_failures_report_never_answered_only_after_the_grace() {
        let t0 = Instant::now();
        let mut d = booting(t0);
        let secs = Duration::from_secs;

        // Probes at +5 s … +55 s all fail: past the threshold from +15 s, but
        // still inside the grace — a boot in progress, not an incident.
        for i in 1..=11u64 {
            assert_eq!(
                d.step_at(false, t0 + secs(5 * i)),
                WedgeAction::None,
                "reported at +{}s, inside the 60s boot grace",
                5 * i
            );
        }
        // +60 s: the grace has elapsed and 12 failures are on record.
        assert_eq!(
            d.step_at(false, t0 + secs(60)),
            WedgeAction::NeverAnswered {
                consecutive_failures: 12,
                unresponsive_for: secs(55),
                since_process_start: secs(60),
            }
        );
        // Latched: a boot that never binds gets ONE report, and never the
        // ordinary arm's escalate / re-escalate.
        for i in 13..=400u64 {
            assert_eq!(
                d.step_at(false, t0 + secs(5 * i)),
                WedgeAction::None,
                "a second report (or a backend_wedged escalation) at +{}s",
                5 * i
            );
        }
    }

    /// An upgrade successor waits for its predecessor (up to 120 s) before it
    /// boots. That wait must not spend the grace: with it over at +100 s, both
    /// arms stay silent until +160 s, and the report still counts from process
    /// start.
    #[test]
    fn a_successors_wait_for_its_predecessor_does_not_spend_the_grace() {
        let t0 = Instant::now();
        let secs = Duration::from_secs;
        let successor = || WedgeDetector {
            grace_start: Some(t0 + secs(100)),
            ..booting(t0)
        };

        let mut failing = successor();
        let mut unknown = successor();
        for at in (105..160).step_by(5) {
            let now = t0 + secs(at);
            assert_eq!(failing.step_at(false, now), WedgeAction::None, "at +{at}s");
            assert_eq!(unknown.step_unknown_at(now), WedgeAction::None, "at +{at}s");
        }
        assert_eq!(
            failing.step_at(false, t0 + secs(160)),
            WedgeAction::NeverAnswered {
                consecutive_failures: 12,
                unresponsive_for: secs(55),
                since_process_start: secs(160),
            }
        );
        assert!(matches!(
            unknown.step_unknown_at(t0 + secs(160)),
            WedgeAction::NeverAnsweredProbeUnknown { .. }
        ));
    }

    /// The boot wiring the arm depends on, pinned on the SOURCE because none of
    /// it can run in a unit test: an upgrade successor restarts the grace once
    /// its predecessor has exited, an inherited listener's port is recorded when
    /// it is adopted, and the pre-bind fault injection ships in `debug-hooks`
    /// builds only (a test build has `debug_assertions` on, so running it could
    /// not tell the two gates apart).
    #[test]
    fn the_boot_wiring_of_the_never_answered_arm_is_in_place() {
        let main = include_str!("main.rs").replace("\r\n", "\n");
        let after_wait = main
            .split("match runner_upgrade::cli::wait_for_predecessor_if_successor() {")
            .nth(1)
            .expect("the predecessor wait");
        let waited_arm = after_wait.split("Ok(false)").next().unwrap();
        assert!(waited_arm.contains("health_monitor::restart_never_answered_grace();"));
        let monitor = include_str!("health_monitor.rs");
        let grace = monitor
            .split("fn never_answered_grace_elapsed(")
            .nth(1)
            .and_then(|rest| rest.split("fn ").next())
            .expect("the grace check");
        assert!(
            grace.contains("NEVER_ANSWERED_GRACE_START.get()"),
            "the grace check no longer reads the restart it was given"
        );

        let hook = "fn test_pre_bind_delay() -> Option<std::time::Duration> {";
        assert_eq!(main.matches(hook).count(), 2);
        assert!(main.contains(&format!("#[cfg(feature = \"debug-hooks\")]\n{hook}")));
        assert!(main.contains(&format!(
            "#[cfg(not(feature = \"debug-hooks\"))]\n{hook}\n    None\n}}"
        )));

        let serve = include_str!("mcp_api/serve.rs").replace("\r\n", "\n");
        let adoption = serve
            .split("pub fn start_early_api_if_inherited() {")
            .nth(1)
            .and_then(|rest| rest.split("\n}\n").next())
            .expect("the early adoption");
        assert!(adoption.contains("set_bound_port(port);"));
    }

    /// The grace alone never reports: the ordinary 3-failure noise floor still
    /// applies after it.
    #[test]
    fn the_grace_does_not_report_below_the_failure_threshold() {
        let t0 = Instant::now();
        let mut d = booting(t0);
        let secs = Duration::from_secs;
        assert_eq!(d.step_at(false, t0 + secs(70)), WedgeAction::None);
        assert_eq!(d.step_at(false, t0 + secs(75)), WedgeAction::None);
        assert!(matches!(
            d.step_at(false, t0 + secs(80)),
            WedgeAction::NeverAnswered {
                consecutive_failures: 3,
                ..
            }
        ));
    }

    /// The breadcrumb token tells the two cases apart, names the boot stage,
    /// and says nothing about sessions or lost writes.
    #[test]
    fn the_never_answered_report_names_the_case_and_the_stage_only() {
        let never_bound = NeverAnsweredReport {
            probe_unknown: false,
            bound_port: None,
            boot_stage: crate::boot_stage::BootStage::ApiRouterBuild,
            since_process_start_secs: 75,
            consecutive_failures: 15,
        };
        assert_eq!(never_bound.reason(), "never_bound");
        let detail = never_bound.detail();
        assert!(
            detail.contains("has not bound 75s after process start"),
            "{detail}"
        );
        assert!(
            detail.contains("furthest boot stage reached: api_router_build"),
            "{detail}"
        );

        let bound = NeverAnsweredReport {
            bound_port: Some(9877),
            ..never_bound.clone()
        };
        assert_eq!(bound.reason(), "bound_never_answered");
        let detail_bound = bound.detail();
        assert!(detail_bound.contains("bound port 9877"), "{detail_bound}");
        assert!(
            detail_bound.contains("has not answered once"),
            "{detail_bound}"
        );
        // A listener held before the routes exist (an inherited one, answering
        // 503) blames the boot; a fully bound one does not.
        assert!(
            detail_bound.contains("has not installed the API routes yet"),
            "{detail_bound}"
        );
        let served = NeverAnsweredReport {
            boot_stage: crate::boot_stage::BootStage::ApiListenerBound,
            ..bound.clone()
        };
        assert!(
            !served.detail().contains("has not installed"),
            "{}",
            served.detail()
        );

        let unknown = NeverAnsweredReport {
            probe_unknown: true,
            ..never_bound.clone()
        };
        assert_eq!(unknown.reason(), "never_answered_probe_unknown");
        let detail_unknown = unknown.detail();
        assert!(
            detail_unknown.contains("could not be asked"),
            "{detail_unknown}"
        );
        assert!(
            detail_unknown.contains("the listener has not bound"),
            "{detail_unknown}"
        );

        for d in [&detail, &detail_bound, &detail_unknown] {
            let lower = d.to_lowercase();
            assert!(
                !lower.contains("session"),
                "claims sessions are affected: {d}"
            );
            assert!(!lower.contains("lost"), "claims writes are lost: {d}");
            assert!(!lower.contains("wedged"), "calls a boot a wedge: {d}");
            assert!(
                !lower.contains("waiting"),
                "a failed bind is not retried: {d}"
            );
        }
    }

    /// (b) `publish()` leaves `BACKEND_WEDGED` false before the first answer,
    /// so the watchdog writes no `backend-wedged` line for a boot — and sets it
    /// as before once `/livez` has answered.
    ///
    /// Mutation check: drop `&& self.answered_once`
    /// from `publish` and the first assertion fails.
    #[test]
    fn publish_never_flags_a_wedge_before_the_first_answer() {
        let _g = WEDGE_ATOMS_SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        BACKEND_WEDGED.store(false, Ordering::SeqCst);
        MONITOR_CONSECUTIVE_FAILURES.store(0, Ordering::SeqCst);

        let t0 = Instant::now();
        let mut d = booting(t0);
        // Five failures: past the threshold, so the ordinary arm would flag.
        for i in 1..=5u64 {
            d.step_at(false, t0 + Duration::from_secs(5 * i));
        }
        d.publish();
        assert!(
            !BACKEND_WEDGED.load(Ordering::SeqCst),
            "BACKEND_WEDGED set before /livez ever answered — the watchdog will write \
             `WATCHDOG backend-wedged` for a boot"
        );
        // The count is still published: it is true, and the watchdog's
        // heartbeat file reports it.
        assert_eq!(MONITOR_CONSECUTIVE_FAILURES.load(Ordering::SeqCst), 5);
        // What the watchdog thread itself would read this instant. The metrics
        // heartbeat is pinned fresh: this test is about the wedge flag, and the
        // metrics loop does not run in a unit test.
        let mut live = live_watchdog_sample();
        live.metrics_heartbeat_ms = live.now_ms;
        assert!(!live.backend_wedged);
        assert_eq!(
            WatchdogState::default().step(live),
            None,
            "the watchdog named a condition for a boot that has not bound"
        );

        // After a first answer the ordinary arm owns the flag again.
        d.step_at(true, t0 + Duration::from_secs(30));
        for i in 7..=9u64 {
            d.step_at(false, t0 + Duration::from_secs(5 * i));
        }
        d.publish();
        assert!(BACKEND_WEDGED.load(Ordering::SeqCst));

        BACKEND_WEDGED.store(false, Ordering::SeqCst);
        MONITOR_CONSECUTIVE_FAILURES.store(0, Ordering::SeqCst);
    }

    /// A runner that bound (`READY=1` sent) and never answers must still lose
    /// systemd's keepalive when a restart is safe, as it did before the
    /// never-answered arm took its failures away from `BACKEND_WEDGED`. Only
    /// past the grace, only while the probe is really failing, and never on an
    /// UNKNOWN.
    #[test]
    fn systemd_stops_keeping_alive_a_runner_that_never_answered() {
        use crate::sd_notify::{
            watchdog_decision, PublishedReadiness, ReadinessView, WatchdogDecision,
        };
        let _g = WEDGE_ATOMS_SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        BACKEND_WEDGED.store(false, Ordering::SeqCst);
        NEVER_ANSWERED.store(false, Ordering::SeqCst);

        let safe = ReadinessView::Published(PublishedReadiness {
            stamp: Instant::now(),
            safe_to_restart: true,
            reason: "idle".to_string(),
            source: "census",
        });
        let dir = tempfile::tempdir().unwrap();
        let mut feed = SdWatchdogFeed::default();
        let mut withheld = |d: &WedgeDetector| {
            d.publish();
            feed.tick_with(dir.path(), live_watchdog_sample(), |not_serving, fresh| {
                Some(watchdog_decision(not_serving, fresh, 0, &safe))
            });
            feed.last == Some(WatchdogDecision::Withhold)
        };

        let t0 = Instant::now();
        let secs = Duration::from_secs;
        let mut d = booting(t0);
        for i in 1..=11u64 {
            d.step_at(false, t0 + secs(5 * i));
            assert!(!withheld(&d), "withheld at +{}s, inside the grace", 5 * i);
        }
        d.step_at(false, t0 + secs(60));
        assert!(withheld(&d), "kept alive past the grace");
        assert!(!backend_wedged(), "a boot is still not a backend wedge");
        // The current verdict, not the one-shot report.
        d.step_at(false, t0 + secs(65));
        assert!(withheld(&d), "kept alive after the report fired");
        d.step_unknown_at(t0 + secs(70));
        assert!(!withheld(&d), "withheld on an UNKNOWN");
        d.step_at(false, t0 + secs(75));
        assert!(withheld(&d));
        d.step_at(true, t0 + secs(80));
        assert!(!withheld(&d), "withheld after an answer");

        let log = std::fs::read_to_string(wedge_incidents_path(dir.path())).unwrap();
        assert!(
            log.contains("backend_wedged=false, never_answered=true, probe heartbeat"),
            "{log}"
        );

        NEVER_ANSWERED.store(false, Ordering::SeqCst);
        MONITOR_CONSECUTIVE_FAILURES.store(0, Ordering::SeqCst);
    }

    /// Each probe verdict reaches the arm that owns it: UNKNOWN is neither the
    /// answer that ends the never-answered arm nor a failure.
    #[test]
    fn each_livez_observation_reaches_its_own_arm() {
        let _g = WEDGE_ATOMS_SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        let t0 = Instant::now();
        let mut d = booting(t0);
        let state = |d: &WedgeDetector| (d.answered_once, d.consecutive_failures);

        d.observe_livez(LivezObservation::Failed, t0);
        assert_eq!(state(&d), (false, 1));
        d.observe_livez(LivezObservation::Unknown, t0);
        assert_eq!(state(&d), (false, 1));
        d.observe_livez(LivezObservation::Answered, t0);
        assert_eq!(state(&d), (true, 0));

        BACKEND_WEDGED.store(false, Ordering::SeqCst);
        NEVER_ANSWERED.store(false, Ordering::SeqCst);
        MONITOR_CONSECUTIVE_FAILURES.store(0, Ordering::SeqCst);
    }

    /// A prober with no thread behind it could not ask, so it says UNKNOWN:
    /// not a failure (a wedge made of our own defect) and not an answer (which
    /// would end the never-answered arm for good).
    #[test]
    fn a_dead_livez_prober_observes_unknown() {
        let (req_tx, req_rx) = std::sync::mpsc::sync_channel::<()>(1);
        let (_res_tx, res_rx) = std::sync::mpsc::channel::<LivezObservation>();
        drop(req_rx);
        let mut prober = LivezProber {
            req_tx,
            res_rx,
            outstanding: false,
            alive: true,
        };
        // The probe that discovers the thread is gone, then one that knows.
        assert_eq!(prober.probe(), LivezObservation::Unknown);
        assert!(!prober.alive);
        assert_eq!(prober.probe(), LivezObservation::Unknown);
    }

    /// (c) A prior success keeps today's `backend_wedged` behaviour — no
    /// grace, the same threshold — even well inside what was the boot grace.
    #[test]
    fn after_a_first_answer_the_backend_wedged_arm_is_unchanged() {
        let t0 = Instant::now();
        let mut d = booting(t0);
        let secs = Duration::from_secs;
        assert_eq!(
            d.step_at(true, t0 + secs(5)),
            WedgeAction::FirstAnswer {
                since_process_start: secs(5),
                after_never_answered: false,
            }
        );
        // The first answer is reported once; the next healthy probe is silent.
        assert_eq!(d.step_at(true, t0 + secs(10)), WedgeAction::None);
        assert_eq!(d.step_at(false, t0 + secs(15)), WedgeAction::None);
        assert_eq!(d.step_at(false, t0 + secs(20)), WedgeAction::None);
        assert_eq!(
            d.step_at(false, t0 + secs(25)),
            WedgeAction::Escalate {
                consecutive_failures: 3,
                unresponsive_for: secs(10),
            },
            "+25s is inside the boot grace, but /livez has answered — this is a wedge"
        );
        assert_eq!(
            d.step_at(true, t0 + secs(30)),
            WedgeAction::Recovered {
                was_failing_for: 3,
                unresponsive_for: secs(15),
            }
        );
    }

    /// The `answered()` fixture the pre-existing backend tests use is the state
    /// a real first success leaves: the same sequence after it produces the
    /// same actions.
    #[test]
    fn answered_after_a_real_first_success_matches_a_stepped_one() {
        let t0 = Instant::now();
        let mut stepped = booting(t0);
        stepped.step_at(true, t0);
        let mut fixture = WedgeDetector::answered();
        let tick = Duration::from_secs(5);
        for i in 1..=(3 + 60 * 2) {
            let alive = i % 97 == 0;
            assert_eq!(
                stepped.step_at(alive, t0 + tick * i),
                fixture.step_at(alive, t0 + tick * i),
                "diverged at probe {i}"
            );
        }
    }

    /// A boot that was reported and then binds late announces its first answer
    /// as such, and from there is an ordinary detector.
    #[test]
    fn a_late_first_answer_after_the_report_ends_the_arm() {
        let t0 = Instant::now();
        let mut d = booting(t0);
        let secs = Duration::from_secs;
        for i in 1..=12u64 {
            d.step_at(false, t0 + secs(5 * i));
        }
        assert_eq!(
            d.step_at(true, t0 + secs(90)),
            WedgeAction::FirstAnswer {
                since_process_start: secs(90),
                after_never_answered: true,
            }
        );
        for i in 0..2u64 {
            assert_eq!(d.step_at(false, t0 + secs(95 + 5 * i)), WedgeAction::None);
        }
        assert!(matches!(
            d.step_at(false, t0 + secs(105)),
            WedgeAction::Escalate { .. }
        ));
    }

    /// The UI-thread rung has no never-answered arm (D4 rejected a boot grace
    /// for it): its first failures escalate exactly as before.
    #[test]
    fn the_ui_rung_has_no_boot_grace() {
        let t0 = Instant::now();
        let mut d = WedgeDetector {
            process_start: Some(t0),
            ..WedgeDetector::new(WedgeKind::UiThread)
        };
        let secs = Duration::from_secs;
        assert_eq!(d.step_at(false, t0 + secs(5)), WedgeAction::None);
        assert_eq!(d.step_at(false, t0 + secs(10)), WedgeAction::None);
        assert!(matches!(
            d.step_at(false, t0 + secs(15)),
            WedgeAction::Escalate { .. }
        ));
    }

    /// (d) The probe dials the port the listener BOUND, not the configured
    /// one — and before the bind it dials nothing and counts a failure, because
    /// the configured port may belong to another live process whose `200` would
    /// otherwise end the never-answered arm.
    #[test]
    fn the_livez_probe_dials_only_the_bound_port() {
        let _env_lock = crate::test_env::env_lock();
        let _env = crate::test_env::EnvVarRestore::capture(&["QONTINUI_PORT"]);
        let _bound = crate::mcp::types::BoundPortRestore::capture();

        std::env::set_var("QONTINUI_PORT", "9877");
        crate::mcp::types::set_bound_port(0);
        assert_eq!(
            livez_probe_url(),
            None,
            "before the bind the probe must not dial the configured port"
        );
        assert_eq!(
            probe_livez_blocking(),
            LivezObservation::Failed,
            "an unbound listener is not answering"
        );

        // The bind fell back off 9877 (held by another process): follow it.
        crate::mcp::types::set_bound_port(9878);
        assert_eq!(
            livez_probe_url().as_deref(),
            Some("http://127.0.0.1:9878/livez")
        );
    }

    /// M-a: a dead prober (every tick UNKNOWN) still gets a never-binding boot
    /// reported — once, after the grace, as `never_answered_probe_unknown` —
    /// and never before the grace.
    #[test]
    fn an_all_unknown_boot_is_reported_once_after_the_grace() {
        let t0 = Instant::now();
        let mut d = booting(t0);
        let secs = Duration::from_secs;
        for i in 1..=11u64 {
            assert_eq!(
                d.step_unknown_at(t0 + secs(5 * i)),
                WedgeAction::None,
                "reported at +{}s, inside the 60s grace",
                5 * i
            );
        }
        assert_eq!(
            d.step_unknown_at(t0 + secs(60)),
            WedgeAction::NeverAnsweredProbeUnknown {
                consecutive_failures: 0,
                unresponsive_for: Duration::ZERO,
                since_process_start: secs(60),
            }
        );
        assert!(!d.answered_once);
        // Latched: neither report fires again, whatever follows.
        for i in 13..=40u64 {
            assert_eq!(d.step_unknown_at(t0 + secs(5 * i)), WedgeAction::None);
        }
        for i in 41..=50u64 {
            assert_eq!(d.step_at(false, t0 + secs(5 * i)), WedgeAction::None);
        }
    }

    /// H1: an UNKNOWN probe before the first answer neither ends the
    /// never-answered arm nor resets its count — the report still fires once
    /// the grace has elapsed.
    #[test]
    fn an_unknown_probe_before_the_first_answer_is_not_an_answer() {
        let t0 = Instant::now();
        let mut d = booting(t0);
        let secs = Duration::from_secs;
        for i in 1..=11u64 {
            let now = t0 + secs(5 * i);
            if i % 4 == 0 {
                assert_eq!(d.step_unknown_at(now), WedgeAction::None);
            } else {
                assert_eq!(d.step_at(false, now), WedgeAction::None);
            }
        }
        assert!(!d.answered_once, "an UNKNOWN observation set answered_once");
        assert!(
            matches!(
                d.step_at(false, t0 + secs(60)),
                WedgeAction::NeverAnswered {
                    consecutive_failures: 10,
                    ..
                }
            ),
            "the never-answered report did not fire after the grace"
        );
    }

    /// An UNKNOWN tick that happens to land first after the grace does not
    /// relabel a boot whose failed ticks already met the threshold: the probe
    /// was asked and refused, so the report is `NeverAnswered`, not
    /// `NeverAnsweredProbeUnknown`.
    #[test]
    fn a_late_unknown_does_not_relabel_a_counted_never_answered_boot() {
        let t0 = Instant::now();
        let mut d = booting(t0);
        let secs = Duration::from_secs;
        for i in 1..=11u64 {
            assert_eq!(d.step_at(false, t0 + secs(5 * i)), WedgeAction::None);
        }
        assert!(
            matches!(
                d.step_unknown_at(t0 + secs(60)),
                WedgeAction::NeverAnswered {
                    consecutive_failures: 11,
                    ..
                }
            ),
            "a counted never-answered boot was relabelled probe-unknown"
        );
        // Latched either way.
        assert_eq!(d.step_at(false, t0 + secs(65)), WedgeAction::None);
        assert_eq!(d.step_unknown_at(t0 + secs(70)), WedgeAction::None);
    }

    // ---- Item 4: the detector must be able to report a wedge ----

    fn sample(now_ms: i64, monitor_ms: i64, wedged: bool) -> WatchdogSample {
        WatchdogSample {
            now_ms,
            monitor_heartbeat_ms: monitor_ms,
            // Default the metrics loop to the same liveness as the probe loop,
            // so the existing cases keep testing exactly what they tested.
            metrics_heartbeat_ms: monitor_ms,
            backend_wedged: wedged,
            never_answered: false,
            consecutive_failures: if wedged { 3 } else { 0 },
        }
    }

    /// Plan 2026-10-19 Phase 2b: the systemd keepalive trusts
    /// `backend_wedged` only while the probe heartbeat is fresh, and a probe
    /// thread that NEVER ticks reads stale once the allowance from the feed's
    /// first sample is spent (otherwise its keepalive would be unconditional).
    #[test]
    fn sd_heartbeat_freshness_bounds_a_never_started_probe_thread() {
        let stall_ms = WATCHDOG_MONITOR_STALL_SECS * 1000;
        // Ticking probe thread: fresh within the threshold, stale past it.
        assert!(sd_monitor_heartbeat_fresh(sample(10_000, 9_000, false), 1));
        assert!(!sd_monitor_heartbeat_fresh(
            sample(10_000 + stall_ms + 1_000, 10_000, false),
            1
        ));
        // Never ticked: fresh during the startup allowance, stale after it.
        assert!(sd_monitor_heartbeat_fresh(sample(5_000, 0, false), 1_000));
        assert!(!sd_monitor_heartbeat_fresh(
            sample(1_000 + stall_ms + 1_000, 0, false),
            1_000
        ));
    }

    /// Without `NOTIFY_SOCKET` (every test process, every desktop runner) the
    /// feed decides nothing and writes no incident line.
    #[test]
    fn sd_feed_is_inert_without_notify_socket() {
        if std::env::var_os(crate::sd_notify::NOTIFY_SOCKET_ENV).is_some() {
            return; // running under a notify-type service; not this case
        }
        let dir = tempfile::tempdir().unwrap();
        let mut feed = SdWatchdogFeed::default();
        feed.tick(dir.path(), sample(10_000, 9_000, true));
        assert_eq!(feed.last, None);
        assert!(!wedge_incidents_path(dir.path()).exists());
    }

    /// The `SD_WATCHDOG` record is written once per transition away from a
    /// healthy keepalive — not once per tick — and a return to healthy then a
    /// second withhold writes a second line.
    #[test]
    fn sd_feed_records_each_transition_away_from_healthy_once() {
        use crate::sd_notify::{KeepaliveReason, WatchdogDecision};
        let dir = tempfile::tempdir().unwrap();
        let mut feed = SdWatchdogFeed::default();
        let lines = |d: &Path| {
            std::fs::read_to_string(wedge_incidents_path(d))
                .unwrap_or_default()
                .lines()
                .filter(|l| l.contains("SD_WATCHDOG"))
                .map(str::to_string)
                .collect::<Vec<_>>()
        };
        let healthy = || Some(WatchdogDecision::Keepalive(KeepaliveReason::Healthy));
        let withhold = || Some(WatchdogDecision::Withhold);

        feed.tick_with(dir.path(), sample(10_000, 9_000, false), |_, _| healthy());
        assert!(lines(dir.path()).is_empty());

        feed.tick_with(dir.path(), sample(20_000, 19_000, true), |w, fresh| {
            assert!(
                w && fresh,
                "the feed hands the sample's wedge flag and freshness through"
            );
            withhold()
        });
        feed.tick_with(dir.path(), sample(35_000, 34_000, true), |_, _| withhold());
        let after_two = lines(dir.path());
        assert_eq!(after_two.len(), 1, "{after_two:?}");
        assert!(
            after_two[0].contains("WITHHOLDING WATCHDOG=1"),
            "{after_two:?}"
        );
        assert!(
            !after_two[0].contains("  "),
            "no run of spaces: {after_two:?}"
        );

        feed.tick_with(dir.path(), sample(50_000, 49_000, false), |_, _| healthy());
        feed.tick_with(dir.path(), sample(65_000, 64_000, true), |_, _| {
            Some(WatchdogDecision::Keepalive(KeepaliveReason::HostingWork))
        });
        let all = lines(dir.path());
        assert_eq!(all.len(), 2, "{all:?}");
        assert!(all[1].contains("a CI build is in flight"), "{all:?}");
    }

    /// Independent stamps, for the cases Item 4 introduced.
    fn sample2(
        now_ms: i64,
        probe_ms: i64,
        metrics_ms: i64,
        wedged: bool,
        failures: u32,
    ) -> WatchdogSample {
        WatchdogSample {
            now_ms,
            monitor_heartbeat_ms: probe_ms,
            metrics_heartbeat_ms: metrics_ms,
            backend_wedged: wedged,
            never_answered: false,
            consecutive_failures: failures,
        }
    }

    /// Saturate a tokio runtime — every worker AND every blocking thread — so
    /// nothing scheduled on it can run, then assert the watchdog still lands a
    /// breadcrumb on disk. This is the 2026-08-23 condition reproduced in
    /// miniature.
    #[test]
    fn the_watchdog_writes_a_breadcrumb_while_the_runtime_is_fully_parked() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let dir = tmp.path().to_path_buf();

        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .max_blocking_threads(2)
            .enable_all()
            .build()
            .expect("runtime");

        // Park the worker AND every blocking thread. One worker, not two: with
        // two, tokio may strand the second async parker in a queue with no
        // worker woken to run it. Each parker gets its OWN channel (no shared
        // mutex) and signals `entered` before it blocks, so the fixture is
        // established before we measure — never raced against task pickup.
        let (entered_tx, entered_rx) = std::sync::mpsc::channel::<()>();
        let mut releases = Vec::new();
        let (tx, rx) = std::sync::mpsc::channel::<()>();
        releases.push(tx);
        let etx = entered_tx.clone();
        rt.spawn(async move {
            let _ = etx.send(());
            let _ = rx.recv();
        });
        for _ in 0..2 {
            let (tx, rx) = std::sync::mpsc::channel::<()>();
            releases.push(tx);
            let etx = entered_tx.clone();
            rt.spawn_blocking(move || {
                let _ = etx.send(());
                let _ = rx.recv();
            });
        }
        drop(entered_tx);
        for _ in 0..3 {
            entered_rx
                .recv_timeout(Duration::from_secs(10))
                .expect("all three parkers must start");
        }

        // Prove the runtime really is parked: a trivial task must not finish.
        //
        // Measured with a std channel, NOT `tokio::time::timeout`: the time
        // driver is owned by the runtime's workers, so on a fully parked
        // runtime the timer itself never fires and `block_on` would hang
        // forever. Everything this test measures has to live outside the
        // runtime — which is the same property the watchdog itself relies on.
        let (probe_tx, probe_rx) = std::sync::mpsc::channel::<()>();
        rt.spawn(async move {
            let _ = probe_tx.send(());
        });
        assert!(
            probe_rx.recv_timeout(Duration::from_millis(750)).is_err(),
            "the runtime under test was not actually parked"
        );

        // Now start the watchdog — on its own OS thread, as production does.
        let stop = std::sync::Arc::new(AtomicBool::new(false));
        let now = chrono::Utc::now().timestamp_millis();
        start_wedge_watchdog_with(
            dir.clone(),
            Duration::from_millis(50),
            stop.clone(),
            move || sample(now, now, true),
        );

        let incidents = wedge_incidents_path(&dir);
        let heartbeat = watchdog_heartbeat_path(&dir);
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        while std::time::Instant::now() < deadline {
            if incidents.exists() && heartbeat.exists() {
                break;
            }
            std::thread::sleep(Duration::from_millis(25));
        }
        stop.store(true, Ordering::SeqCst);

        let body = std::fs::read_to_string(&incidents).unwrap_or_default();
        assert!(
            body.contains("backend-wedged"),
            "no breadcrumb reached disk while the runtime was parked; file was {body:?}"
        );
        assert!(
            heartbeat.exists(),
            "the watchdog heartbeat stamp was never written"
        );

        for tx in releases {
            let _ = tx.send(());
        }
    }

    /// The companion assertion — and the reason `std::thread::spawn` in
    /// `start_wedge_watchdog_with` is load-bearing rather than incidental.
    /// Hosting the same loop on the wedged runtime produces NOTHING, which is
    /// exactly what the old reporting path did.
    #[test]
    fn a_runtime_hosted_watchdog_would_be_silenced_by_the_wedge() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let dir = tmp.path().to_path_buf();

        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .max_blocking_threads(1)
            .enable_all()
            .build()
            .expect("runtime");

        let (entered_tx, entered_rx) = std::sync::mpsc::channel::<()>();
        let mut releases = Vec::new();
        {
            let (tx, rx) = std::sync::mpsc::channel::<()>();
            releases.push(tx);
            let etx = entered_tx.clone();
            rt.spawn(async move {
                let _ = etx.send(());
                let _ = rx.recv();
            });
        }
        {
            let (tx, rx) = std::sync::mpsc::channel::<()>();
            releases.push(tx);
            let etx = entered_tx.clone();
            rt.spawn_blocking(move || {
                let _ = etx.send(());
                let _ = rx.recv();
            });
        }
        drop(entered_tx);
        for _ in 0..2 {
            entered_rx
                .recv_timeout(Duration::from_secs(10))
                .expect("both parkers must start");
        }

        let stop = std::sync::Arc::new(AtomicBool::new(false));
        let now = chrono::Utc::now().timestamp_millis();
        let d = dir.clone();
        let s = stop.clone();
        rt.spawn_blocking(move || {
            watchdog_loop(d, Duration::from_millis(50), s, move || {
                sample(now, now, true)
            })
        });

        std::thread::sleep(Duration::from_millis(600));
        stop.store(true, Ordering::SeqCst);

        assert!(
            !wedge_incidents_path(&dir).exists(),
            "a runtime-hosted watchdog somehow reported — the wedge fixture is not wedging"
        );

        for tx in releases {
            let _ = tx.send(());
        }
    }

    /// A stalled MONITOR THREAD is itself an incident. This is the specific
    /// gap that produced zero evidence for the 2h45m freeze.
    #[test]
    fn a_stalled_monitor_thread_is_reported_even_when_it_says_healthy() {
        let mut w = WatchdogState::default();
        let t0 = 1_000_000_000_000i64;

        // Healthy and ticking → nothing.
        assert_eq!(w.step(sample(t0, t0, false)), None);

        // Monitor heartbeat goes stale while it still claims "not wedged".
        let later = t0 + (WATCHDOG_MONITOR_STALL_SECS + 1) * 1000;
        assert_eq!(
            w.step(sample(later, t0, false)),
            Some(WatchdogReason::MonitorStalled),
            "a monitor that stopped ticking must be reported on its own"
        );
    }

    /// Escalate once, then re-append on a bounded cadence — a multi-hour wedge
    /// must leave a trail, not a flood.
    #[test]
    fn watchdog_breadcrumbs_are_rate_limited_while_the_condition_persists() {
        let mut w = WatchdogState::default();
        let t0 = 1_000_000_000_000i64;

        assert_eq!(
            w.step(sample(t0, t0, true)),
            Some(WatchdogReason::BackendWedged),
            "the first observation must always be written"
        );
        // Every tick inside the repeat window is silent.
        let mut writes = 0;
        for i in 1..=(WATCHDOG_REPEAT_SECS / WATCHDOG_TICK_SECS as i64) {
            let t = t0 + i * WATCHDOG_TICK_SECS as i64 * 1000;
            if w.step(sample(t, t, true)).is_some() {
                writes += 1;
            }
        }
        assert_eq!(writes, 1, "exactly one reminder per repeat window");

        // Recovery clears the latch, so the next incident escalates again.
        let t = t0 + WATCHDOG_REPEAT_SECS * 1000 + 1000;
        assert_eq!(w.step(sample(t, t, false)), None);
        let t = t + 1000;
        assert_eq!(
            w.step(sample(t, t, true)),
            Some(WatchdogReason::BackendWedged)
        );
    }

    /// A monitor that has never ticked (heartbeat 0) is starting up, not
    /// stalled — the watchdog must not manufacture an incident at boot.
    #[test]
    fn a_never_started_monitor_is_not_a_stall() {
        let mut w = WatchdogState::default();
        let t0 = 1_000_000_000_000i64;
        assert_eq!(w.step(sample(t0, 0, false)), None);
    }

    // ---- Phase 4: the native message-loop rung ----
    //
    // Same state machine, second rung. These pin the two things that make the
    // rung trustworthy: it shares the backend rung's noise floor exactly, and
    // it cannot be confused with it in the durable record.

    #[test]
    fn ui_thread_rung_escalates_on_the_same_noise_floor() {
        // A modal dialog or a large repaint blocks the loop for a moment. The
        // 3-consecutive-sample threshold is what keeps that from being an
        // incident, and it must be the SAME threshold the backend rung uses —
        // one argument, one constant, one place to change it.
        let mut d = WedgeDetector::new(WedgeKind::UiThread);
        let t0 = Instant::now();
        let tick = Duration::from_secs(SELF_PROBE_INTERVAL_SECS);
        for i in 1..WEDGE_FAILURE_THRESHOLD {
            assert_eq!(
                d.step_at(false, at(t0, tick, i - 1)),
                WedgeAction::None,
                "escalated too early"
            );
        }
        assert_eq!(
            d.step_at(false, at(t0, tick, WEDGE_FAILURE_THRESHOLD - 1)),
            WedgeAction::Escalate {
                consecutive_failures: WEDGE_FAILURE_THRESHOLD,
                unresponsive_for: tick * (WEDGE_FAILURE_THRESHOLD - 1),
            }
        );
        assert_eq!(
            d.step_at(false, at(t0, tick, WEDGE_FAILURE_THRESHOLD)),
            WedgeAction::None
        );
    }

    #[test]
    fn one_pumping_sample_clears_the_ui_thread_streak() {
        // A UI thread that answers between two slow samples is busy, not hung.
        let mut d = WedgeDetector::new(WedgeKind::UiThread);
        for _ in 0..(WEDGE_FAILURE_THRESHOLD - 1) {
            d.step(false);
        }
        assert_eq!(d.step(true), WedgeAction::None);
        for _ in 0..(WEDGE_FAILURE_THRESHOLD - 1) {
            assert_eq!(d.step(false), WedgeAction::None, "streak did not reset");
        }
    }

    #[test]
    fn ui_thread_rung_reports_recovery_only_after_escalating() {
        let mut d = WedgeDetector::new(WedgeKind::UiThread);
        let t0 = Instant::now();
        let tick = Duration::from_secs(SELF_PROBE_INTERVAL_SECS);
        d.step_at(false, t0);
        assert_eq!(d.step_at(true, at(t0, tick, 1)), WedgeAction::None);
        for i in 0..WEDGE_FAILURE_THRESHOLD {
            d.step_at(false, at(t0, tick, 2 + i));
        }
        let action = d.step_at(true, at(t0, tick, 2 + WEDGE_FAILURE_THRESHOLD));
        assert!(
            matches!(
                action,
                WedgeAction::Recovered {
                    was_failing_for: WEDGE_FAILURE_THRESHOLD,
                    ..
                }
            ),
            "expected a Recovered action reporting the full failure streak: {action:?}"
        );
    }

    #[test]
    fn the_two_rungs_do_not_share_a_streak() {
        // One wedged surface must never escalate the other. They are separate
        // detectors over one type, and the 2026-08-19 incident is exactly the
        // case where one is failing while the other is perfectly healthy.
        let mut backend = WedgeDetector::answered();
        let mut ui = WedgeDetector::new(WedgeKind::UiThread);
        for _ in 0..(WEDGE_FAILURE_THRESHOLD * 3) {
            assert_eq!(backend.step(true), WedgeAction::None);
        }
        for _ in 1..WEDGE_FAILURE_THRESHOLD {
            assert_eq!(ui.step(false), WedgeAction::None);
        }
        assert!(matches!(ui.step(false), WedgeAction::Escalate { .. }));
        assert_eq!(backend.step(true), WedgeAction::None);
    }

    #[test]
    fn breadcrumb_reasons_are_distinct_and_stable() {
        // `wedge-incidents.log` is the record that survives the restart which
        // truncates `runner-lifecycle.log`. These tokens are its grep keys.
        assert_eq!(WedgeKind::Backend.breadcrumb_reason(), "backend_wedged");
        assert_eq!(WedgeKind::UiThread.breadcrumb_reason(), "ui_thread_wedged");
        assert_eq!(
            WedgeKind::Commands.breadcrumb_reason(),
            "command_thread_wedged"
        );
        for kind in [WedgeKind::Backend, WedgeKind::UiThread, WedgeKind::Commands] {
            // Or whoever counts the incidents counts each of them twice.
            assert!(!kind.recovered_reason().contains(kind.breadcrumb_reason()));
        }
    }

    #[test]
    fn a_command_that_holds_the_command_thread_is_a_failed_sample() {
        let running_for = |running_ms| {
            Some(RunningCommand {
                command: "terminal_session_list_history".to_string(),
                running_ms,
            })
        };
        assert!(commands_answering(None), "an idle command thread is fine");
        assert!(commands_answering(running_for(2_999).as_ref()));
        assert!(!commands_answering(running_for(3_000).as_ref()));
        let page_is_told_after = command_lane::HELD_UP.as_millis();
        assert_eq!(page_is_told_after, u128::from(UI_THREAD_PROBE_TIMEOUT_MS));
    }

    #[test]
    fn the_command_detector_follows_the_command_that_is_running() {
        let _g = WEDGE_ATOMS_SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        let mut detector = WedgeDetector::new(WedgeKind::Commands);
        detector.step(false);
        look_at_commands(&mut detector, None, Instant::now());
        assert_eq!(detector.consecutive_failures, 0, "no window, no commands");

        let (tell, told) = std::sync::mpsc::channel();
        command_lane::start(move |held_up| drop(tell.send(held_up.by)), || {});
        let lanes = command_lane::global();
        let (release, released) = std::sync::mpsc::channel::<()>();
        let slow = move |_: &str| released.recv().is_err();
        lanes.submit("slow".to_string(), slow, |_| {});
        lanes.submit("behind it".to_string(), |_| true, |_| {});
        std::thread::sleep(command_lane::HELD_UP + Duration::from_millis(200));
        assert!(told.try_recv().is_err(), "nobody has looked since");
        look_at_commands(&mut detector, Some(lanes), Instant::now());
        assert_eq!(detector.consecutive_failures, 1);
        let by = told.recv_timeout(Duration::from_secs(30));
        let by = by.expect("the page is told").expect("by whom");
        assert_eq!(by.command, "slow");
        drop(release);
        assert!(lanes.flush(Duration::from_secs(30)));
        look_at_commands(&mut detector, Some(lanes), Instant::now());
        assert_eq!(detector.consecutive_failures, 0);
    }

    /// `/health` and the heartbeat read it, and only while somebody looks.
    #[test]
    fn a_held_command_thread_is_published_while_the_monitor_runs() {
        let _g = WEDGE_ATOMS_SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        let was_running = MONITOR_RUNNING.swap(true, Ordering::SeqCst);
        let mut detector = WedgeDetector::new(WedgeKind::Commands);
        let mut read_after = |answered, looks| {
            // Not `observe`: it would write to this machine's incident log.
            for _ in 0..looks {
                detector.step(answered);
            }
            detector.publish();
            crate::ui_error::command_thread_wedged_now()
        };
        let below = WEDGE_FAILURE_THRESHOLD - 1;
        assert_eq!(read_after(false, below), Some(false));
        assert_eq!(read_after(false, 1), Some(true));
        assert!(!ui_thread_wedged(), "the window's flag is its own");
        assert_eq!(read_after(true, 1), Some(false));
        MONITOR_RUNNING.store(false, Ordering::SeqCst);
        assert_eq!(read_after(true, 1), None);
        MONITOR_RUNNING.store(was_running, Ordering::SeqCst);
    }

    /// Two notifications, the first as soon as a freeze is certain and the
    /// second when it has lasted for minutes, then the page's own line.
    #[test]
    fn a_freeze_is_announced_twice_and_called_over_once() {
        let started = Instant::now();
        let at = |second| started + Duration::from_secs(second);
        let steps = || (1..=200).map(|n| (n, n != 200));
        let told = |kind| {
            let mut detector = WedgeDetector::new(kind);
            steps()
                .filter_map(|(second, frozen)| {
                    let notice = detector.step_at(!frozen, at(second)).notice(kind)?;
                    Some((second, notice))
                })
                .collect::<Vec<_>>()
        };
        let lasted = Duration::from_secs;
        assert_eq!(
            told(WedgeKind::UiThread),
            [
                (3, FreezeNotice::Froze(lasted(2))),
                (63, FreezeNotice::StillFrozen(lasted(62))),
                (200, FreezeNotice::Over(lasted(199))),
            ]
        );
        assert_eq!(told(WedgeKind::Backend), []);
        assert_eq!(told(WedgeKind::Commands), []);
    }

    #[test]
    fn an_incident_is_written_down_when_it_begins_goes_on_and_ends() {
        for kind in [WedgeKind::Backend, WedgeKind::UiThread, WedgeKind::Commands] {
            let started = Instant::now();
            let at = |second| started + Duration::from_secs(second);
            // The backend rung before its first answer is the never-answered arm.
            let mut detector = WedgeDetector {
                answered_once: true,
                ..WedgeDetector::new(kind)
            };
            let mut lines: Vec<(u64, &str, String)> = Vec::new();
            for second in 1..=70 {
                let action = detector.step_at(second == 70, at(second));
                if let Some((reason, detail)) = action.incident(kind) {
                    lines.push((second, reason, detail));
                }
            }
            let written: Vec<_> = lines.iter().map(|(at, reason, _)| (*at, *reason)).collect();
            assert_eq!(
                written,
                [
                    (3, kind.breadcrumb_reason()),
                    (63, kind.breadcrumb_reason()),
                    (70, kind.recovered_reason()),
                ]
            );
            for ((_, _, detail), secs) in lines.iter().zip(["2s", "62s", "69s"]) {
                assert!(detail.contains(secs), "{detail}");
            }
        }
    }

    #[test]
    fn the_default_rung_is_the_backend_rung() {
        // `WedgeDetector::default()` predates the second rung; it must keep
        // meaning what its existing call sites and tests mean.
        assert_eq!(WedgeDetector::default().kind, WedgeKind::Backend);
    }

    #[test]
    fn the_probes_cannot_dominate_the_sample_cadence() {
        // The predecessor of this test asserted only `3000 < 5000` while its
        // comment claimed the probe "does not stretch the cadence of the loop
        // it rides on". Those are different statements, and the second is the
        // one that matters: the loop's real inter-sample gap is the sleep PLUS
        // both probes, so a timeout under the interval bounds nothing on its
        // own. Assert the property the comment claims.
        assert!(
            (UI_THREAD_PROBE_TIMEOUT_MS as u64) < SELF_PROBE_INTERVAL_SECS * 1_000,
            "ui-thread probe timeout {UI_THREAD_PROBE_TIMEOUT_MS}ms is not under the \
             {SELF_PROBE_INTERVAL_SECS}s sample interval"
        );

        // Worst case per iteration: sleep + a /livez probe that burns its full
        // timeout + a UI probe that burns its full timeout.
        let worst_case_gap_ms = SELF_PROBE_INTERVAL_SECS * 1_000
            + SELF_PROBE_TIMEOUT_SECS * 1_000
            + UI_THREAD_PROBE_TIMEOUT_MS as u64;
        assert!(
            worst_case_gap_ms <= 3 * SELF_PROBE_INTERVAL_SECS * 1_000,
            "the worst-case inter-sample gap is {worst_case_gap_ms}ms — over 3x the nominal \
             {SELF_PROBE_INTERVAL_SECS}s cadence, so the clock behind every reported \
             duration has drifted from the constant that names it"
        );
    }

    #[test]
    fn an_unknown_probe_releases_a_latched_wedge_but_is_not_a_recovery() {
        // FINDING 6(a). `observe()` runs only for a REAL sample, so before
        // `step_unknown` a rung that escalated and then lost its probe could
        // never reach the `Recovered` arm again: `derived_status` stayed
        // pinned `errored` and `close-request` answered 503 for the rest of
        // the process's life, even after the loop came back.
        let mut d = WedgeDetector::new(WedgeKind::UiThread);
        for _ in 0..WEDGE_FAILURE_THRESHOLD {
            d.step(false);
        }
        assert!(d.escalated, "precondition: the rung is latched");

        let action = d.step_unknown();
        assert!(
            matches!(
                action,
                WedgeAction::LatchReleasedUnknown {
                    was_failing_for: WEDGE_FAILURE_THRESHOLD,
                    ..
                }
            ),
            "an UNKNOWN sample must release the latch for want of evidence: {action:?}"
        );
        assert!(!d.escalated, "the latch must be gone");
        assert_eq!(d.consecutive_failures, 0);

        // …and it is DISTINCT from a recovery, which is a positive
        // observation. Collapsing the two would report an outage as having
        // ended when nothing was seen at all.
        assert!(
            !matches!(action, WedgeAction::Recovered { .. }),
            "a latch release must never be reported as a recovery: {action:?}"
        );
    }

    #[test]
    fn unknown_never_escalates_and_never_manufactures_a_release() {
        // The other half of the contract: UNKNOWN must not accumulate toward
        // an escalation (that is how a non-Windows build, UNKNOWN forever,
        // would otherwise declare a permanent hang), and on a rung that never
        // latched it must be silent.
        let mut d = WedgeDetector::new(WedgeKind::UiThread);
        for _ in 0..(WEDGE_FAILURE_THRESHOLD * 10) {
            assert_eq!(d.step_unknown(), WedgeAction::None);
        }
        assert!(!d.escalated);

        // Sub-threshold failures followed by UNKNOWN: the streak is dropped,
        // silently, because nothing was ever escalated.
        for _ in 0..(WEDGE_FAILURE_THRESHOLD - 1) {
            d.step(false);
        }
        assert_eq!(d.step_unknown(), WedgeAction::None);
        assert_eq!(d.consecutive_failures, 0);
    }

    #[test]
    fn an_unknown_release_resets_the_onset_for_the_next_incident() {
        // The latch-release path must reset `first_failure_at` exactly like
        // `step_at`'s recovery arm does — otherwise a rung that escalates,
        // goes UNKNOWN, and later fails again would report the SECOND
        // incident's duration measured from the FIRST incident's onset.
        let mut d = WedgeDetector::new(WedgeKind::UiThread);
        let t0 = Instant::now();
        let tick = Duration::from_secs(SELF_PROBE_INTERVAL_SECS);
        for i in 0..WEDGE_FAILURE_THRESHOLD {
            d.step_at(false, at(t0, tick, i));
        }
        assert!(d.escalated, "precondition: the rung is latched");
        d.step_unknown_at(at(t0, tick, WEDGE_FAILURE_THRESHOLD));
        assert!(d.first_failure_at.is_none(), "the onset must be cleared");

        // A fresh incident, starting well after the release, must report its
        // OWN onset rather than the first incident's.
        let second_t0 = at(t0, tick, WEDGE_FAILURE_THRESHOLD + 100);
        for i in 1..WEDGE_FAILURE_THRESHOLD {
            d.step_at(false, at(second_t0, tick, i - 1));
        }
        let action = d.step_at(false, at(second_t0, tick, WEDGE_FAILURE_THRESHOLD - 1));
        assert!(
            matches!(
                action,
                WedgeAction::Escalate { unresponsive_for, .. }
                    if unresponsive_for == tick * (WEDGE_FAILURE_THRESHOLD - 1)
            ),
            "the second incident inherited the first incident's onset: {action:?}"
        );
    }

    #[test]
    fn stopping_the_monitor_clears_the_wedge_latches() {
        // FINDING 6(b). `stop_health_monitor` cleared `MONITOR_RUNNING` and
        // left the atoms set, so `event_loop_verdict()` answered
        // `Wedged("wedge_detector_latched")` off a DEAD monitor — refusing
        // every close forever — while `/health`, which additionally checks
        // `is_running()`, correctly reported UNKNOWN. Two readers, two
        // answers, one atom.
        let _g = WEDGE_ATOMS_SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        let was_running = is_running();
        BACKEND_WEDGED.store(true, Ordering::SeqCst);
        NEVER_ANSWERED.store(true, Ordering::SeqCst);
        UI_THREAD_WEDGED.store(true, Ordering::SeqCst);
        COMMAND_THREAD_WEDGED.store(true, Ordering::SeqCst);
        assert!(backend_wedged() && ui_thread_wedged(), "precondition");

        stop_health_monitor();

        assert!(
            !ui_thread_wedged(),
            "a stopped monitor must not keep asserting a UI-thread wedge nobody is watching"
        );
        assert!(!backend_wedged(), "same for the backend rung");
        assert!(!command_thread_wedged(), "same for the command rung");
        assert!(
            !NEVER_ANSWERED.load(Ordering::SeqCst),
            "same for the never-answered verdict"
        );
        MONITOR_RUNNING.store(was_running, Ordering::SeqCst);
    }

    #[test]
    fn ui_thread_detection_latency_stays_in_the_tens_of_seconds() {
        // Worst case is threshold x (sleep + probe timeout): the probe runs
        // after the sleep, and a hung loop costs the full timeout unless
        // SMTO_ABORTIFHUNG short-circuits it (which is the common case, and
        // faster). Guard the arithmetic so a later constant bump cannot
        // quietly restore a coarse clock — there is no other detector for
        // this failure to fall back on.
        let worst_case_secs = WEDGE_FAILURE_THRESHOLD as u64
            * (SELF_PROBE_INTERVAL_SECS + (UI_THREAD_PROBE_TIMEOUT_MS as u64).div_ceil(1_000));
        assert!(
            worst_case_secs <= 30,
            "ui-thread wedge detection latency regressed to {worst_case_secs}s"
        );
    }

    /// The heartbeat stamps must come off a monotonic clock, and `0` must stay
    /// reserved for "never ticked" — otherwise a stamp published in the first
    /// millisecond of the process is indistinguishable from a thread that never
    /// started, and the watchdog treats a live loop as not-yet-running.
    #[test]
    fn the_heartbeat_clock_is_monotonic_and_never_zero() {
        let a = monotonic_now_ms();
        let b = monotonic_now_ms();
        assert!(
            a >= 1,
            "a live stamp must never collide with the 0 sentinel"
        );
        assert!(b >= a, "the heartbeat clock went backwards");
    }

    /// Source-level invariant: no heartbeat stamp may be a wall-clock read.
    /// `chrono::Utc::now()` survives in this file only for the RFC3339
    /// timestamps written into the breadcrumb FILES, which are for human
    /// correlation and are never differenced.
    #[test]
    fn no_heartbeat_stamp_is_taken_from_the_wall_clock() {
        // The needles are assembled at COMPILE time from halves, so the lines
        // of this test do not themselves contain either full needle. Spelling
        // them out inline made the test trip on its own assertion the moment
        // rustfmt reflowed it onto a single line — a source-scanning test that
        // depends on its own formatting is a false alarm waiting to happen.
        let store_needle = concat!("HEARTBEAT_MS", ".store");
        let wall_needle = concat!("chrono::Utc", "::now");
        let src = include_str!("health_monitor.rs");
        for line in src.lines() {
            let l = line.trim();
            if l.starts_with("//") {
                continue;
            }
            assert!(
                !(l.contains(store_needle) && l.contains(wall_needle)),
                "a heartbeat stamp went back to the wall clock — an NTP step or a \
                 suspend/resume then distorts every age the watchdog reports: {l}"
            );
        }
    }

    #[test]
    fn detection_latency_stays_under_a_minute() {
        // The point of the phase is that an outage surfaces in seconds, not
        // the 7 hours the 2026-08-08 incident took. Guard the arithmetic so a
        // later interval bump cannot quietly restore a coarse clock.
        let latency = WEDGE_FAILURE_THRESHOLD as u64 * SELF_PROBE_INTERVAL_SECS;
        assert!(
            latency <= 60,
            "wedge detection latency regressed to {latency}s"
        );
    }

    // ---- Item 4 (2026-08-24): the watchdog must name the RIGHT thing ----
    //
    // The dedicated-thread watchdog worked — it wrote incidents through three
    // fully parked runtimes. What it could not do was tell the truth: every
    // incident read `health-monitor-thread-stalled`, the `backend-wedged` arm
    // never fired, and `consecutive /livez failures` read 0 through an
    // 11-minute outage. These pin the repair.

    /// **The load-bearing test for Item 4.** A live probe thread reporting a
    /// wedge must produce `backend-wedged` — not a monitor stall — even while
    /// the METRICS loop is stalled, which is the shape the outage actually had.
    ///
    /// Neuter check: restore the single-stamp precedence (drop
    /// `metrics_heartbeat_ms` and derive `monitor_stalled` from the metrics
    /// tick) and this test fails with `MonitorStalled`.
    #[test]
    fn a_wedge_is_named_backend_wedged_even_when_the_metrics_loop_is_stalled() {
        let mut w = WatchdogState::default();
        let t0 = 1_000_000_000_000i64;
        let now = t0 + (WATCHDOG_MONITOR_STALL_SECS + 60) * 1000;

        // Probe thread ticking (fresh), metrics loop long dead, backend wedged.
        let got = w.step(sample2(now, now - 3_000, t0, true, 7));
        assert_eq!(
            got,
            Some(WatchdogReason::BackendWedged),
            "a live probe thread reporting a wedge must be named backend-wedged; reporting a \
             monitor stall here is the exact mislabel that hid an 11-minute outage"
        );
    }

    /// A stalled metrics loop is its own condition — reported, but never at the
    /// cost of hiding a wedge, and never mislabelled as a dead detector.
    #[test]
    fn a_stalled_metrics_loop_is_reported_as_its_own_condition() {
        let mut w = WatchdogState::default();
        let t0 = 1_000_000_000_000i64;
        let now = t0 + (WATCHDOG_MONITOR_STALL_SECS + 60) * 1000;

        // Probe thread fresh, backend healthy, metrics loop stalled.
        assert_eq!(
            w.step(sample2(now, now - 3_000, t0, false, 0)),
            Some(WatchdogReason::HealthMetricsStalled)
        );
        assert_eq!(
            WatchdogReason::HealthMetricsStalled.as_str(),
            "health-metrics-thread-stalled"
        );
    }

    /// A dead PROBE thread still outranks everything: its wedge flag is stale
    /// by definition, so the watchdog must not repeat it as fact.
    #[test]
    fn a_stalled_probe_thread_still_outranks_a_stale_wedge_flag() {
        let mut w = WatchdogState::default();
        let t0 = 1_000_000_000_000i64;
        let now = t0 + (WATCHDOG_MONITOR_STALL_SECS + 60) * 1000;
        assert_eq!(
            w.step(sample2(now, t0, now - 3_000, true, 9)),
            Some(WatchdogReason::MonitorStalled)
        );
    }

    /// The failure count and the wedge flag must be published by `observe`
    /// BEFORE it reaches any tracing call. Iteration 14 published them after,
    /// which is why the outage reported `consecutive /livez failures 0`.
    ///
    /// Neuter check: move `self.publish()` to the end of `observe` and this
    /// test fails on the first assertion.
    #[test]
    fn observe_publishes_the_failure_count_before_it_reports() {
        // Serialise: these are process-global atomics.
        let _g = WEDGE_ATOMS_SERIAL.lock().unwrap_or_else(|e| e.into_inner());

        MONITOR_CONSECUTIVE_FAILURES.store(0, Ordering::SeqCst);
        BACKEND_WEDGED.store(false, Ordering::SeqCst);

        let mut d = WedgeDetector::answered();
        // One sub-threshold failure: no escalation, no tracing — but the count
        // must already be visible to the watchdog.
        d.observe(false);
        assert_eq!(
            MONITOR_CONSECUTIVE_FAILURES.load(Ordering::SeqCst),
            1,
            "the failure count was not published — the watchdog would read 0 through a real \
             outage, exactly as it did"
        );
        assert!(
            !BACKEND_WEDGED.load(Ordering::SeqCst),
            "one failure is below the threshold and must not set the wedge flag"
        );
        assert!(
            MONITOR_HEARTBEAT_MS.load(Ordering::SeqCst) > 0,
            "the probe heartbeat was not published"
        );

        // Cross the threshold with the PURE half, then publish. Driving
        // `observe` here would append a real line to the operator's
        // `wedge-incidents.log`; the property under test is that `publish`
        // sets the flag, and `observe` calls `publish` before it reports —
        // asserted above.
        for _ in 1..WEDGE_FAILURE_THRESHOLD {
            d.step(false);
        }
        d.publish();
        assert_eq!(
            MONITOR_CONSECUTIVE_FAILURES.load(Ordering::SeqCst),
            WEDGE_FAILURE_THRESHOLD
        );
        assert!(
            BACKEND_WEDGED.load(Ordering::SeqCst),
            "the wedge flag was not published — the watchdog can never name backend-wedged"
        );

        // And recovery clears it.
        d.step(true);
        d.publish();
        assert!(!BACKEND_WEDGED.load(Ordering::SeqCst));
        assert_eq!(MONITOR_CONSECUTIVE_FAILURES.load(Ordering::SeqCst), 0);

        BACKEND_WEDGED.store(false, Ordering::SeqCst);
        MONITOR_CONSECUTIVE_FAILURES.store(0, Ordering::SeqCst);
    }

    /// The probe loop must survive a probe that never returns. Without this,
    /// a stuck probe freezes `consecutive_failures` at whatever it was — which
    /// is how an outage was recorded with `consecutive /livez failures 0` and
    /// no `backend-wedged` line.
    ///
    /// Measured with a std channel on the test thread: no runtime is involved
    /// at all, so a regression fails instead of hanging.
    ///
    /// Neuter check: raise `PROBE_HARD_DEADLINE_SECS` past the assertion
    /// window (or call `probe_livez_blocking` directly from the loop) and this
    /// test fails.
    #[test]
    fn a_probe_that_never_returns_is_bounded_and_reads_as_a_failure() {
        use std::sync::mpsc::{RecvTimeoutError, TryRecvError};

        // The production `LivezProber::probe` shape, driven with a short
        // deadline so the test does not wait out the real 20s. Everything is
        // measured on the test thread with std channels — no runtime is
        // involved, so a regression FAILS rather than hangs.
        let (req_tx, req_rx) = std::sync::mpsc::sync_channel::<()>(1);
        let (res_tx, res_rx) = std::sync::mpsc::channel::<bool>();
        let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
        std::thread::spawn(move || {
            while req_rx.recv().is_ok() {
                let _ = release_rx.recv(); // a probe that never answers
                if res_tx.send(true).is_err() {
                    break;
                }
            }
        });

        let short = Duration::from_millis(300);
        let mut outstanding = false;
        let mut verdicts = Vec::new();
        let started = std::time::Instant::now();

        // Three consecutive ticks against a prober that never answers. The
        // FIRST costs the deadline; every later one must be instant, because a
        // detector that re-waits per tick falls behind the outage it is timing.
        for _ in 0..3 {
            if outstanding {
                match res_rx.try_recv() {
                    Ok(_late) => outstanding = false,
                    Err(TryRecvError::Empty) => {
                        verdicts.push(false);
                        continue;
                    }
                    Err(TryRecvError::Disconnected) => break,
                }
            }
            let _ = req_tx.try_send(());
            match res_rx.recv_timeout(short) {
                Ok(alive) => verdicts.push(alive),
                Err(RecvTimeoutError::Timeout) => {
                    outstanding = true;
                    verdicts.push(false);
                }
                Err(RecvTimeoutError::Disconnected) => break,
            }
        }

        assert_eq!(
            verdicts,
            vec![false, false, false],
            "an unanswered probe must read as a FAILURE every tick — otherwise \
             consecutive_failures freezes and the watchdog can never name backend-wedged, \
             which is exactly what an 11-minute outage recorded"
        );
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "the probe loop re-waited the full deadline on every tick ({:?}) — it must give up \
             once and then report immediately",
            started.elapsed()
        );
        let _ = release_tx.send(());

        // The per-probe deadline must sit well inside the stall window, or a
        // bounded probe still presents as a stalled thread.
        assert!(
            (PROBE_HARD_DEADLINE_SECS as i64) < WATCHDOG_MONITOR_STALL_SECS,
            "the per-probe deadline must be well inside the monitor-stall window"
        );
    }

    /// **The Phase-4 rig must exist before the wedge does — for BOTH rungs.**
    ///
    /// Built lazily on the first escalation, it was constructed *during* thread
    /// exhaustion — and a failed `std::thread::Builder::spawn` there sets
    /// `BoundedCapturer`'s `alive = false` with no retry, disabling the capture
    /// for the life of the process at precisely the moment it is needed. A
    /// source-level invariant is the cheapest guard, and the same shape the
    /// probe/metrics split below already uses: the production probe loop must
    /// construct EACH detector with `with_diagnostics(..)`, never `default()`.
    #[test]
    #[expect(
        clippy::string_slice,
        reason = "legacy str byte slice — migrate to str::get / char_indices / str_utils::truncate_str; plan 2026-09-14-runner-str-byte-slice-class-has-no-lint-gate"
    )]
    fn the_probe_loop_builds_its_diagnostics_rig_at_start() {
        let src = include_str!("health_monitor.rs");
        let body = src
            .split("pub fn start_health_monitor()")
            .nth(1)
            .expect("start_health_monitor must exist");
        // Production code only: every test below drives `WedgeDetector::default()`
        // on purpose, and that is the property the second assertion protects, not
        // one it should trip over.
        let body = &body[..body.find("#[cfg(test)]").unwrap_or(body.len())];
        assert!(
            body.contains("WedgeDetector::with_diagnostics(WedgeKind::Backend)"),
            "the probe loop no longer builds the backend rung's Phase-4 rig eagerly — a \
             spawn failure during thread exhaustion would then disable wedge capture \
             permanently"
        );
        assert!(
            body.contains("WedgeDetector::with_diagnostics(WedgeKind::UiThread)"),
            "the probe loop no longer builds the UI-thread rung's Phase-4 rig eagerly — \
             see the backend-rung assertion above for why that matters"
        );
        assert!(
            body.contains("WedgeDetector::with_diagnostics(WedgeKind::Commands)"),
            "the same for the command rung"
        );
        assert!(
            !body.contains("WedgeDetector::default()"),
            "the production probe loop is back on `default()`, which defers the capture \
             thread's creation into the incident itself"
        );
    }

    /// ...and the eager construction must NOT leak into `default()`, which every
    /// test in this module drives. `default()` spawning a worker thread and
    /// resolving the operator's dev-logs dir would give the whole unit suite
    /// side effects on the developer's machine.
    #[test]
    fn the_default_detector_still_builds_no_rig() {
        let d = WedgeDetector::default();
        assert!(
            d.diagnostics.is_none(),
            "WedgeDetector::default() built a capture rig — it must stay free of \
             threads and file IO"
        );
    }

    /// The probe loop must not sit behind the metrics work. A source-level
    /// invariant is the cheapest guard: the two loops are separate
    /// `std::thread::spawn` bodies, and `collect_metrics` appears in neither
    /// the probe loop nor before the probe's first stamp.
    #[test]
    fn the_probe_loop_does_not_share_a_thread_with_the_metrics_work() {
        let src = include_str!("health_monitor.rs");
        let body = src
            .split("pub fn start_health_monitor()")
            .nth(1)
            .expect("start_health_monitor must exist");
        let probe_at = body.find("prober.probe()").expect("probe call");
        let metrics_at = body.find("collect_metrics()").expect("metrics call");
        assert!(
            probe_at < metrics_at,
            "the /livez probe runs after collect_metrics again — a stall in the metrics path \
             suppresses wedge detection, which is how an 11-minute outage reported 0 failures"
        );
    }
}
