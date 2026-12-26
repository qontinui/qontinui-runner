//! Step execution for one CI dispatch: checkout → manifest → sequential
//! steps (first failure short-circuits) → result POST → cleanup.
//!
//! Resource posture (plan §4.6 — load-bearing, not polish):
//! - children run at `BELOW_NORMAL_PRIORITY_CLASS` (net-new) combined with
//!   the existing `CREATE_NO_WINDOW`, and are assigned to the global Job
//!   Object (kill-on-close) like every other runner child;
//! - additionally each dispatch gets its OWN Job Object carrying a
//!   job-wide committed-memory limit ([`CI_JOB_MEMORY_LIMIT_BYTES`]) — the
//!   OOM backstop the plan calls load-bearing — plus kill-on-close scoped
//!   to the dispatch (dropping the handle at dispatch end reaps strays);
//! - `CARGO_BUILD_JOBS` **and** the test-concurrency caps are exported by the
//!   executor, sized from the host and bounded by the manifest's `[limits]`
//!   (see [`super::host_sizing`]) — the manifest cannot raise them, and it no
//!   longer has to smuggle them through argv;
//! - cargo artifacts go to a persistent per-repo CI target dir
//!   (`<root>/.ci-target/<repo basename>`, or `<repo basename>@<n>` while
//!   dispatches of one repo overlap, see [`super::target_slot`]) — warm across
//!   dispatches, never contending with the developer's own `target/`.
//!
//! Provisioning happens between the manifest read and the first step, in this
//! order: tools ([`super::tools`]), siblings ([`super::sibling`]), then
//! services ([`super::services`]). All three are declared IN the manifest, so
//! none can run before it is read and validated; all three abort the dispatch
//! on failure, because a step that silently ran without its declared tool,
//! sibling or database produces a verdict that looks like a code failure and is
//! not. Services come last because they are the only stage that leaves
//! something RUNNING: there is no reason to start a database before finding out
//! a declared tool does not exist for this platform.
//!
//! ## What a step inherits
//!
//! A step inherits the runner's process environment MINUS the scrub in
//! [`super::step_env`]: the model-credential class, every inherited
//! `*_MODEL_CMD` key and the runner's own credential values are removed before
//! the step's `env` and the executor's exports are applied, and every step gets
//! `CLAUDE_CONFIG_DIR` pointed at an empty directory of its own under the
//! dispatch root, so a `claude` inside a step starts with no login. `HOME` is
//! still inherited, so this is not a sandbox: see the module docs of
//! [`super::step_env`] for what it does not stop. Provisioning children (tools,
//! siblings, services) are handled differently: they do not pass through that
//! scrub, and plan
//! `2026-11-06-ci-node-provisioning-children-inherit-only-an-allowlisted-environment`
//! owns their environment.
//!
//! ## Capture-before-cleanup (type-enforced, not conventional)
//!
//! The steps' JUnit report lives INSIDE the dispatch worktree that
//! [`super::checkout::cleanup_dispatch`] deletes, and it is coord's Tier-7
//! credibility-gate input. "Clean up, then report" therefore destroys the
//! artifact before anything can send it — which is precisely what happened
//! before this seam existed, and it was invisible because the dispatch itself
//! still went green.
//!
//! So the ordering is expressed in the types rather than in the statement
//! order of one function:
//!
//! 1. [`super::junit::capture`] returns a value;
//! 2. [`super::reporting::post_result`] takes that value as a REQUIRED
//!    parameter and is the only minter of [`reporting::ResultReported`];
//! 3. [`DispatchWorkspace::cleanup`] CONSUMES a `ResultReported` and is the
//!    only caller of `cleanup_dispatch`.
//!
//! There is no way to reach cleanup without having gone through reporting, and
//! no way to report without having been handed the capture slot. Re-breaking
//! this requires deleting a type, not reordering two lines.

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::{Duration, Instant};
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio_util::sync::CancellationToken;
use tracing::{info, warn};

use super::admission::DiskGate;
use super::host_sizing;
use super::manifest::{CiManifest, CiStep};
use super::reporting::{self, LinePusher, ProgressSink, StepSummary};
use super::CiDispatchPayload;

/// Job-wide memory ceiling for one dispatch's process tree. Deliberately
/// generous — rustc at `CARGO_BUILD_JOBS=1` on this workspace legitimately
/// commits >10 GiB — because this is a runaway backstop, not a tuning knob;
/// the real throttle is the jobs cap. Windows enforces it with a Job Object,
/// Linux with a cgroup v2 `memory.max` ([`super::cgroup`]): one number, both
/// arms.
#[cfg_attr(not(any(windows, target_os = "linux", test)), allow(dead_code))]
pub(crate) const CI_JOB_MEMORY_LIMIT_BYTES: u64 = 32 * 1024 * 1024 * 1024;

/// Per-dispatch containment carrying the memory backstop: a Job Object on
/// Windows, a cgroup v2 child on Linux (degrading explicitly, see
/// [`super::cgroup`]), a no-op elsewhere so call sites stay platform-uniform.
struct CiJob {
    #[cfg(windows)]
    inner: Option<qontinui_runner_win32::ScopedKillOnCloseJob>,
    #[cfg(target_os = "linux")]
    cgroup: super::cgroup::Containment,
}

impl CiJob {
    #[cfg_attr(not(target_os = "linux"), allow(unused_variables))]
    fn create(dispatch_id: &str) -> Self {
        #[cfg(windows)]
        {
            let inner = qontinui_runner_win32::ScopedKillOnCloseJob::create(Some(
                CI_JOB_MEMORY_LIMIT_BYTES as usize,
            ));
            if inner.is_none() {
                warn!(
                    "ci_node: per-dispatch memory-limit job unavailable — \
                     builds run with the global kill-on-close job only"
                );
            }
            Self { inner }
        }
        #[cfg(target_os = "linux")]
        {
            Self {
                cgroup: super::cgroup::Containment::create(dispatch_id, CI_JOB_MEMORY_LIMIT_BYTES),
            }
        }
        #[cfg(not(any(windows, target_os = "linux")))]
        {
            Self {}
        }
    }

    /// One line naming the containment state for the dispatch log (Linux
    /// only; the Windows arm already warns when its job is unavailable).
    fn describe(&self) -> Option<String> {
        #[cfg(target_os = "linux")]
        {
            Some(self.cgroup.describe())
        }
        #[cfg(not(target_os = "linux"))]
        {
            None
        }
    }

    /// Make the step command start inside the dispatch containment (before
    /// spawn, so no descendant can run outside it).
    #[cfg_attr(not(target_os = "linux"), allow(unused_variables))]
    fn prepare(&self, cmd: &mut tokio::process::Command) {
        #[cfg(target_os = "linux")]
        if let super::cgroup::Containment::Cgroup(c) = &self.cgroup {
            c.prepare(cmd);
        }
    }

    /// Assign a spawned step child to the dispatch job (in addition to the
    /// global job the caller already assigned it to).
    #[cfg_attr(not(any(windows, target_os = "linux")), allow(unused_variables))]
    fn assign(&self, child: &tokio::process::Child) {
        #[cfg(windows)]
        if let (Some(job), Some(raw)) = (self.inner.as_ref(), child.raw_handle()) {
            // SAFETY: `raw` came from the live `child` the caller still owns.
            unsafe { job.assign(raw as windows_sys::Win32::Foundation::HANDLE) };
        }
        #[cfg(target_os = "linux")]
        if let super::cgroup::Containment::Cgroup(c) = &self.cgroup {
            c.adopt(child);
        }
    }

    /// Kill every process of the dispatch (cancel / lease loss / timeout).
    /// Windows kills the tree by pid elsewhere; this is the Linux subtree kill.
    fn kill_all(&self) {
        #[cfg(target_os = "linux")]
        if let super::cgroup::Containment::Cgroup(c) = &self.cgroup {
            let path = c.kill();
            tracing::debug!("ci_node: dispatch cgroup killed via {path:?}");
        }
    }

    /// The dispatch cgroup's cumulative kernel `oom_kill` count. `None` off
    /// Linux, when uncontained, or when `memory.events` is unreadable.
    fn oom_kill_count(&self) -> Option<u64> {
        #[cfg(target_os = "linux")]
        if let super::cgroup::Containment::Cgroup(c) = &self.cgroup {
            return c.oom_kill_count();
        }
        None
    }

    /// A log line when the kernel OOM-killed part of the dispatch since the
    /// last call, so a memory kill reads as one rather than as a bare signal.
    fn memory_kill_note(&self) -> Option<String> {
        #[cfg(target_os = "linux")]
        if let super::cgroup::Containment::Cgroup(c) = &self.cgroup {
            return c.take_oom_note();
        }
        None
    }
}

/// Everything one dispatch brought into existence — the directory tree AND the
/// service containers — and the ONLY thing that may remove them.
///
/// [`cleanup`](DispatchWorkspace::cleanup) consumes a
/// [`reporting::ResultReported`] receipt, which only
/// [`reporting::post_result`] can mint. That makes "reported, then cleaned up"
/// the only expressible order — see the module docs for why the reverse order
/// is a silent, green-looking data-loss bug.
///
/// The service stack lives here, rather than beside the provisioning call,
/// precisely so that it rides that single exit path: every early return in
/// [`run_dispatch`] already goes through `cleanup`, so adding a second thing to
/// remove could not miss one. A leaked container is worse than a failed build.
struct DispatchWorkspace {
    root: PathBuf,
    repo: String,
    dispatch_id: String,
    /// Containers started for this dispatch. Empty (and inert) unless the
    /// manifest declared `[[services]]`.
    services: super::services::ServiceStack,
}

impl DispatchWorkspace {
    fn new(root: &Path, repo: &str, dispatch_id: &str) -> Self {
        Self {
            root: root.to_path_buf(),
            repo: repo.to_string(),
            dispatch_id: dispatch_id.to_string(),
            services: super::services::ServiceStack::new(dispatch_id),
        }
    }

    /// Destroy the dispatch's service containers, then its worktree and
    /// dispatch root. Consumes both `self` and the reporting receipt, so it can
    /// run at most once per dispatch and never before the result (with its
    /// JUnit artifact) has been POSTed.
    ///
    /// Containers first: they hold no state the report needs, and taking them
    /// down before a slow filesystem delete shortens the window in which a
    /// crash could leak one.
    async fn cleanup(mut self, _reported: reporting::ResultReported) {
        self.services.teardown().await;
        super::checkout::cleanup_dispatch(&self.root, &self.repo, &self.dispatch_id).await;
    }
}

/// Outcome of one step.
#[derive(Debug, PartialEq, Eq)]
enum StepOutcome {
    Success,
    /// Non-zero exit (carries the human-readable detail already logged).
    Failure,
    Timeout,
    Cancelled,
}

impl StepOutcome {
    fn as_conclusion(&self) -> &'static str {
        match self {
            StepOutcome::Success => "success",
            // A timeout is a failure with a log line explaining why.
            StepOutcome::Failure | StepOutcome::Timeout => "failure",
            StepOutcome::Cancelled => "cancelled",
        }
    }
}

/// End a dispatch this host could not set up: `cancelled` with the reason, since
/// it says nothing about the code under test.
async fn give_back(
    sink: ProgressSink,
    base: &str,
    payload: &CiDispatchPayload,
    workspace: DispatchWorkspace,
    step: &str,
    started: Instant,
    reason: &str,
) {
    warn!(
        "ci_node: giving back dispatch {}: {reason}",
        payload.dispatch_id
    );
    sink.push(&format!("[ci-node] {reason}"));
    let steps = [StepSummary {
        name: format!("[setup] {step}"),
        conclusion: "cancelled".to_string(),
        duration_secs: started.elapsed().as_secs(),
    }];
    let tail = sink.finish().await;
    let reported = reporting::post_result(
        base,
        &payload.dispatch_id,
        "cancelled",
        &steps,
        Some(reason),
        &tail,
        None,
        None,
    )
    .await;
    workspace.cleanup(reported).await;
}

/// Run one dispatch end-to-end. Never panics; always POSTs a result (via
/// the retrying reporter) and always cleans up the worktree it created.
///
/// `host` and `share_n` are the host probe and the N of equal host
/// shares this dispatch is sized as one of: the static partition of `host`, or
/// the operator's explicit value (`CiNodeSettings::dispatch_share_for`).
/// Admission never runs more than N side by side — the capacity model can
/// lower that count, never raise it (`host_sizing`) — so the shares never
/// oversubscribe the host. Passed through rather than re-read so the share
/// below is the one admission decided.
///
/// `reclaim_floor_gb` is the free-space floor the disk was found below, when
/// removing idle CI targets might cover it: they are removed first, and the
/// dispatch is given back if the disk is still short.
pub(crate) async fn run_dispatch(
    payload: CiDispatchPayload,
    root: PathBuf,
    cancel: CancellationToken,
    host: host_sizing::HostCapacity,
    share_n: u32,
    reclaim_floor_gb: Option<u64>,
) {
    let base = {
        let pinned = payload.coord_http_url.trim().trim_end_matches('/');
        if pinned.is_empty() {
            match qontinui_runner_lib::profiles::connected_coord_base() {
                Some(b) => b,
                None => {
                    warn!(
                        "ci_node: dispatch {} has no coord_http_url and no profile coord base — \
                         cannot report; dropping",
                        payload.dispatch_id
                    );
                    return;
                }
            }
        } else {
            pinned.to_string()
        }
    };

    // What this function runs itself, outside the job's containment, counts as
    // an uncontained run (see `cgroup::OutsideCgroup`): the setup from here
    // until the containment is settled, then what follows the steps. Declared
    // before everything it covers, so it drops last.
    let mut outside = super::cgroup::OutsideCgroup::setup(&payload.dispatch_id);

    let sink = ProgressSink::start(base.clone(), payload.dispatch_id.clone(), cancel.clone());
    sink.push(&format!(
        "[ci-node] dispatch {} repo={} sha={} check={}",
        payload.dispatch_id, payload.repo, payload.head_sha, payload.check_name
    ));

    let mut steps_summary: Vec<StepSummary> = Vec::new();
    let started = Instant::now();
    // Everything on disk this dispatch owns. Only `workspace.cleanup(receipt)`
    // may remove it, and a receipt only exists after `post_result` — so no
    // path out of this function can delete the JUnit before it is sent.
    let mut workspace = DispatchWorkspace::new(&root, &payload.repo, &payload.dispatch_id);

    // ── Disk ──
    //
    // Here rather than at admission: the removal can take minutes, and `sink`
    // is what renews coord's lease meanwhile.
    if let Some(floor_gb) = reclaim_floor_gb {
        sink.push("[ci-node] disk is short: removing idle CI targets");
        let gate_root = root.clone();
        let gate = tokio::task::spawn_blocking(move || {
            super::admission::reclaim_then_disk_gate(&gate_root, floor_gb)
        })
        .await
        .unwrap_or_else(|e| DiskGate::Reject(format!("disk reclaim failed: {e}")));
        if let DiskGate::Reject(reason) = gate {
            give_back(sink, &base, &payload, workspace, "disk", started, &reason).await;
            return;
        }
    }

    // ── Target slot ──
    //
    // BEFORE the checkout, and held to the end of this function: see
    // `target_slot` for why the order matters. Declared ahead of `ci_job` so it
    // is released only after that has killed the stray build processes it
    // contains (an uncontained host has no such kill).
    let target_slot = match super::target_slot::claim(
        &root,
        crate::agent_runtime::local_repo_name(&payload.repo),
    ) {
        Ok(slot) => slot,
        Err(e) => {
            let reason = format!("no CI target: {e}");
            give_back(sink, &base, &payload, workspace, "target", started, &reason).await;
            return;
        }
    };

    // ── Checkout ──
    sink.push(&format!(
        "[ci-node] fetching {} ({})",
        payload.candidate_ref, payload.fetch_url
    ));
    let checkout_started = Instant::now();
    let worktree = match super::checkout::prepare_worktree(
        &root,
        &payload.repo,
        &payload.dispatch_id,
        &payload.fetch_url,
        &payload.candidate_ref,
        &payload.head_sha,
        &cancel,
        // One line per retry: it tells the operator why the checkout is
        // waiting, and the progress POST it rides is what renews the lease.
        &mut |line: &str| sink.push(line),
    )
    .await
    {
        Ok(p) => p,
        Err(e) => {
            // A checkout that never produced a tree says nothing about the
            // code under test, so it is a non-verdict — `cancelled` — never a
            // `failure`, which would poison shadow parity with a red the code
            // did not earn. The reason says which: `head_sha_unavailable`
            // (the mirror lacks the commit), `fetch_failed` (the fetch failed
            // otherwise), `checkout_deadline` (the deadline ran out in a local
            // step), or none (the dispatch was cancelled). Only a genuine
            // setup fault (`CheckoutError::Failed`) reports `failure`.
            let (conclusion, reason) = e.result_disposition();
            sink.push(&format!("{} {e}", e.log_prefix()));
            steps_summary.push(StepSummary {
                name: "[setup] checkout".to_string(),
                conclusion: conclusion.to_string(),
                duration_secs: checkout_started.elapsed().as_secs(),
            });
            let tail = sink.finish().await;
            // No artifact: the checkout never completed, so no step ever ran.
            let reported = reporting::post_result(
                &base,
                &payload.dispatch_id,
                conclusion,
                &steps_summary,
                reason,
                &tail,
                None,
                // The gate has not run yet — at these two exits the manifest is
                // not even parsed — so this reports "not evaluated", which is a
                // different statement from "not required".
                None,
            )
            .await;
            // prepare_worktree may have left a partial worktree behind.
            workspace.cleanup(reported).await;
            return;
        }
    };
    steps_summary.push(StepSummary {
        name: "[setup] checkout".to_string(),
        conclusion: "success".to_string(),
        duration_secs: checkout_started.elapsed().as_secs(),
    });

    // ── Manifest (from the CHECKED-OUT tree, never coord) ──
    let manifest = match load_manifest(&worktree, &payload.manifest_path) {
        Ok(m) => m,
        Err(e) => {
            sink.push(&format!("[ci-node] manifest rejected: {e}"));
            steps_summary.push(StepSummary {
                name: "[setup] manifest".to_string(),
                conclusion: "failure".to_string(),
                duration_secs: 0,
            });
            let tail = sink.finish().await;
            // No artifact: the manifest was rejected, so no step ever ran.
            let reported = reporting::post_result(
                &base,
                &payload.dispatch_id,
                "failure",
                &steps_summary,
                None,
                &tail,
                None,
                // The gate has not run yet — at these two exits the manifest is
                // not even parsed — so this reports "not evaluated", which is a
                // different statement from "not required".
                None,
            )
            .await;
            workspace.cleanup(reported).await;
            return;
        }
    };

    // Host-derived caps, bounded by the manifest's [limits] (which are
    // ceilings, never raises). The host was probed ONCE, at admission — total
    // memory and cpu count cannot change mid-build in any way worth re-reading.
    //
    // Sized against this dispatch's SHARE of the host, not the whole of it: the
    // node admits at most N dispatches side by side (fewer when the capacity
    // model says the box is busy — `host_sizing`), and N dispatches each sized
    // to the whole host oversubscribe it N-fold — see `host_sizing::share`.
    //
    // THE TRADE-OFF, stated so it is a choice and not a surprise: the partition
    // is STATIC. A lone build on a big host still gets only 1/N of it — on
    // 48c/368 GiB at N=12 that is 4 cargo jobs, not 48. Sizing by the LIVE
    // running count instead would be unsafe: a build sized while it ran alone
    // keeps its fat share, and every dispatch admitted after it would then
    // oversubscribe the host — exactly the OOM class this exists to prevent.
    // The operator's lever for fewer, fatter builds is a LOWER explicit
    // `ci_node.max_concurrent_builds`, which widens each share.
    let concurrency = share_n.max(1);
    let host = host_sizing::derive(host_sizing::share(host, concurrency));
    let build_jobs = manifest.limits.effective_cargo_build_jobs(host);
    let test_threads = manifest.limits.effective_test_threads(host);
    sink.push(&format!(
        "[ci-node] manifest ok: {} step(s), {} sibling(s), {} tool(s), {} service(s); \
         cargo_build_jobs={build_jobs} test_threads={test_threads} \
         (host sizing: {} / {}, a 1/{concurrency} share of the host)",
        manifest.steps.len(),
        manifest.siblings.len(),
        manifest.tools.len(),
        manifest.services.len(),
        host.cargo_build_jobs,
        host.test_threads
    ));

    // ── Canonical-configuration gate ──
    //
    // FIRST, and before anything is downloaded. Two reasons, in order of which
    // one actually bites. A dispatch that will be refused for being off
    // canonical must not first pay to install a node tree into the tool cache;
    // and a convergence that IS authorised can rewrite the very toolchain the
    // later steps compile with, so running it after provisioning would mean
    // provisioning against a toolchain that is about to change underneath it.
    let canonical_started = Instant::now();
    let canonical_outcome = {
        let mut log = |line: String| sink.push(&line);
        // Read per dispatch, like every other CI-node consent value — the grant
        // governs the NEXT dispatch, never one already running.
        let authorized = crate::settings::get_ci_node_settings().canonical_converge;
        super::canonical::ensure(manifest.canonical.as_ref(), authorized, &mut log).await
    };
    sink.push(&canonical_outcome.summary_line());
    if canonical_outcome.is_refusal() {
        steps_summary.push(StepSummary {
            name: "[setup] canonical".to_string(),
            conclusion: "failure".to_string(),
            duration_secs: canonical_started.elapsed().as_secs(),
        });
        let tail = sink.finish().await;
        // No artifact, for the same reason a provisioning failure files none:
        // this aborts before the first step, so any JUnit under the warm
        // `.ci-target` cache belongs to a PREVIOUS dispatch.
        let reported = reporting::post_result(
            &base,
            &payload.dispatch_id,
            "failure",
            &steps_summary,
            canonical_outcome.reason(),
            &tail,
            None,
            Some(&canonical_outcome),
        )
        .await;
        workspace.cleanup(reported).await;
        return;
    }
    if manifest.canonical.is_some() {
        steps_summary.push(StepSummary {
            name: "[setup] canonical".to_string(),
            conclusion: "success".to_string(),
            duration_secs: canonical_started.elapsed().as_secs(),
        });
    }

    // ── Provisioning (tools, siblings, then services) ──
    let provision_started = Instant::now();
    let provisioning = provision(
        &payload,
        &root,
        &worktree,
        &manifest,
        &sink,
        &cancel,
        &mut workspace.services,
    )
    .await;
    let (tool_dirs, service_env) = match provisioning {
        Ok(provisioned) => {
            steps_summary.push(StepSummary {
                name: "[setup] provision".to_string(),
                conclusion: "success".to_string(),
                duration_secs: provision_started.elapsed().as_secs(),
            });
            provisioned
        }
        Err(e) => {
            sink.push(&format!("[ci-node] provisioning failed: {e}"));
            steps_summary.push(StepSummary {
                name: "[setup] provision".to_string(),
                conclusion: "failure".to_string(),
                duration_secs: provision_started.elapsed().as_secs(),
            });
            let tail = sink.finish().await;
            // No artifact: provisioning aborts BEFORE the first step, so any
            // JUnit under the warm `.ci-target` cache belongs to a PREVIOUS
            // dispatch and must never be attributed to this head.
            let reported = reporting::post_result(
                &base,
                &payload.dispatch_id,
                "failure",
                &steps_summary,
                None,
                &tail,
                None,
                Some(&canonical_outcome),
            )
            .await;
            workspace.cleanup(reported).await;
            return;
        }
    };

    // Persistent CI target dir (warm across dispatches), this dispatch's alone.
    let ci_target_dir = target_slot.dir().to_path_buf();
    sink.push(&format!(
        "[ci-node] cargo target {}",
        ci_target_dir.display()
    ));

    let dispatch_env = DispatchEnv::build(
        build_jobs,
        test_threads,
        &ci_target_dir,
        &tool_dirs,
        &service_env,
    );

    // Per-dispatch memory-backstop job (held across all steps; dropping it
    // at dispatch end kill-on-closes any stray build processes).
    let ci_job = CiJob::create(&payload.dispatch_id);
    outside.settled();
    if let Some(line) = ci_job.describe() {
        sink.push(&line);
    }

    // The directory cleanup removes whole. Each step's own empty
    // `CLAUDE_CONFIG_DIR` is made under it, keyed by the step's index (see
    // `run_step`).
    let dispatch_root = super::checkout::ci_dispatch_root(&root, &payload.dispatch_id);

    // ── Steps (sequential; first failure short-circuits) ──
    let mut overall = StepOutcome::Success;
    let mut result_reason: Option<&'static str> = None;
    for (step_index, step) in manifest.steps.iter().enumerate() {
        if cancel.is_cancelled() {
            overall = StepOutcome::Cancelled;
            break;
        }
        sink.push(&format!(
            "[ci-node] ── step {} ── {:?} (timeout {}s)",
            step.name,
            step.command,
            step.effective_timeout_secs()
        ));
        let step_started = Instant::now();
        let oom_before = ci_job.oom_kill_count();
        let outcome = run_step(
            step,
            &dispatch_env,
            &dispatch_root,
            step_index,
            &worktree,
            &ci_job,
            &sink,
            &cancel,
        )
        .await;
        let oom_after = ci_job.oom_kill_count();
        let duration = step_started.elapsed().as_secs();
        sink.push(&format!(
            "[ci-node] step {} → {} in {duration}s",
            step.name,
            outcome.as_conclusion()
        ));
        steps_summary.push(StepSummary {
            name: step.name.clone(),
            conclusion: outcome.as_conclusion().to_string(),
            duration_secs: duration,
        });
        if outcome != StepOutcome::Success {
            result_reason = step_failure_reason(&outcome, oom_before, oom_after);
            overall = outcome;
            break;
        }
    }
    outside.after_steps();

    let conclusion = match overall {
        StepOutcome::Success => "success",
        StepOutcome::Failure | StepOutcome::Timeout => "failure",
        StepOutcome::Cancelled => "cancelled",
    };
    sink.push(&format!(
        "[ci-node] dispatch {} finished: {conclusion} in {}s",
        payload.dispatch_id,
        started.elapsed().as_secs()
    ));
    info!(
        "ci_node: dispatch {} finished conclusion={conclusion}",
        payload.dispatch_id
    );

    // ── Capture the JUnit BEFORE the worktree can be removed ──
    //
    // Ordered here, ahead of `sink.finish()`, so the capture outcome reaches
    // coord in this dispatch's own progress stream AND its log_tail. Unconditional
    // on `conclusion`: a RED suite's report is exactly the evidence the
    // credibility gate needs, and a cancelled/timed-out step may still have
    // written a partial one worth ingesting.
    let capture = super::junit::capture(&worktree, &ci_target_dir, &manifest.steps);
    sink.push(&capture.log_line());

    let tail = sink.finish().await;
    let reported = reporting::post_result(
        &base,
        &payload.dispatch_id,
        conclusion,
        &steps_summary,
        result_reason,
        &tail,
        capture.artifact(),
        Some(&canonical_outcome),
    )
    .await;
    // The receipt is the only key to cleanup; the artifact is already sent.
    workspace.cleanup(reported).await;
}

/// `summary.reason` for a dispatch whose failing step the kernel OOM-killed
/// inside the dispatch cgroup. Same vocabulary as the Actions lane's
/// `out_of_memory` no-verdict marker (coord `main_baseline_no_verdict`). Coord
/// stores a dispatch `summary` as opaque JSON today and acts on no reason, so
/// this is an operator-readable label until coord's dispatch-result ingest
/// reads it. The conclusion stays `failure`; this only names why.
const OUT_OF_MEMORY_REASON: &str = "out_of_memory";

/// The result reason for a non-success step: `out_of_memory` only when the
/// cgroup's `oom_kill` counter PROVABLY rose across the step. An unreadable
/// counter on either side is UNKNOWN and claims nothing.
fn step_failure_reason(
    outcome: &StepOutcome,
    oom_before: Option<u64>,
    oom_after: Option<u64>,
) -> Option<&'static str> {
    if matches!(outcome, StepOutcome::Success | StepOutcome::Cancelled) {
        return None;
    }
    match (oom_before, oom_after) {
        (Some(b), Some(a)) if a > b => Some(OUT_OF_MEMORY_REASON),
        _ => None,
    }
}

/// Provision what the manifest declares. Returns the tool directories to
/// prepend to the step PATH, and the service connection env to export to every
/// step.
///
/// Tools first, siblings second, services last. A sibling fetch is slower and
/// more failure-prone than a tool install (network, declaration validation),
/// and there is no reason to pay for it before finding out a declared tool does
/// not exist for this platform — and less reason still to have a database
/// RUNNING while finding that out. Services are also the only stage whose
/// failure can leave something behind, which is why the stack is owned by the
/// caller's `DispatchWorkspace` and passed in: a partially-provisioned stack
/// still names every container it started, and the caller's cleanup removes
/// them.
async fn provision(
    payload: &CiDispatchPayload,
    root: &Path,
    worktree: &Path,
    manifest: &CiManifest,
    sink: &ProgressSink,
    cancel: &CancellationToken,
    services: &mut super::services::ServiceStack,
) -> Result<(Vec<PathBuf>, Vec<(String, String)>), String> {
    let mut log = |line: String| sink.push(&line);

    let tool_dirs = super::tools::provision(root, &manifest.tools, &mut log).await?;

    let dispatch_root = super::checkout::ci_dispatch_root(root, &payload.dispatch_id);
    super::sibling::provision(
        &dispatch_root,
        worktree,
        &manifest.siblings,
        &payload.repo,
        payload.pr_number,
        &mut log,
    )
    .await?;

    let service_env = services
        .provision(&manifest.services, &mut log, cancel)
        .await?;

    Ok((tool_dirs, service_env))
}

/// Read + validate the manifest from the checked-out tree. The path is
/// repo-relative and structurally constrained (no traversal), then
/// canonicalize+prefix-checked against the worktree.
fn load_manifest(worktree: &Path, manifest_path: &str) -> Result<CiManifest, String> {
    let rel = Path::new(manifest_path);
    if rel.is_absolute()
        || manifest_path.contains(':')
        || rel.components().any(|c| {
            !matches!(
                c,
                std::path::Component::Normal(_) | std::path::Component::CurDir
            )
        })
    {
        return Err(format!(
            "manifest_path {manifest_path:?} must be repo-relative"
        ));
    }
    let full = worktree.join(rel);
    let canonical = full.canonicalize().map_err(|e| {
        format!("manifest {manifest_path:?} not readable in the checked-out tree: {e}")
    })?;
    let canonical_wt = worktree
        .canonicalize()
        .map_err(|e| format!("worktree not canonicalizable: {e}"))?;
    if !canonical.starts_with(&canonical_wt) {
        return Err(format!(
            "manifest_path {manifest_path:?} escapes the worktree"
        ));
    }
    let text = std::fs::read_to_string(&canonical)
        .map_err(|e| format!("read {}: {e}", canonical.display()))?;
    super::manifest::parse_and_validate(&text)
}

/// Resolve a step's working dir inside the worktree (canonicalize +
/// prefix-check — the runtime enforcement behind the manifest's structural
/// validation).
fn resolve_step_cwd(worktree: &Path, step: &CiStep) -> Result<PathBuf, String> {
    let cwd = match &step.working_dir {
        Some(wd) => worktree.join(wd),
        None => worktree.to_path_buf(),
    };
    let canonical = cwd.canonicalize().map_err(|e| {
        format!(
            "working_dir {:?} not present in the tree: {e}",
            step.working_dir
        )
    })?;
    let canonical_wt = worktree
        .canonicalize()
        .map_err(|e| format!("worktree not canonicalizable: {e}"))?;
    if !canonical.starts_with(&canonical_wt) {
        return Err(format!(
            "working_dir {:?} escapes the worktree",
            step.working_dir
        ));
    }
    Ok(canonical)
}

/// Build the tokio Command for a step's argv. On Windows the creation
/// flags combine `CREATE_NO_WINDOW` with `BELOW_NORMAL_PRIORITY_CLASS` so a
/// CI build never steals the foreground from the developer.
///
/// Built on [`crate::process_helpers::tokio_no_window`] so a step whose argv
/// starts with `git` gets the same git posture as every other runner git
/// spawn: prompt-proof, and scrubbed of a repository-local env (`GIT_DIR`, …)
/// inherited from whoever launched the runner — which would otherwise point
/// the step at the launcher's repo instead of the worktree it runs in.
fn build_step_command(program: &str, args: &[String]) -> tokio::process::Command {
    let mut cmd = crate::process_helpers::tokio_no_window(program);
    cmd.args(args);
    #[cfg(target_os = "windows")]
    {
        #[allow(unused_imports)]
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        const BELOW_NORMAL_PRIORITY_CLASS: u32 = 0x0000_4000;
        cmd.creation_flags(CREATE_NO_WINDOW | BELOW_NORMAL_PRIORITY_CLASS);
    }
    cmd
}

/// Everything a step command is given before it spawns: its cwd and pipes,
/// then the step env scrub's `removals` taken out of the inherited
/// environment, THEN `envs`, then the dispatch containment. Removals come
/// first so an executor-owned value such as `CLAUDE_CONFIG_DIR` is set, not
/// removed.
///
/// A named fn rather than a closure in `spawn_step_child`, so a test observes
/// the code the direct command and the Windows `cmd.exe /C` shim both run, not
/// a copy of it.
fn apply_step_env(
    cmd: &mut tokio::process::Command,
    cwd: &Path,
    removals: &[OsString],
    envs: &[(String, String)],
    ci_job: &CiJob,
) {
    cmd.current_dir(cwd)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    for k in removals {
        cmd.env_remove(k);
    }
    for (k, v) in envs {
        cmd.env(k, v);
    }
    ci_job.prepare(cmd);
}

/// Spawn a step child, falling back to a `cmd.exe /C` respawn on Windows
/// when the program is a `.cmd`/`.bat` shim (pnpm) that `CreateProcess`
/// cannot launch directly. Argv tokens are metacharacter-validated by the
/// manifest, so the shim path cannot smuggle shell syntax.
///
/// Both commands get the same [`apply_step_env`]: the `removals` (the step
/// env scrub, see [`super::step_env`]) and then the `envs`.
fn spawn_step_child(
    step: &CiStep,
    cwd: &Path,
    removals: &[OsString],
    envs: &[(String, String)],
    ci_job: &CiJob,
) -> Result<tokio::process::Child, String> {
    let mut direct = build_step_command(&step.command[0], &step.command[1..]);
    apply_step_env(&mut direct, cwd, removals, envs, ci_job);
    match direct.spawn() {
        Ok(child) => Ok(child),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound && cfg!(target_os = "windows") => {
            let mut argv: Vec<String> = vec!["/C".to_string()];
            argv.extend(step.command.iter().cloned());
            let mut shim = build_step_command("cmd.exe", &argv);
            apply_step_env(&mut shim, cwd, removals, envs, ci_job);
            shim.spawn()
                .map_err(|e2| format!("spawn {:?} (direct: {e}; cmd /C: {e2})", step.command))
        }
        Err(e) => Err(format!("spawn {:?}: {e}", step.command)),
    }
}

/// Kill a step's process tree. On Windows the in-process tree kill takes the
/// whole tree (killing only the direct child would orphan cargo/node under a
/// `cmd.exe` shim until Job-Object close) without spawning a process;
/// elsewhere `start_kill` suffices.
async fn kill_step_tree(child: &mut tokio::process::Child, ci_job: &CiJob) {
    // Linux: the whole dispatch cgroup, which also takes daemonised
    // grandchildren a pid-tree walk would miss.
    ci_job.kill_all();
    #[cfg(target_os = "windows")]
    {
        if let Some(pid) = child.id() {
            if let Err(e) =
                crate::tree_kill::kill_tree_by_pid_async(pid, std::time::Duration::from_secs(5))
                    .await
            {
                tracing::debug!("ci step tree kill of pid {pid}: {e}");
            }
        }
    }
    let _ = child.start_kill();
    let _ = child.wait().await;
}

/// The env the executor exports to EVERY step of a dispatch, computed once.
///
/// These win over a step's own `env` — the manifest's validation rejects the
/// keys here outright with a pointer to the manifest key that does control
/// them, so "the step set it and it was ignored" is not a state this can
/// reach.
struct DispatchEnv {
    exports: Vec<(String, String)>,
}

impl DispatchEnv {
    fn build(
        build_jobs: u32,
        test_threads: u32,
        ci_target_dir: &Path,
        tool_dirs: &[PathBuf],
        service_env: &[(String, String)],
    ) -> Self {
        let mut exports = vec![
            // The build-phase cap.
            ("CARGO_BUILD_JOBS".to_string(), build_jobs.to_string()),
            // The TEST-phase cap, exported for both harnesses. This is the
            // half that used to be missing: the incident behind these caps
            // killed the Actions agent in the test phase as well as the build
            // phase, so bounding only the build leaves half the failure mode
            // open. `RUST_TEST_THREADS` bounds libtest (`cargo test`);
            // `NEXTEST_TEST_THREADS` bounds nextest's process-per-test model.
            // Both are exported unconditionally because a manifest may use
            // either harness, and the unused one is inert.
            ("RUST_TEST_THREADS".to_string(), test_threads.to_string()),
            ("NEXTEST_TEST_THREADS".to_string(), test_threads.to_string()),
            // Keeps cargo out of the developer's own target/.
            (
                "CARGO_TARGET_DIR".to_string(),
                ci_target_dir.to_string_lossy().to_string(),
            ),
            // Mark the environment as CI for tools that branch on it.
            ("CI".to_string(), "true".to_string()),
        ];
        if let Some(path) = tool_path(tool_dirs) {
            // PATH is NOT settable from a manifest — it is the canonical
            // "redirect binary resolution" sink and stays off the allowlist.
            // The executor prepends only directories it provisioned itself,
            // from the closed tool registry, at versions the manifest pinned.
            // The host's own PATH is preserved after them so cargo, git and
            // node still resolve.
            exports.push(("PATH".to_string(), path));
        }
        // Service connections. Executor-owned for a reason the manifest cannot
        // work around: the host port is assigned at dispatch time and the
        // password is generated per dispatch, so a committed file could only
        // ever hold a wrong value. The manifest rejects these keys outright
        // with a pointer to the `[[services]]` entry that provides them.
        exports.extend(service_env.iter().cloned());
        Self { exports }
    }
}

/// Build the step PATH: provisioned tool directories first, the runner's own
/// PATH after. `None` when nothing was provisioned, so the child simply
/// inherits.
fn tool_path(tool_dirs: &[PathBuf]) -> Option<String> {
    if tool_dirs.is_empty() {
        return None;
    }
    let inherited = std::env::var_os("PATH").unwrap_or_default();
    let mut entries: Vec<PathBuf> = tool_dirs.to_vec();
    entries.extend(std::env::split_paths(&inherited));
    std::env::join_paths(entries)
        .ok()
        .map(|s| s.to_string_lossy().to_string())
}

/// Run one step: spawn, pump output, enforce timeout + cancellation.
///
/// `dispatch_root` is the directory the dispatch's cleanup removes whole, and
/// `step_index` keys the step's own empty `CLAUDE_CONFIG_DIR` under it (see
/// [`super::step_env`]).
#[allow(clippy::too_many_arguments)]
async fn run_step(
    step: &CiStep,
    dispatch_env: &DispatchEnv,
    dispatch_root: &Path,
    step_index: usize,
    worktree: &Path,
    ci_job: &CiJob,
    sink: &ProgressSink,
    cancel: &CancellationToken,
) -> StepOutcome {
    let cwd = match resolve_step_cwd(worktree, step) {
        Ok(c) => c,
        Err(e) => {
            sink.push(&format!("[ci-node] step {}: {e}", step.name));
            return StepOutcome::Failure;
        }
    };

    // A config dir of this step's own, made just before it runs and real and
    // empty at the moment it is made. A `claude` here finds no login, and a
    // process an EARLIER step left running, writing where ITS
    // `CLAUDE_CONFIG_DIR` points, writes into that step's directory, not this
    // one. It does not stop a process running as the node owner from writing
    // wherever it can, this step's directory included (see `super::step_env`).
    // No empty directory, no step: it never runs pointed at one that was not
    // empty when made. Filesystem work, so on the blocking pool, like the
    // dispatch-root delete in `checkout`.
    let config_dir = {
        let root = dispatch_root.to_path_buf();
        match tokio::task::spawn_blocking(move || {
            super::step_env::fresh_empty_config_dir(&root, step_index)
        })
        .await
        {
            Ok(Ok(dir)) => dir,
            Ok(Err(e)) => {
                sink.push(&format!("[ci-node] step {}: {e}", step.name));
                return StepOutcome::Failure;
            }
            Err(e) => {
                sink.push(&format!(
                    "[ci-node] step {}: preparing its empty CLAUDE_CONFIG_DIR did not complete: {e}",
                    step.name
                ));
                return StepOutcome::Failure;
            }
        }
    };

    // Env: allowlisted step env first, then the executor's exports, which WIN
    // over the step, then the pinned config dir.
    let mut envs: Vec<(String, String)> = step
        .env
        .iter()
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect();
    envs.extend(dispatch_env.exports.iter().cloned());
    envs.push((
        super::step_env::CLAUDE_CONFIG_DIR_ENV.to_string(),
        config_dir.to_string_lossy().to_string(),
    ));

    // The scrub: no step inherits a model credential, a model command or the
    // runner's credential values. Computed per step from this process's env.
    let removals = super::step_env::current_step_env_removals();
    let mut child = match spawn_step_child(step, &cwd, &removals, &envs, ci_job) {
        Ok(c) => c,
        Err(e) => {
            sink.push(&format!("[ci-node] step {}: {e}", step.name));
            return StepOutcome::Failure;
        }
    };

    // Job Object (kill-on-close): same crash-safety net as every other
    // runner child. Children spawned by the step inherit membership.
    #[cfg(target_os = "windows")]
    {
        if let Some(raw) = child.raw_handle() {
            // SAFETY: `raw` came from the live `child` bound just above.
            unsafe {
                qontinui_runner_win32::assign_process_to_job(
                    raw as windows_sys::Win32::Foundation::HANDLE,
                )
            };
        }
    }
    // Plus the per-dispatch memory-backstop job (plan §4.6).
    ci_job.assign(&child);

    // Pump stdout/stderr per-line into the sink (tail ring + batched
    // progress POSTs — the pump_subprocess/forward_stream pattern).
    let out_task = child.stdout.take().map(|s| {
        let pusher = sink.pusher();
        tokio::spawn(pump_lines(s, pusher, step.name.clone(), "out"))
    });
    let err_task = child.stderr.take().map(|s| {
        let pusher = sink.pusher();
        tokio::spawn(pump_lines(s, pusher, step.name.clone(), "err"))
    });

    let timeout = Duration::from_secs(step.effective_timeout_secs());
    let outcome = tokio::select! {
        status = child.wait() => match status {
            Ok(s) if s.success() => StepOutcome::Success,
            Ok(s) => {
                sink.push(&format!("[ci-node] step {} exited {s}", step.name));
                StepOutcome::Failure
            }
            Err(e) => {
                sink.push(&format!("[ci-node] step {} wait error: {e}", step.name));
                StepOutcome::Failure
            }
        },
        _ = tokio::time::sleep(timeout) => {
            sink.push(&format!(
                "[ci-node] step {} timed out after {}s — killing process tree",
                step.name,
                timeout.as_secs()
            ));
            kill_step_tree(&mut child, ci_job).await;
            StepOutcome::Timeout
        }
        _ = cancel.cancelled() => {
            sink.push(&format!(
                "[ci-node] step {} cancelled — killing process tree",
                step.name
            ));
            kill_step_tree(&mut child, ci_job).await;
            StepOutcome::Cancelled
        }
    };

    if let Some(note) = ci_job.memory_kill_note() {
        sink.push(&note);
    }

    // The pumps end when the pipes close (child exit or kill).
    if let Some(t) = out_task {
        let _ = t.await;
    }
    if let Some(t) = err_task {
        let _ = t.await;
    }
    outcome
}

/// Per-line pump for one stream.
///
/// Reads the bytes up to each `\n` and renders them lossily, so a line that
/// is not valid UTF-8 shows with U+FFFD in place of the bad bytes and the
/// pump goes on. (`lines()` returns `InvalidData` there: the pump ended, the
/// rest of the log was dropped silently, and a step still writing met a
/// closed read end and died of SIGPIPE, exit 141.) A final line with no
/// trailing `\n` is still logged. Any other read error is logged once, and
/// the rest of the stream is drained unlogged so the writer is never cut off.
async fn pump_lines<R: tokio::io::AsyncRead + Unpin + Send + 'static>(
    stream: R,
    pusher: LinePusher,
    step_name: String,
    stream_tag: &'static str,
) {
    let mut reader = BufReader::new(stream);
    let mut buf = Vec::new();
    loop {
        buf.clear();
        match reader.read_until(b'\n', &mut buf).await {
            Ok(0) => break,
            Ok(_) => {
                if buf.last() == Some(&b'\n') {
                    buf.pop();
                    if buf.last() == Some(&b'\r') {
                        buf.pop();
                    }
                }
                let line = String::from_utf8_lossy(&buf);
                pusher.push(&format!("[{step_name}:{stream_tag}] {line}"));
            }
            Err(e) => {
                pusher.push(&format!(
                    "[ci-node] step {step_name} {stream_tag} read error: {e}"
                ));
                // Keep draining so a step still writing is never cut off by a
                // closed read end (SIGPIPE); what it writes now is discarded.
                let _ = tokio::io::copy(&mut reader, &mut tokio::io::sink()).await;
                break;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A CI step whose argv starts with `git` gets the runner's git posture:
    /// every repository-local variable is removed (`get_envs` reports a
    /// removal as `None`), so a `GIT_DIR` inherited from the runner's launcher
    /// cannot point the step at another repo. Pins `build_step_command` to
    /// `tokio_no_window` — a bare `Command::new(program)` fails this.
    #[test]
    fn a_git_step_is_scrubbed_of_the_repo_local_env() {
        let cmd = build_step_command("git", &["status".to_string()]);
        let removed: Vec<String> = cmd
            .as_std()
            .get_envs()
            .filter(|(_, v)| v.is_none())
            .map(|(k, _)| k.to_string_lossy().into_owned())
            .collect();
        for var in qontinui_runner_lib::git_posture::REPO_LOCAL_GIT_ENV {
            assert!(
                removed.iter().any(|r| r == var),
                "a git CI step must not inherit {var}; removed: {removed:?}"
            );
        }
    }

    /// Where the runner's CI node actually enters sibling provisioning:
    /// [`provision`], called by `run_dispatch` with the dispatch root under
    /// `<root>/.ci-worktrees/<id>`. The runner's CI root is the workspace
    /// root, itself a git repository, so that dispatch root sits INSIDE an
    /// enclosing repo whose own `.git/config` carries an `insteadOf` routing
    /// the sibling's GitHub URL to a local repository. The sibling's git must
    /// not read it: isolated, the GitHub URL is asked as-is (a repository that
    /// does not exist, so the resolve fails offline or not); unisolated, the
    /// rewrite answers the resolve with the local repository's tip, so
    /// provisioning gets past `resolving …` (and fails later, at the fetch,
    /// which runs in the sibling's own repo) — the `resolving` error is what
    /// tells the two apart.
    #[tokio::test]
    async fn a_dispatch_provision_ignores_an_enclosing_repos_url_rewrite() {
        let git = |cwd: &Path, args: &[&str]| {
            let out = std::process::Command::new("git")
                .current_dir(cwd)
                .args(args)
                .env_remove("GIT_DIR")
                .env_remove("GIT_WORK_TREE")
                .output()
                .expect("git runs");
            assert!(out.status.success(), "git {args:?}: {out:?}");
        };
        let dir = tempfile::tempdir().unwrap();
        // A local "remote" with one commit on `main`, at `<dir>/remote.git`.
        let remote = dir.path().join("remote.git");
        std::fs::create_dir_all(&remote).unwrap();
        git(&remote, &["init", "-q", "-b", "main"]);
        git(
            &remote,
            &[
                "-c",
                "user.name=t",
                "-c",
                "user.email=t@t",
                "commit",
                "-q",
                "--allow-empty",
                "-m",
                "local",
            ],
        );
        // The CI root: a git repository whose local config rewrites the
        // sibling's GitHub URL (`https://github.com/qontinui-arming-probe/
        // remote.git`) to the local repository above.
        let root = dir.path().join("ws");
        std::fs::create_dir_all(&root).unwrap();
        git(&root, &["init", "-q"]);
        git(
            &root,
            &[
                "config",
                &format!("url.{}/.insteadOf", dir.path().display()),
                "https://github.com/qontinui-arming-probe/",
            ],
        );
        let payload: CiDispatchPayload = serde_json::from_value(serde_json::json!({
            "dispatch_id": "d-1",
            "repo": "qontinui/qontinui-runner",
            "head_sha": "s",
            "fetch_url": "u",
            "candidate_ref": "refs/heads/merge-candidate/1",
        }))
        .unwrap();
        let worktree = super::super::checkout::ci_worktree_path(&root, "d-1", &payload.repo);
        std::fs::create_dir_all(&worktree).unwrap();
        let manifest = super::super::manifest::parse_and_validate(
            "version = 1\n[[siblings]]\nrepo = \"qontinui-arming-probe/remote\"\n\
             pin = \"default-branch\"\nbranch = \"main\"\n\
             [[steps]]\nname = \"x\"\ncommand = [\"true\"]\n",
        )
        .unwrap();
        let cancel = CancellationToken::new();
        // A coord base nothing listens on: the sink's flusher fails and drops.
        let sink = ProgressSink::start(
            "http://127.0.0.1:9".to_string(),
            "d-1".to_string(),
            cancel.clone(),
        );
        let mut services = super::super::services::ServiceStack::new("d-1");

        let res = provision(
            &payload,
            &root,
            &worktree,
            &manifest,
            &sink,
            &cancel,
            &mut services,
        )
        .await;
        let err = res.expect_err("the enclosing repo's rewrite reached sibling git");
        assert!(
            err.contains("resolving qontinui-arming-probe/remote@main"),
            "got: {err}"
        );
    }

    #[test]
    fn oom_reason_only_when_the_counter_provably_rose() {
        use StepOutcome::*;
        assert_eq!(
            step_failure_reason(&Failure, Some(0), Some(1)),
            Some("out_of_memory")
        );
        assert_eq!(
            step_failure_reason(&Timeout, Some(2), Some(3)),
            Some("out_of_memory")
        );
        // No rise, or an unreadable counter on either side: claims nothing.
        assert_eq!(step_failure_reason(&Failure, Some(1), Some(1)), None);
        assert_eq!(step_failure_reason(&Failure, None, Some(1)), None);
        assert_eq!(step_failure_reason(&Failure, Some(0), None), None);
        // A cancelled or successful step is never relabelled.
        assert_eq!(step_failure_reason(&Cancelled, Some(0), Some(1)), None);
        assert_eq!(step_failure_reason(&Success, Some(0), Some(1)), None);
    }

    #[test]
    fn step_outcome_conclusions() {
        assert_eq!(StepOutcome::Success.as_conclusion(), "success");
        assert_eq!(StepOutcome::Failure.as_conclusion(), "failure");
        assert_eq!(StepOutcome::Timeout.as_conclusion(), "failure");
        assert_eq!(StepOutcome::Cancelled.as_conclusion(), "cancelled");
    }

    fn exports(env: &DispatchEnv, key: &str) -> Option<String> {
        env.exports
            .iter()
            .find(|(k, _)| k == key)
            .map(|(_, v)| v.clone())
    }

    /// The caps the executor owns are exported for BOTH test harnesses, not
    /// just the build — the failure mode these exist for killed the Actions
    /// agent in the test phase too.
    #[test]
    fn executor_exports_both_phases_of_cap() {
        let env = DispatchEnv::build(3, 7, Path::new("/ci-target"), &[], &[]);
        assert_eq!(exports(&env, "CARGO_BUILD_JOBS").as_deref(), Some("3"));
        assert_eq!(exports(&env, "RUST_TEST_THREADS").as_deref(), Some("7"));
        assert_eq!(exports(&env, "NEXTEST_TEST_THREADS").as_deref(), Some("7"));
        assert_eq!(exports(&env, "CI").as_deref(), Some("true"));
        assert!(exports(&env, "CARGO_TARGET_DIR").is_some());
        // Nothing provisioned ⇒ the child inherits PATH untouched.
        assert!(exports(&env, "PATH").is_none());
    }

    /// A provisioned tool goes on the FRONT of PATH, and the host's own PATH
    /// survives behind it (cargo/git/node must still resolve).
    #[test]
    fn tool_dirs_prepend_without_replacing_the_host_path() {
        let dir = PathBuf::from("/tools/cargo-nextest/0.9.98");
        let env = DispatchEnv::build(
            1,
            2,
            Path::new("/ci-target"),
            std::slice::from_ref(&dir),
            &[],
        );
        let path = exports(&env, "PATH").expect("PATH must be exported when a tool is provisioned");
        let mut entries = std::env::split_paths(&path);
        assert_eq!(entries.next().as_deref(), Some(dir.as_path()));
        let inherited: Vec<_> =
            std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default()).collect();
        let rest: Vec<_> = entries.collect();
        assert_eq!(rest, inherited);
    }

    /// The executor's exports are appended AFTER the step's own env, and
    /// `spawn_step_child` applies them in order, so the executor's value is
    /// the one the child sees. (The manifest also rejects these keys
    /// outright — this asserts the second half of that belt-and-braces.)
    #[test]
    fn executor_exports_are_applied_last() {
        let env = DispatchEnv::build(1, 2, Path::new("/ci-target"), &[], &[]);
        let step_env = vec![("CARGO_BUILD_JOBS".to_string(), "64".to_string())];
        let mut envs = step_env.clone();
        envs.extend(env.exports.iter().cloned());
        let last = envs
            .iter()
            .rfind(|(k, _)| k == "CARGO_BUILD_JOBS")
            .expect("present");
        assert_eq!(last.1, "1");
    }

    /// Capture-before-cleanup, asserted on the observable consequence rather
    /// than on statement order: cleanup really does destroy the JUnit, so if
    /// the two ever swap back the report is gone.
    ///
    /// (The compile-time half of this guarantee is `DispatchWorkspace::cleanup`
    /// consuming a `reporting::ResultReported`, which only `post_result` mints
    /// and which `post_result` cannot be called without passing the capture
    /// slot. This test covers the runtime half: that the file is genuinely
    /// inside what cleanup removes.)
    #[test]
    fn cleanup_destroys_the_junit_so_capture_must_precede_it() {
        let base = std::env::temp_dir().join(format!("ci-order-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let dispatch_id = "0198f2b4-1111-7aaa-bbbb-cccccccccccc";
        let repo = "qontinui/qontinui-coord";

        let worktree = super::super::checkout::ci_worktree_path(&base, dispatch_id, repo);
        let dispatch_root = super::super::checkout::ci_dispatch_root(&base, dispatch_id);
        let profile = worktree.join("target").join("nextest").join("ci-pr");
        std::fs::create_dir_all(&profile).unwrap();
        std::fs::write(
            profile.join("junit.xml"),
            "<testsuites><testcase name=\"t\" classname=\"c\"/></testsuites>",
        )
        .unwrap();

        // The report is INSIDE the tree `cleanup_dispatch` removes — this is
        // the whole reason the ordering is load-bearing.
        assert!(
            profile.join("junit.xml").starts_with(&dispatch_root),
            "the JUnit must live inside the dispatch root cleanup deletes"
        );

        // Capture (the step that must come first) finds it.
        let ci_target = base.join(".ci-target").join("qontinui-coord");
        let captured = super::super::junit::capture(&worktree, &ci_target, &[]);
        let artifact = captured
            .artifact()
            .expect("capture must find the report while the worktree exists");
        assert!(artifact.raw.contains("<testcase"));

        // After the dispatch root is gone, capture finds nothing — i.e. the
        // reversed order yields an empty artifact and a silently fail-closed
        // credibility tier.
        std::fs::remove_dir_all(&dispatch_root).unwrap();
        assert!(
            super::super::junit::capture(&worktree, &ci_target, &[])
                .artifact()
                .is_none(),
            "post-cleanup capture must find nothing — proving order matters"
        );

        let _ = std::fs::remove_dir_all(&base);
    }

    /// Service connection env reaches the steps, and it is applied AFTER the
    /// step's own env, so the executor's value is the one the child sees.
    #[test]
    fn service_env_is_exported_to_every_step() {
        let service_env = super::super::services::exports_for(
            super::super::services::ServiceKind::Redis,
            6399,
            &super::super::services::ServiceCreds {
                user: "u".to_string(),
                password: "p".to_string(),
                database: "d".to_string(),
            },
        );
        let env = DispatchEnv::build(1, 2, Path::new("/ci-target"), &[], &service_env);
        assert_eq!(
            exports(&env, "REDIS_URL").as_deref(),
            Some("redis://127.0.0.1:6399")
        );
        assert_eq!(exports(&env, "REDIS_PORT").as_deref(), Some("6399"));
        // Nothing declared ⇒ nothing exported: a manifest without services
        // must not gain a connection variable pointing nowhere.
        let bare = DispatchEnv::build(1, 2, Path::new("/ci-target"), &[], &[]);
        assert!(exports(&bare, "REDIS_URL").is_none());
        assert!(exports(&bare, "DATABASE_URL").is_none());
    }

    /// TEARDOWN RIDES THE FAILURE PATH. `cleanup` is the single exit of
    /// `run_dispatch` — every early return (checkout failure, manifest
    /// rejection, provisioning failure) reaches it — so this asserts the two
    /// halves it must do: remove the service containers, and remove EXACTLY
    /// the one dispatch directory.
    ///
    /// The runtime named here does not exist, which is the point: teardown is
    /// best-effort, so a removal that cannot run must still empty the stack and
    /// must never abort the directory cleanup that follows it.
    #[tokio::test]
    async fn cleanup_tears_down_services_and_removes_exactly_one_directory() {
        let base = std::env::temp_dir().join(format!(
            "ci-cleanup-test-{}-{}",
            std::process::id(),
            rand::random::<u32>()
        ));
        let dispatch_id = "0198f2b4-2222-7aaa-bbbb-cccccccccccc";
        let repo = "qontinui/qontinui-coord";

        // Inside the cleanup unit: the worktree and a provisioned sibling.
        let dispatch_root = super::super::checkout::ci_dispatch_root(&base, dispatch_id);
        let worktree = super::super::checkout::ci_worktree_path(&base, dispatch_id, repo);
        std::fs::create_dir_all(worktree.join("src")).unwrap();
        std::fs::write(worktree.join("src").join("lib.rs"), "fn main() {}").unwrap();
        let sibling = dispatch_root.join("qontinui-schemas");
        std::fs::create_dir_all(&sibling).unwrap();
        std::fs::write(sibling.join("Cargo.toml"), "[package]").unwrap();

        // OUTSIDE it: a peer dispatch, the warm CI target cache, and the
        // primary checkout. None of these may be touched.
        let peer =
            super::super::checkout::ci_dispatch_root(&base, "0198f2b4-3333-7aaa-bbbb-cccccccccccc");
        std::fs::create_dir_all(&peer).unwrap();
        std::fs::write(peer.join("keep.txt"), "peer").unwrap();
        let warm_target = base.join(".ci-target").join("qontinui-coord");
        std::fs::create_dir_all(&warm_target).unwrap();
        std::fs::write(warm_target.join("keep.txt"), "warm").unwrap();
        let primary = base.join("qontinui-coord");
        std::fs::create_dir_all(&primary).unwrap();
        std::fs::write(primary.join("keep.txt"), "primary").unwrap();

        let mut workspace = DispatchWorkspace::new(&base, repo, dispatch_id);
        workspace.services = super::super::services::ServiceStack::for_test(
            dispatch_id,
            Some("qontinui-no-such-container-runtime"),
            &["qontinui-ci-0198f2b4-2222-7aaa-bbbb-cccccccccccc-redis"],
        );
        // Held across the move, because `cleanup` consumes the workspace and
        // the point of this test is what cleanup DID, not what it left behind.
        let removals = workspace.services.removal_log();
        workspace
            .cleanup(reporting::ResultReported::for_test())
            .await;

        // The services half: cleanup must have issued the forced removal. Its
        // name says "tears down services", so it has to assert that — the
        // earlier version asserted only on the directory.
        assert_eq!(
            removals.lock().unwrap().clone(),
            vec![vec![
                "rm".to_string(),
                "-f".to_string(),
                "-v".to_string(),
                "qontinui-ci-0198f2b4-2222-7aaa-bbbb-cccccccccccc-redis".to_string()
            ]],
            "cleanup must tear down the dispatch's service containers"
        );

        assert!(
            !dispatch_root.exists(),
            "the dispatch root must be removed: {}",
            dispatch_root.display()
        );
        assert!(
            peer.join("keep.txt").exists(),
            "a peer dispatch was removed"
        );
        assert!(
            warm_target.join("keep.txt").exists(),
            "the warm CI target cache was removed"
        );
        assert!(
            primary.join("keep.txt").exists(),
            "the primary checkout was removed"
        );

        let _ = std::fs::remove_dir_all(&base);
    }

    /// The manifest-path structural gate (pre-canonicalize half).
    #[test]
    fn manifest_path_structural_rejections() {
        let wt = std::env::temp_dir(); // any existing dir works for the structural half
        for bad in ["../up.toml", "/abs.toml", "C:\\abs.toml", "a/../../b.toml"] {
            let err = load_manifest(&wt, bad).unwrap_err();
            assert!(
                err.contains("repo-relative") || err.contains("not readable"),
                "{bad}: got {err}"
            );
        }
    }

    // ── The step env scrub, end to end ──────────────────────────────────────

    /// One planted canary per scrub class, plus a positive control outside
    /// every class. Each is a name no non-test runner code reads (`git grep`
    /// at `a5161f4da`): the class canary and the two `QONTINUI_STEP_ENV_*`
    /// names occur nowhere else in the tree, and `QONTINUI_OPERATOR2_PASSWORD`
    /// is only NAMED, by the removal list `terminal::CREDENTIAL_VALUE_ENV_VARS`
    /// and by test code.
    const CLASS_CANARY: &str = "CLAUDE_CODE_SKIP_MANTLE_AUTH";
    const HOST_LIST_CANARY: &str = "QONTINUI_OPERATOR2_PASSWORD";
    const MODEL_CMD_CANARY: &str = "QONTINUI_STEP_ENV_PROBE_MODEL_CMD";
    const KEEP_CANARY: &str = "QONTINUI_STEP_ENV_KEEP_CANARY";
    const CANARIES: [&str; 4] = [
        CLASS_CANARY,
        HOST_LIST_CANARY,
        MODEL_CMD_CANARY,
        KEEP_CANARY,
    ];

    /// A step as the manifest would hand it over. Built directly: the probes
    /// below quote their program text, which the manifest's argv check (a
    /// separate, upstream gate) is not under test here.
    fn probe_step(name: &str, command: Vec<String>) -> CiStep {
        CiStep {
            name: name.to_string(),
            command,
            env: Default::default(),
            timeout_secs: Some(120),
            working_dir: None,
        }
    }

    #[cfg(windows)]
    fn powershell(script: String) -> Vec<String> {
        ["powershell", "-NoProfile", "-NonInteractive", "-Command"]
            .iter()
            .map(|s| s.to_string())
            .chain([script])
            .collect()
    }

    /// The probe: `seen=<NAME>` for each canary that is SET in the step's
    /// environment, then `cfg=<CLAUDE_CONFIG_DIR>` and `done`. It prints names,
    /// never a dump: whenever the scrub is broken the box's real environment
    /// reaches the child, and the sink keeps only `LOG_TAIL_CAP_BYTES` of
    /// tail, which a dump could fill.
    fn env_probe_command() -> Vec<String> {
        #[cfg(not(windows))]
        {
            let program = format!(
                r#"BEGIN {{ n = split("{}", k, " "); for (i = 1; i <= n; i++) if (k[i] in ENVIRON) print "seen=" k[i]; print "cfg=" ENVIRON["CLAUDE_CONFIG_DIR"]; print "done" }}"#,
                CANARIES.join(" ")
            );
            vec!["awk".to_string(), program]
        }
        #[cfg(windows)]
        {
            let names = CANARIES
                .iter()
                .map(|n| format!("'{n}'"))
                .collect::<Vec<_>>()
                .join(",");
            powershell(format!(
                "foreach ($n in {names}) {{ if (Test-Path ('Env:' + $n)) {{ 'seen=' + $n }} }}; \
                 'cfg=' + $env:CLAUDE_CONFIG_DIR; 'done'"
            ))
        }
    }

    /// The stdout lines one step printed, in order, without the
    /// `[<step>:out] ` prefix `pump_lines` adds.
    fn step_out(tail: &str, step: &str) -> Vec<String> {
        let prefix = format!("[{step}:out] ");
        tail.lines()
            .filter_map(|l| l.strip_prefix(prefix.as_str()))
            .map(str::to_string)
            .collect()
    }

    /// Step 2: print `cfg=<CLAUDE_CONFIG_DIR>`, list it (`entry=<name>` per
    /// entry), plant a file `planted` in it, print `S2-PLANTED`, list it again,
    /// print `S2-DONE`. With the variable unset it touches nothing (never
    /// `/planted`).
    fn plant_command() -> Vec<String> {
        #[cfg(not(windows))]
        {
            let list = r#"ls -A "$D" | while IFS= read -r e; do echo "entry=$e"; done"#;
            vec![
                "sh".to_string(),
                "-c".to_string(),
                format!(
                    r#"D=${{CLAUDE_CONFIG_DIR:-}}; echo "cfg=$D"; if [ -n "$D" ]; then {list}; touch "$D/planted"; echo S2-PLANTED; {list}; fi; echo S2-DONE"#
                ),
            ]
        }
        #[cfg(windows)]
        {
            let list =
                "Get-ChildItem -Force -LiteralPath $d | ForEach-Object { 'entry=' + $_.Name }";
            powershell(format!(
                "$d = $env:CLAUDE_CONFIG_DIR; 'cfg=' + $d; if ($d) {{ {list}; \
                 New-Item -ItemType File -Path (Join-Path $d 'planted') | Out-Null; \
                 'S2-PLANTED'; {list} }}; 'S2-DONE'"
            ))
        }
    }

    /// Step 3: print `cfg=<CLAUDE_CONFIG_DIR>`, then `dir-ok` when that is an
    /// existing directory, then list it (`entry=<name>` per entry), then print
    /// `S3-DONE`.
    fn list_command() -> Vec<String> {
        #[cfg(not(windows))]
        {
            vec![
                "sh".to_string(),
                "-c".to_string(),
                r#"D=${CLAUDE_CONFIG_DIR:-}; echo "cfg=$D"; if [ -d "$D" ]; then echo dir-ok; fi; if [ -n "$D" ]; then ls -A "$D" | while IFS= read -r e; do echo "entry=$e"; done; fi; echo S3-DONE"#
                    .to_string(),
            ]
        }
        #[cfg(windows)]
        {
            powershell(
                "$d = $env:CLAUDE_CONFIG_DIR; 'cfg=' + $d; \
                 if ($d -and (Test-Path -LiteralPath $d -PathType Container)) { 'dir-ok' }; \
                 if ($d) { Get-ChildItem -Force -LiteralPath $d | \
                 ForEach-Object { 'entry=' + $_.Name } }; 'S3-DONE'"
                    .to_string(),
            )
        }
    }

    /// THE POPULATION'S PATH, end to end, entering at `run_step` (which the
    /// convention test below pins as `run_dispatch`'s only step path): a
    /// credential the RUNNER process holds never reaches a CI step, whichever
    /// class it belongs to, and every step gets `CLAUDE_CONFIG_DIR` pointed at
    /// an empty directory of its own under the dispatch root, so what step 2
    /// plants is not where step 3 is pointed. A step whose empty directory
    /// cannot be made does not run at all.
    #[tokio::test]
    async fn a_ci_step_inherits_no_scrubbed_credential_and_gets_an_empty_config_dir() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let dispatch_id = "step-env-e2e";
        let dispatch_root = super::super::checkout::ci_dispatch_root(root, dispatch_id);
        let worktree =
            super::super::checkout::ci_worktree_path(root, dispatch_id, "qontinui/qontinui-runner");
        std::fs::create_dir_all(&worktree).unwrap();
        // Step 4's dispatch root is a regular file, so no empty config dir can
        // be made under it.
        let file_root = root.join("dispatch-root-is-a-file");
        std::fs::write(&file_root, "x").unwrap();
        let dispatch_env = DispatchEnv::build(
            1,
            1,
            &root.join(".ci-target").join("qontinui-runner"),
            &[],
            &[],
        );
        let cancel = CancellationToken::new();
        // A coord base nothing listens on: the sink's flusher fails and drops,
        // and the tail ring still records every line.
        let sink = ProgressSink::start(
            "http://127.0.0.1:9".to_string(),
            dispatch_id.to_string(),
            cancel.clone(),
        );

        let env_guard = crate::test_env::env_lock();
        let restore = crate::test_env::EnvVarRestore::capture(&CANARIES);
        for name in CANARIES {
            std::env::set_var(name, "planted-dummy-value");
        }
        // Inside the lock: cgroup discovery reads `QONTINUI_CI_CGROUP_ROOT`.
        let ci_job = CiJob::create(dispatch_id);
        let steps = [
            (
                probe_step("s1", env_probe_command()),
                dispatch_root.as_path(),
            ),
            (probe_step("s2", plant_command()), dispatch_root.as_path()),
            (probe_step("s3", list_command()), dispatch_root.as_path()),
            (probe_step("s4", env_probe_command()), file_root.as_path()),
        ];
        let mut outcomes = Vec::new();
        for (step_index, (step, step_dispatch_root)) in steps.iter().enumerate() {
            outcomes.push(
                run_step(
                    step,
                    &dispatch_env,
                    step_dispatch_root,
                    step_index,
                    &worktree,
                    &ci_job,
                    &sink,
                    &cancel,
                )
                .await,
            );
        }
        // Restore, then release, BEFORE `finish()`: on a dead-port sink with
        // no device JWT it takes seconds, and every env-touching test in the
        // binary would queue behind this lock for them. The job goes first,
        // still inside the lock: it holds `ci_node`'s process-wide dispatch
        // counts (a containment, and an uncontained run when it could not
        // make one), and a slice-telemetry test that takes the lock next would
        // read them as a CI job running beside session work.
        drop(ci_job);
        drop(restore);
        drop(env_guard);

        let tail = sink.finish().await;
        let [out1, out2, out3, out4] = ["s1", "s2", "s3", "s4"].map(|s| step_out(&tail, s));
        assert_eq!(
            outcomes,
            [
                StepOutcome::Success,
                StepOutcome::Success,
                StepOutcome::Success,
                StepOutcome::Failure
            ],
            "steps 1-3 must run and step 4 must not: s1 {out1:?}, s2 {out2:?}, s3 {out3:?}, s4 {out4:?}"
        );
        // A missing sentinel means that step never ran to its end: UNKNOWN,
        // never "nothing leaked".
        assert!(
            out1.iter().any(|l| l == "done"),
            "step 1 printed no `done`: {out1:?}"
        );
        assert_eq!(
            out2.last().map(String::as_str),
            Some("S2-DONE"),
            "step 2 did not finish: {out2:?}"
        );
        assert_eq!(
            out3.last().map(String::as_str),
            Some("S3-DONE"),
            "step 3 did not finish: {out3:?}"
        );

        let seen: Vec<&str> = out1
            .iter()
            .filter_map(|l| l.strip_prefix("seen="))
            .collect();
        assert!(
            seen.contains(&KEEP_CANARY),
            "the positive control did not reach the step, so the probe proves nothing: {seen:?}"
        );
        let leaked: Vec<&str> = seen.into_iter().filter(|n| *n != KEEP_CANARY).collect();
        assert!(
            leaked.is_empty(),
            "a scrubbed name reached a CI step: {leaked:?}"
        );

        // Every step got a pinned CLAUDE_CONFIG_DIR inside the dispatch unit
        // cleanup deletes, whatever this test process's own value is.
        let parent = dispatch_root.join(".ci-claude-config");
        let cfg_of = |out: &[String]| -> Vec<String> {
            out.iter()
                .filter_map(|l| l.strip_prefix("cfg="))
                .map(str::to_string)
                .collect()
        };
        let cfgs = [cfg_of(&out1), cfg_of(&out2), cfg_of(&out3)];
        for (step_index, cfg) in cfgs.iter().enumerate() {
            assert!(
                cfg.len() == 1 && !cfg[0].is_empty() && Path::new(&cfg[0]).starts_with(&parent),
                "step {} did not get a pinned CLAUDE_CONFIG_DIR under {}: {cfg:?}",
                step_index + 1,
                parent.display()
            );
        }
        // Each step's own (distinct indexes, so distinct paths): a process step 2
        // left running would write into a directory step 3 is not pointed at.
        for (step_index, cfg) in cfgs.iter().enumerate() {
            assert_eq!(
                cfg[0],
                parent.join(step_index.to_string()).to_string_lossy(),
                "step {} is not in its own per-step config dir",
                step_index + 1
            );
        }

        let without_cfg = |out: &[String]| -> Vec<String> {
            out.iter()
                .filter(|l| !l.starts_with("cfg="))
                .cloned()
                .collect()
        };
        assert_eq!(
            without_cfg(&out2),
            ["S2-PLANTED", "entry=planted", "S2-DONE"],
            "step 2 must find its dir empty, then see only the file it planted"
        );
        assert_eq!(
            without_cfg(&out3),
            ["dir-ok", "S3-DONE"],
            "step 3's dir must exist and be empty: it is not step 2's"
        );

        assert!(
            tail.lines()
                .any(|l| l.starts_with("[ci-node] step s4: ") && l.contains(".ci-claude-config")),
            "step 4 failed without saying it could not make its empty config dir"
        );
        assert!(
            out4.is_empty(),
            "step 4 ran although no empty config dir could be made: {out4:?}"
        );
    }

    /// The scrub's order, observed on the built command through the production
    /// fn both spawn paths call: every removal reads `None`, except
    /// `CLAUDE_CONFIG_DIR`, which `envs` sets AFTER the removals, so the step
    /// gets the pinned directory rather than nothing.
    #[test]
    fn apply_step_env_removes_before_it_sets_so_the_pinned_config_dir_survives() {
        let tmp = tempfile::tempdir().unwrap();
        let pinned = tmp
            .path()
            .join(".ci-claude-config")
            .to_string_lossy()
            .into_owned();
        let removals = [
            "ANTHROPIC_API_KEY",
            "CLAUDE_CONFIG_DIR",
            "QONTINUI_OPERATOR2_PASSWORD",
            "DOCS_EVAL_MODEL_CMD",
        ]
        .map(OsString::from);
        let envs = vec![
            ("CI".to_string(), "true".to_string()),
            ("CLAUDE_CONFIG_DIR".to_string(), pinned.clone()),
        ];
        // Inside the lock: cgroup discovery reads `QONTINUI_CI_CGROUP_ROOT`,
        // and the job holds `ci_node`'s process-wide dispatch counts, which a
        // slice-telemetry test holding the lock must not see move, so it is
        // made and dropped while the lock is held.
        let env = crate::test_env::env_lock();
        let ci_job = CiJob::create("apply-step-env-test");
        let mut cmd = build_step_command("probe", &[]);
        apply_step_env(&mut cmd, tmp.path(), &removals, &envs, &ci_job);
        drop(ci_job);
        drop(env);

        let set: std::collections::HashMap<String, Option<String>> = cmd
            .as_std()
            .get_envs()
            .map(|(k, v)| {
                (
                    k.to_string_lossy().into_owned(),
                    v.map(|v| v.to_string_lossy().into_owned()),
                )
            })
            .collect();
        for name in [
            "ANTHROPIC_API_KEY",
            "QONTINUI_OPERATOR2_PASSWORD",
            "DOCS_EVAL_MODEL_CMD",
        ] {
            assert_eq!(
                set.get(name),
                Some(&None),
                "{name} must be removed: {set:?}"
            );
        }
        assert_eq!(
            set.get("CLAUDE_CONFIG_DIR"),
            Some(&Some(pinned)),
            "the pinned config dir must be SET after the removals"
        );
        assert_eq!(set.get("CI"), Some(&Some("true".to_string())));
    }

    /// The fn a line of `executor.rs` defines, if it defines one:
    /// `[pub(crate) ][async ]fn <ident>`. Anything else in front of `fn` (an
    /// expression, a string, an attribute) is not a definition.
    fn fn_defined_on(code: &str) -> Option<String> {
        let mut words = code.split_whitespace().skip_while(|word| {
            matches!(
                *word,
                "pub" | "pub(crate)" | "pub(super)" | "async" | "const" | "unsafe"
            )
        });
        if words.next()? != "fn" {
            return None;
        }
        let ident: String = words
            .next()?
            .chars()
            .take_while(|c| c.is_alphanumeric() || *c == '_')
            .collect();
        (!ident.is_empty()).then_some(ident)
    }

    /// The callee path of every call on one line of CODE (comments removed,
    /// literals emptied): the run of identifier characters and `::` just before
    /// each `(`, such as `crate::process_helpers::tokio_no_window`. A turbofish
    /// is skipped first, so `new::<&str>(` is a call of `new`. A `(` after
    /// anything else (a space, `)`, `!`, a `>` that closes no turbofish) names
    /// no callee, and a definition (`fn x(`) is not a call.
    fn callees(code: &str) -> Vec<String> {
        let mut out = Vec::new();
        for (at, c) in code.char_indices() {
            if c != '(' {
                continue;
            }
            let before = code.get(..at).unwrap_or("");
            let before = before
                .strip_suffix('>')
                .and_then(|b| b.rfind("::<"))
                .and_then(|i| before.get(..i))
                .unwrap_or(before);
            let Some(start) = before
                .char_indices()
                .rev()
                .take_while(|(_, ch)| ch.is_alphanumeric() || *ch == '_' || *ch == ':')
                .last()
                .map(|(i, _)| i)
            else {
                continue;
            };
            let path = before.get(start..).unwrap_or("").trim_start_matches(':');
            let lead = before.get(..start).unwrap_or("").trim_end();
            let is_definition = lead
                .strip_suffix("fn")
                .is_some_and(|rest| !rest.ends_with(|ch: char| ch.is_alphanumeric() || ch == '_'));
            if !path.is_empty() && !is_definition {
                out.push(path.to_string());
            }
        }
        out
    }

    /// Every call in `src`, as `(enclosing fn, callee path)`, in order. The
    /// text is read as CODE only, through the lexer the lib's own source
    /// guards use (`process_helpers::code_lexer`): comments are removed and
    /// string and char literals emptied, with a block comment or a string
    /// carried from one line into the next, so a mention in a comment or a
    /// literal is never a call. The enclosing fn is the nearest `fn` defined
    /// above the call, which holds in this file: it defines no fn inside
    /// another.
    fn calls_in(src: &str) -> Vec<(String, String)> {
        use crate::process_helpers::code_lexer::{code_only_from, Lex};
        let mut lex = Lex::Code;
        let mut current = String::new();
        let mut out = Vec::new();
        for line in src.lines() {
            let code = code_only_from(line, &mut lex);
            if let Some(defined) = fn_defined_on(code.trim_start()) {
                current = defined;
            }
            out.extend(
                callees(&code)
                    .into_iter()
                    .map(|callee| (current.clone(), callee)),
            );
        }
        out
    }

    /// Whether `path` names `tail`, by whole segments: `run_step` and
    /// `super::run_step` do, `run_step_unpinned` does not.
    fn path_is(path: &str, tail: &str) -> bool {
        path == tail || path.ends_with(&format!("::{tail}"))
    }

    /// The enclosing fn of every call of `tail` in `src`'s code, in order.
    fn calls_of(src: &str, tail: &str) -> Vec<String> {
        calls_in(src)
            .into_iter()
            .filter(|(_, callee)| path_is(callee, tail))
            .map(|(enclosing, _)| enclosing)
            .collect()
    }

    /// The process builders and runners `process_helpers` exports, by name, so
    /// an unqualified call after a `use` is caught too. A trailing `*` is a
    /// prefix.
    // Mirrors `process_helpers`' exports BY HAND: update it whenever they change.
    const PROCESS_HELPERS_BUILDERS: [&str; 9] = [
        "no_window",
        "tokio_no_window",
        "cmd_no_window",
        "tokio_cmd_no_window",
        "scrubbed_git",
        "start_detached",
        "run_with_timeout*",
        "output_with_timeout*",
        "run_probe*",
    ];

    /// Whether a callee path, as a DIRECT call by path, constructs or runs a
    /// process: `Command::new`, any call through `process_helpers::`, or a
    /// `process_helpers` builder by name.
    fn builds_a_process(callee: &str) -> bool {
        let name = callee.rsplit("::").next().unwrap_or(callee);
        path_is(callee, "Command::new")
            || callee.contains("process_helpers::")
            || PROCESS_HELPERS_BUILDERS
                .iter()
                .any(|builder| match builder.strip_suffix('*') {
                    Some(prefix) => name.starts_with(prefix),
                    None => name == *builder,
                })
    }

    /// THE STEP PATH IS ONE PATH, in this file. The end-to-end test enters at
    /// `run_step`; this pins, for the production code of this file only, that
    /// `run_dispatch` reaches a step only through it, that `run_step` spawns
    /// only through `spawn_step_child`, that both of `spawn_step_child`'s
    /// commands get the scrub through `apply_step_env`, that
    /// `build_step_command` has no other caller in this file, and that the
    /// only process constructed in this file by a direct call by path is
    /// `build_step_command`'s `process_helpers::tokio_no_window`: no
    /// `Command::new`, no other call through `process_helpers::` and no other
    /// `process_helpers` builder by name ([`PROCESS_HELPERS_BUILDERS`]). Calls
    /// are found in code only, never in a comment or a literal, and a
    /// turbofish is read through. A new caller, a wrapper or a second spawn
    /// path in this file turns it red.
    ///
    /// Out of its reach: a constructor passed as a value
    /// (`.map(Command::new)`), a `use … as` alias, a nested turbofish
    /// (`Command::new::<Vec::<u8>>(`), a qualified-self call
    /// (`<Command>::new(`), and processes run by helpers in OTHER modules this
    /// file calls (`checkout`, `tools`, `canonical`, `tree_kill`). A step
    /// spawned from another module is outside it too
    /// (`env_agent/apply_versions.rs` has an unrelated `run_step`).
    #[test]
    fn the_step_path_is_run_dispatch_then_run_step_then_spawn_step_child() {
        let (production, _) = include_str!("executor.rs")
            .split_once("mod tests {")
            .expect("executor.rs has a `mod tests {`");
        assert_eq!(
            calls_of(production, "run_step"),
            ["run_dispatch"],
            "run_step must be called exactly once, by run_dispatch"
        );
        assert_eq!(
            calls_of(production, "spawn_step_child"),
            ["run_step"],
            "spawn_step_child must be called exactly once, by run_step"
        );
        assert_eq!(
            calls_of(production, "apply_step_env"),
            ["spawn_step_child", "spawn_step_child"],
            "apply_step_env must be called exactly twice, both by spawn_step_child"
        );
        // And no step command is built anywhere else in this file, so none can
        // bypass the scrub on its way to a spawn.
        assert_eq!(
            calls_of(production, "build_step_command"),
            ["spawn_step_child", "spawn_step_child"],
            "build_step_command must be called exactly twice, both by spawn_step_child"
        );
        let process_calls: Vec<String> = calls_in(production)
            .into_iter()
            .filter(|(_, callee)| builds_a_process(callee))
            .map(|(enclosing, callee)| format!("{enclosing} -> {callee}"))
            .collect();
        assert_eq!(
            process_calls,
            ["build_step_command -> crate::process_helpers::tokio_no_window"],
            "the only process this file constructs by a direct call by path must be \
             build_step_command's, and this file calls through process_helpers only in \
             build_step_command"
        );
    }

    /// The scan itself, on synthetic source: the shapes it must catch and the
    /// ones it must ignore, lookalike names among them. A regression in
    /// `path_is`, the `process_helpers::` arm, the builder-name match (exact,
    /// or a prefix on `*`), the turbofish skip, the definition check or the
    /// lexer turns THIS red, instead of quietly changing what the call-path
    /// test above lets through.
    #[test]
    fn the_process_scan_catches_direct_calls_and_ignores_mentions() {
        let src = r#"
fn std_command() {
    let _ = std::process::Command::new("sh");
}
fn tokio_command() {
    let _ = tokio::process::Command::new("sh"); // Command::new( in a comment
}
fn turbofish_command() {
    let _ = std::process::Command::new::<&str>("sh");
}
fn unqualified_builder() {
    use crate::process_helpers::tokio_no_window;
    let _ = tokio_no_window("sh");
}
fn prefixed_runner() {
    let _ = run_with_timeout_detailed(cmd, limit);
}
fn qualified_other() {
    let _ = crate::process_helpers::some_future_runner(x);
}
fn in_a_literal() {
    let _ = "Command::new(";
}
fn in_a_block_comment() {
    /* a comment over several lines
       std::process::Command::new("sh")
       still the comment */
    let _ = 1;
}
fn lookalike() {
    let _ = MyCommand::new();
    let _ = my_tokio_no_window();
}
fn tokio_no_window(program: &str) {}
"#;
        let found: Vec<String> = calls_in(src)
            .into_iter()
            .filter(|(_, callee)| builds_a_process(callee))
            .map(|(enclosing, callee)| format!("{enclosing} -> {callee}"))
            .collect();
        assert_eq!(
            found,
            [
                "std_command -> std::process::Command::new",
                "tokio_command -> tokio::process::Command::new",
                "turbofish_command -> std::process::Command::new",
                "unqualified_builder -> tokio_no_window",
                "prefixed_runner -> run_with_timeout_detailed",
                "qualified_other -> crate::process_helpers::some_future_runner",
            ],
            "the scan missed a direct call, or counted a comment, a literal, a definition or a \
             lookalike name"
        );
    }

    /// Run one step through `run_step` with a fresh fixture and a tail-only
    /// sink, and return its outcome and the sink's tail. Tail-only, not a
    /// dead-port sink: with no device JWT every dead-port POST waits out the
    /// re-mint window. Since #2805 the flusher retries a failed POST once per
    /// `FLUSH_INTERVAL` rather than once per line, but each retry, and the
    /// final drain's two attempts, still pay that wait, so `finish()` would
    /// take seconds per step that this test has no use for.
    #[cfg(unix)]
    async fn run_one_probe_step(dispatch_id: &str, step: CiStep) -> (StepOutcome, String) {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let dispatch_root = super::super::checkout::ci_dispatch_root(root, dispatch_id);
        let worktree =
            super::super::checkout::ci_worktree_path(root, dispatch_id, "qontinui/qontinui-runner");
        std::fs::create_dir_all(&worktree).unwrap();
        let dispatch_env = DispatchEnv::build(
            1,
            1,
            &root.join(".ci-target").join("qontinui-runner"),
            &[],
            &[],
        );
        let cancel = CancellationToken::new();
        let sink = ProgressSink::tail_only();
        // Inside the lock: cgroup discovery reads `QONTINUI_CI_CGROUP_ROOT`,
        // and the job holds `ci_node`'s process-wide dispatch counts (an
        // uncontained run when it could not make a cgroup), which a
        // slice-telemetry test holding the lock must not see move. So the job
        // lives and is dropped inside the lock.
        let env = crate::test_env::env_lock();
        let ci_job = CiJob::create(dispatch_id);
        let outcome = run_step(
            &step,
            &dispatch_env,
            &dispatch_root,
            0,
            &worktree,
            &ci_job,
            &sink,
            &cancel,
        )
        .await;
        drop(ci_job);
        drop(env);
        let tail = sink.finish().await;
        (outcome, tail)
    }

    /// Arming sentinel for the output pump: a line that is not valid UTF-8
    /// shows in the log with U+FFFD in place of the bad byte, and every line
    /// after it is still logged. The old `lines()` pump ended at the first
    /// such line and dropped the rest of the step's output silently.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_non_utf8_line_shows_as_a_replacement_character_and_the_log_goes_on() {
        let (outcome, tail) = run_one_probe_step(
            "non-utf8-line",
            probe_step(
                "bytes",
                vec!["printf".to_string(), r"a\n\377\nb\n".to_string()],
            ),
        )
        .await;
        let out = step_out(&tail, "bytes");
        assert_eq!(outcome, StepOutcome::Success, "{tail}");
        assert_eq!(out, ["a", "\u{FFFD}", "b"], "{tail}");
    }

    /// A step that keeps writing past a non-UTF-8 line, well beyond the pipe
    /// buffer, still succeeds and its log runs to its last line: the pump keeps
    /// draining the pipe, so the writer is never cut off by a closed read end
    /// (the old pump's exit was SIGPIPE, 141). The tail ring keeps only
    /// `LOG_TAIL_CAP_BYTES`, so neither the line count nor the first line is
    /// asserted.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_step_writing_past_a_non_utf8_line_succeeds_to_its_last_line() {
        let (outcome, tail) = run_one_probe_step(
            "non-utf8-flood",
            probe_step(
                "flood",
                vec![
                    "sh".to_string(),
                    "-c".to_string(),
                    r"printf 'x\377\n'; seq 1 40000".to_string(),
                ],
            ),
        )
        .await;
        let out = step_out(&tail, "flood");
        let ci_node: Vec<&str> = tail
            .lines()
            .filter(|l| l.starts_with("[ci-node]"))
            .collect();
        assert_eq!(
            outcome,
            StepOutcome::Success,
            "last: {:?}, ci-node lines: {ci_node:#?}",
            out.last()
        );
        assert_eq!(
            out.last().map(String::as_str),
            Some("40000"),
            "{ci_node:#?}"
        );
        assert!(
            tail.lines().all(|l| !l.contains("read error")),
            "{ci_node:#?}"
        );
    }
}
