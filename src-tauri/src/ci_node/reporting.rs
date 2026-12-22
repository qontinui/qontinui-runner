//! Progress streaming + result POSTs for CI dispatches.
//!
//! Wire contract (pinned):
//! - `POST {coord}/coord/ci/dispatches/{dispatch_id}/progress` with
//!   `{"lines": ["..."], "progress_seq": N}` — batched (2s / 50 lines),
//!   `progress_seq` strictly monotonic per dispatch.
//! - `POST {coord}/coord/ci/dispatches/{dispatch_id}/result` with
//!   `{"conclusion", "summary": {"steps": [...]}, "log_tail",
//!   "test_results": {"format", "raw"}?}` — retried with backoff (the same
//!   never-drop-the-verdict discipline as the agent log POST retry queue;
//!   coord's lease sweeper covers the truly-lost case). Coord answers
//!   `{"state", "test_results": {parsed, persisted, failed} | {rejected} |
//!   null}`.
//!
//! `test_results` carries this dispatch's JUnit report and NOTHING that says
//! what it is about — no repo, no head sha, no tenant. Coord attributes it
//! from its own dispatch row. That is what lets this lane use the device JWT
//! rather than the fleet-wide `COORD_INGEST_TOKEN`, which must never be
//! shipped to a customer machine; see [`super::junit`] before changing it.
//!
//! Auth posture: **device-JWT bearer on every POST** (plan §4.3). Coord
//! mounts both routes behind `require_jwt` and 403s any caller whose JWT
//! `device_id`/`tenant_id` claims don't match the dispatch row's assignee
//! (`ci_dispatch::authorize_caller`) — an unauthenticated POST is a
//! guaranteed 401, so the bearer is load-bearing, not optional. The token is
//! resolved fresh per POST from the same slot the device-JWT refresher keeps
//! warm (`coord_mcp::read_usable_device_jwt`, with a bounded kick-and-wait
//! fallback), so a multi-hour build outliving one 4h token still reports.
//!
//! Both routes answer `{"state": <ledger state>}`. A TERMINAL state on a
//! progress response (`lost` after a lease expiry, `cancelled` after a
//! sweep) means coord no longer wants this build — the flusher cancels the
//! dispatch's token so the executor stops burning the machine.
//!
//! # Keeping coord's lease alive (plan `2026-09-27-ci-node-shadow-dispatch-never-passes-checkout-race-lost-leases-unfiltered-selection` Phase 3)
//!
//! Coord's dispatch lease is 15 minutes and ONLY a progress POST renews it.
//! Two gaps let it lapse under a healthy runner:
//!
//! - **A silent build step.** The flusher used to POST only when a line was
//!   pending, so a step that printed nothing for 15 minutes (the final
//!   `Compiling qontinui-runner` of a cold `cargo test`, a quiet test binary)
//!   lost its lease mid-build; the next line then read back `lost` and
//!   cancelled a build that was working.
//!   The flusher now sends an empty keepalive batch every
//!   [`BUILD_KEEPALIVE_INTERVAL`] while the build is open. A hung step stays
//!   bounded by its manifest `timeout_secs`, and a dead runner stops sending,
//!   so the lease still catches both.
//! - **A deferred dispatch.** A dispatch held in the admission queue made no
//!   coord contact at all until admitted. [`post_queued_heartbeat`] renews its
//!   lease with `phase: "queued"`, which coord honours WITHOUT promoting it to
//!   `running` or stamping `started_at`.

use serde::Serialize;
use std::collections::VecDeque;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;
use tracing::{debug, warn};

/// Flush when this many lines are pending…
pub(crate) const FLUSH_MAX_LINES: usize = 50;
/// …or when this much time has passed since the last flush.
pub(crate) const FLUSH_INTERVAL: Duration = Duration::from_secs(2);
/// With no lines pending, POST an EMPTY batch this often so coord's 15-minute
/// dispatch lease survives a step that prints nothing (see the module doc).
/// Fifteen renewals per lease: one lost POST, or ten, still cannot let it lapse.
pub(crate) const BUILD_KEEPALIVE_INTERVAL: Duration = Duration::from_secs(60);
/// Bound on lines buffered while coord is unreachable (drop-oldest).
const RETRY_QUEUE_CAP_LINES: usize = 5_000;
/// Log-tail ring budget (~32 KB, per the contract).
pub(crate) const LOG_TAIL_CAP_BYTES: usize = 32 * 1024;
/// Result POST retry schedule (seconds).
const RESULT_RETRY_SECS: &[u64] = &[2, 4, 8, 16, 32];

/// Decide whether a pending batch should flush. Pure, unit-tested.
///
/// `backing_off` is true while the last POST failed: the batch-size trigger
/// is then suspended and only [`FLUSH_INTERVAL`] re-arms a POST. Without it a
/// backlog past [`FLUSH_MAX_LINES`] re-POSTs once per received line, and each
/// failed POST can cost a 10 s timeout or a device-JWT re-mint wait, so a
/// chatty step against an unreachable coord kept `finish()` (and with it the
/// result POST) waiting for hours.
pub(crate) fn should_flush(
    pending_lines: usize,
    elapsed_since_last: Duration,
    backing_off: bool,
) -> bool {
    pending_lines > 0
        && ((!backing_off && pending_lines >= FLUSH_MAX_LINES)
            || elapsed_since_last >= FLUSH_INTERVAL)
}

/// Decide whether an idle flusher should send a lease keepalive. Pure,
/// unit-tested. Only when NOTHING is pending: a pending batch renews the lease
/// on its own, and a keepalive racing it would just be a second POST.
pub(crate) fn should_keepalive(pending_lines: usize, since_last_post: Duration) -> bool {
    pending_lines == 0 && since_last_post >= BUILD_KEEPALIVE_INTERVAL
}

/// Coord's terminal dispatch-ledger states (mirrors `ci_dispatch::is_terminal`
/// on the coord side — pinned wire contract). A progress response carrying one
/// of these means coord will accept no further writes for this dispatch.
pub(crate) fn is_terminal_dispatch_state(state: &str) -> bool {
    matches!(state, "succeeded" | "failed" | "lost" | "cancelled")
}

/// Did a 2xx progress response renew the dispatch's lease? Only when its body
/// parses to a NON-terminal state: a terminal one is coord's answer for a
/// dispatch it already marked lost/cancelled (no lease touched), and an
/// unparseable body proves nothing.
pub(crate) fn progress_response_renews_lease(body: &str) -> bool {
    parse_response_state(body).is_some_and(|s| !is_terminal_dispatch_state(&s))
}

/// Extract `{"state": ...}` from an ingest-route response body.
fn parse_response_state(body: &str) -> Option<String> {
    serde_json::from_str::<serde_json::Value>(body)
        .ok()?
        .get("state")?
        .as_str()
        .map(|s| s.to_string())
}

/// Resolve the device-JWT bearer for one ingest POST: the cheap fresh-read
/// first, then the bounded kick-and-wait remint. `None` (rare — an unpaired
/// or auth-wedged device) makes the caller treat the POST as failed so the
/// retry machinery keeps the payload.
pub(super) async fn device_bearer() -> Option<String> {
    if let Some(t) = crate::coord_mcp::read_usable_device_jwt().await {
        return Some(t);
    }
    crate::coord_mcp::await_device_jwt_remint().await
}

// The result-POST classifier — `PostDisposition` + `result_post_disposition` —
// MOVED to `qontinui_runner_lib::http_disposition` (plan
// `2026-08-31-plan-adapter-retry-classification-unified`, Phase 2). It was
// sole-sited here; `plan_workunit_adapter` needs the identical
// structural-vs-transient judgement on its coord writes and lives in the LIB
// crate, which cannot import from this bin's module tree. Imported rather than
// re-implemented so there is exactly ONE definition and the two consumers
// cannot drift. Behaviour here is unchanged, including the non-negotiable
// `401 | 408 | 429 -> Retry` carve-out; `result_disposition_policy` below is the
// unedited test that says so.
use qontinui_runner_lib::http_disposition::{result_post_disposition, PostDisposition};

/// Bounded byte-ring of the newest log lines (the result POST's `log_tail`).
pub(crate) struct TailRing {
    lines: VecDeque<String>,
    bytes: usize,
    cap: usize,
}

impl TailRing {
    pub(crate) fn new(cap: usize) -> Self {
        Self {
            lines: VecDeque::new(),
            bytes: 0,
            cap,
        }
    }

    pub(crate) fn push(&mut self, line: &str) {
        let cost = line.len() + 1; // +1 for the joining newline
        self.lines.push_back(line.to_string());
        self.bytes += cost;
        while self.bytes > self.cap {
            match self.lines.pop_front() {
                Some(dropped) => self.bytes -= dropped.len() + 1,
                None => break,
            }
        }
    }

    pub(crate) fn contents(&self) -> String {
        let mut out = String::with_capacity(self.bytes);
        for line in &self.lines {
            out.push_str(line);
            out.push('\n');
        }
        out
    }
}

#[derive(Serialize)]
struct ProgressBody<'a> {
    lines: &'a [String],
    progress_seq: u64,
}

/// One step's row in the result summary.
#[derive(Debug, Clone, Serialize)]
pub(crate) struct StepSummary {
    pub name: String,
    /// `success` | `failure` | `cancelled`.
    pub conclusion: String,
    pub duration_secs: u64,
}

/// Streaming sink for one dispatch: `push()` lines from any task; a
/// dedicated flusher batches them to the progress route with a monotonic
/// `progress_seq` and an on-failure retry queue. `finish()` closes the
/// stream, drains what it can, and hands back the log tail.
pub(crate) struct ProgressSink {
    tx: mpsc::UnboundedSender<String>,
    tail: Arc<Mutex<TailRing>>,
    flusher: tokio::task::JoinHandle<()>,
}

impl ProgressSink {
    /// `cancel` is the dispatch's cancellation token: when a progress
    /// response reports a TERMINAL ledger state (coord swept the lease or an
    /// operator cancelled), the flusher cancels it so the executor stops.
    pub(crate) fn start(
        coord_base: String,
        dispatch_id: String,
        cancel: CancellationToken,
    ) -> Self {
        let (tx, rx) = mpsc::unbounded_channel::<String>();
        let tail = Arc::new(Mutex::new(TailRing::new(LOG_TAIL_CAP_BYTES)));
        let flusher = tokio::spawn(flusher_loop(coord_base, dispatch_id, rx, cancel));
        Self { tx, tail, flusher }
    }

    /// TEST-ONLY sink with no coord: the tail ring records every line and the
    /// flusher only drains the channel, so a test's `finish()` never waits
    /// on a dead-port POST, its retry, or a device-JWT re-mint.
    #[cfg(test)]
    pub(crate) fn tail_only() -> Self {
        let (tx, mut rx) = mpsc::unbounded_channel::<String>();
        let tail = Arc::new(Mutex::new(TailRing::new(LOG_TAIL_CAP_BYTES)));
        let flusher = tokio::spawn(async move { while rx.recv().await.is_some() {} });
        Self { tx, tail, flusher }
    }

    /// Record one output line (tail ring + progress batch). Never blocks.
    pub(crate) fn push(&self, line: &str) {
        if let Ok(mut tail) = self.tail.lock() {
            tail.push(line);
        }
        // A closed channel means finish() already ran — tail-only is fine.
        let _ = self.tx.send(line.to_string());
    }

    /// A cloneable line-pusher for the stdout/stderr pump tasks.
    pub(crate) fn pusher(&self) -> LinePusher {
        LinePusher {
            tx: self.tx.clone(),
            tail: self.tail.clone(),
        }
    }

    /// Close the stream, wait for the flusher to drain, return the tail.
    pub(crate) async fn finish(self) -> String {
        drop(self.tx);
        if let Err(e) = self.flusher.await {
            warn!("ci_node: progress flusher join failed: {e}");
        }
        self.tail.lock().map(|t| t.contents()).unwrap_or_default()
    }
}

/// Clone-able handle for pump tasks (same behavior as [`ProgressSink::push`]).
#[derive(Clone)]
pub(crate) struct LinePusher {
    tx: mpsc::UnboundedSender<String>,
    tail: Arc<Mutex<TailRing>>,
}

impl LinePusher {
    pub(crate) fn push(&self, line: &str) {
        if let Ok(mut tail) = self.tail.lock() {
            tail.push(line);
        }
        let _ = self.tx.send(line.to_string());
    }
}

/// Flusher for a live dispatch: [`run_flusher`] driven by the progress-route
/// POST.
async fn flusher_loop(
    coord_base: String,
    dispatch_id: String,
    rx: mpsc::UnboundedReceiver<String>,
    cancel: CancellationToken,
) {
    let url = format!(
        "{}/coord/ci/dispatches/{}/progress",
        coord_base.trim_end_matches('/'),
        dispatch_id
    );
    let client = qontinui_runner_lib::outbound_net::client_builder()
        .timeout(Duration::from_secs(10))
        .build()
        .ok();
    let client = Arc::new(client);
    let url = Arc::new(url);
    let id = Arc::new(dispatch_id);
    let post = {
        let id = id.clone();
        move |batch: Vec<String>, seq: u64| {
            let (client, url, id, cancel) =
                (client.clone(), url.clone(), id.clone(), cancel.clone());
            async move { post_batch(&client, &url, &batch, seq, &id, &cancel).await }
        }
    };
    run_flusher(rx, &id, post).await;
}

/// One authenticated batch POST. `true` = coord accepted the batch
/// (drop it from the queue) — including the terminal-state case, where
/// coord accepted nothing but never will (re-sending is pointless), so
/// the token is cancelled and the lines are surrendered.
async fn post_batch(
    client: &Option<reqwest::Client>,
    url: &str,
    batch: &[String],
    seq: u64,
    dispatch_id: &str,
    cancel: &CancellationToken,
) -> bool {
    let Some(client) = client else { return false };
    let Some(bearer) = device_bearer().await else {
        debug!("ci_node: no device JWT for progress POST (dispatch {dispatch_id})");
        return false;
    };
    let body = ProgressBody {
        lines: batch,
        progress_seq: seq,
    };
    // coord-auth-exempt(device-jwt-required): resolves the device JWT through
    // `coord_mcp::read_usable_device_jwt` + `await_device_jwt_remint`, which can
    // AWAIT a re-mint. The synchronous helper cannot, so routing this through it
    // would drop progress lines during a token rotation.
    match client
        .post(url)
        .bearer_auth(bearer)
        .json(&body)
        .send()
        .await
    {
        Ok(resp) if resp.status().is_success() => {
            if let Ok(text) = resp.text().await {
                // Only a parsed NON-terminal state renewed this dispatch's
                // lease; the systemd watchdog gate ages build guards by it.
                if progress_response_renews_lease(&text) {
                    crate::sd_notify::note_ci_lease_renewed();
                }
                if let Some(state) = parse_response_state(&text) {
                    if is_terminal_dispatch_state(&state) && !cancel.is_cancelled() {
                        warn!(
                            "ci_node: coord reports dispatch {dispatch_id} already terminal \
                             ({state}) — cancelling the local build"
                        );
                        cancel.cancel();
                    }
                }
            }
            true
        }
        Ok(resp) => {
            debug!(
                "ci_node: progress POST for dispatch {dispatch_id} returned {}",
                resp.status()
            );
            false
        }
        Err(e) => {
            debug!("ci_node: progress POST for dispatch {dispatch_id} failed: {e}");
            false
        }
    }
}

/// Flusher: accumulate lines; POST a batch every [`FLUSH_INTERVAL`] or
/// [`FLUSH_MAX_LINES`]; on POST failure keep the lines queued (bounded,
/// drop-oldest) and retry once [`FLUSH_INTERVAL`] has passed — never once per
/// newly received line (see [`should_flush`]). The `forward_stream` retry-
/// queue discipline. While the stream is open and nothing is pending, send an
/// EMPTY keepalive batch after [`BUILD_KEEPALIVE_INTERVAL`] of silence so a
/// quiet step keeps coord's lease (see [`should_keepalive`]). Exits after the
/// channel closes and a final drain pass. `post` returns `true` when the batch
/// is settled (drop it from the queue).
async fn run_flusher<P, F>(mut rx: mpsc::UnboundedReceiver<String>, dispatch_id: &str, mut post: P)
where
    P: FnMut(Vec<String>, u64) -> F,
    F: std::future::Future<Output = bool>,
{
    let mut pending: VecDeque<String> = VecDeque::new();
    let mut seq: u64 = 0;
    let mut last_flush = tokio::time::Instant::now();
    // When a progress POST was last ATTEMPTED — the keepalive clock.
    // `last_flush` cannot serve: the idle timer arm below advances it every
    // FLUSH_INTERVAL precisely so it never reads as "long since a flush".
    let mut last_post = tokio::time::Instant::now();
    let mut open = true;
    let mut backing_off = false;

    while open || !pending.is_empty() {
        if open {
            tokio::select! {
                maybe = rx.recv() => match maybe {
                    Some(line) => {
                        pending.push_back(line);
                        while pending.len() > RETRY_QUEUE_CAP_LINES {
                            pending.pop_front();
                        }
                    }
                    None => open = false,
                },
                _ = tokio::time::sleep_until(last_flush + FLUSH_INTERVAL) => {
                    if pending.is_empty() {
                        // Idle tick with nothing to send: advance the timer
                        // baseline so this branch doesn't hot-loop.
                        last_flush = tokio::time::Instant::now();
                    }
                }
            }
        }
        let closing = !open;
        // An open stream with nothing to say still renews the lease; a closing
        // one is about to send its result, which settles the row outright.
        let keepalive = open && should_keepalive(pending.len(), last_post.elapsed());
        if should_flush(pending.len(), last_flush.elapsed(), backing_off)
            || (closing && !pending.is_empty())
            || keepalive
        {
            // Up to 500 lines per POST — bigger than the 50-line trigger so
            // a backlog built up during a coord blip drains quickly. EMPTY on
            // a keepalive, which coord takes as a lease renewal and nothing
            // else.
            let batch: Vec<String> = pending.iter().take(500).cloned().collect();
            seq += 1;
            let ok = post(batch.clone(), seq).await;
            last_flush = tokio::time::Instant::now();
            last_post = last_flush;
            backing_off = !ok;
            if ok {
                for _ in 0..batch.len() {
                    pending.pop_front();
                }
            } else {
                debug!(
                    "ci_node: progress POST failed (queued {} lines)",
                    pending.len()
                );
                if closing {
                    // Final drain: one bounded retry round, then give up —
                    // the result POST's log_tail still carries the content.
                    // The retry re-sends the same seq (duplicates tolerated;
                    // seq is informational on coord's side).
                    tokio::time::sleep(Duration::from_secs(2)).await;
                    if post(batch.clone(), seq).await {
                        for _ in 0..batch.len() {
                            pending.pop_front();
                        }
                    } else {
                        warn!(
                            "ci_node: dropping {} undeliverable progress lines for dispatch {} \
                             (content preserved in log_tail)",
                            pending.len(),
                            dispatch_id
                        );
                        pending.clear();
                    }
                }
            }
        }
    }
}

/// Proof that a dispatch's result POST has been ATTEMPTED to completion —
/// i.e. coord accepted it, refused it terminally, or the bounded retry
/// schedule was exhausted.
///
/// This is a capability token, not a status: it exists so the dispatch
/// worktree cannot be deleted before the reporting step has run. The report
/// carries the JUnit artifact, and the JUnit artifact lives INSIDE the
/// worktree, so "clean up, then report" silently destroys coord's Tier-7 gate
/// input — the exact bug this type makes unrepresentable. The only way to mint
/// one is [`post_result`], and the only consumer is
/// `executor::DispatchWorkspace::cleanup`.
///
/// Do not derive `Default`, `Clone` or `Copy` on this, and do not construct it
/// outside this module — every one of those would reopen the ordering hole.
#[must_use = "a dispatch's worktree may only be cleaned up once its result has been reported"]
pub(crate) struct ResultReported(());

impl ResultReported {
    /// TEST-ONLY receipt, so `DispatchWorkspace::cleanup` can be exercised
    /// without a coord to POST to. `#[cfg(test)]` keeps the production
    /// ordering guarantee intact: no shipped code path can reach this, so
    /// cleanup still cannot run before a real `post_result`.
    #[cfg(test)]
    pub(crate) fn for_test() -> Self {
        ResultReported(())
    }
}

/// POST the final result, retrying on the [`RESULT_RETRY_SECS`] schedule.
/// `reason` adds a `reason` key next to `steps` (admission rejections,
/// checkout non-verdicts, and `out_of_memory` for a cgroup OOM-killed step).
///
/// `test_results` is this dispatch's captured JUnit artifact
/// ([`super::junit::capture`]). It is a REQUIRED parameter — `None` is
/// spelled explicitly at the call sites that genuinely have no artifact
/// (admission rejections, pre-checkout failures) — because an optional
/// parameter with a default is exactly how the artifact went missing before:
/// the file was emitted, then deleted, and nothing in the type system noticed.
///
/// The artifact carries NO attribution (`{format, raw}` only). Coord derives
/// repo/head-sha/tenant from its own dispatch row, which is why this lane can
/// use the device JWT instead of the fleet-wide `COORD_INGEST_TOKEN` — see
/// [`super::junit`].
pub(crate) async fn post_result(
    coord_base: &str,
    dispatch_id: &str,
    conclusion: &str,
    steps: &[StepSummary],
    reason: Option<&str>,
    log_tail: &str,
    test_results: Option<&super::junit::TestArtifact>,
    // The canonical-configuration verdict. `None` means the gate had not run
    // yet at this exit (the manifest was not even parsed), which is reported
    // as `not_evaluated` — a different statement from `not_requested`, and
    // neither of them an absence for a consumer to interpret.
    canonical: Option<&super::canonical::Outcome>,
) -> ResultReported {
    let url = format!(
        "{}/coord/ci/dispatches/{}/result",
        coord_base.trim_end_matches('/'),
        dispatch_id
    );
    let mut summary = serde_json::json!({ "steps": steps });
    if let Some(r) = reason {
        summary["reason"] = serde_json::Value::String(r.to_string());
    }
    // ALWAYS present, on every conclusion. This is what makes a green produced
    // under a converged toolchain distinguishable from one produced at
    // canonical, and both from one that never made the claim — coord persists
    // `summary` with the dispatch result, so this is the surface an operator
    // reads. Emitting it unconditionally is the point: an optional field would
    // put the reader back to inferring a toolchain claim from an absence.
    summary["canonical"] = match canonical {
        Some(outcome) => outcome.to_json(),
        None => serde_json::json!({ "status": "not_evaluated" }),
    };
    let mut body = serde_json::json!({
        "conclusion": conclusion,
        "summary": summary,
        "log_tail": log_tail,
    });
    if let Some(artifact) = test_results {
        // Serialization of a `{format: &'static str, raw: String}` cannot fail;
        // the `if let` is belt-and-braces so a future field can never turn a
        // reportable verdict into a dropped one.
        if let Ok(v) = serde_json::to_value(artifact) {
            body["test_results"] = v;
        }
    }
    let Ok(client) = qontinui_runner_lib::outbound_net::client_builder()
        .timeout(Duration::from_secs(15))
        .build()
    else {
        warn!("ci_node: reqwest client build failed; result POST skipped");
        return ResultReported(());
    };
    let mut attempts = 0usize;
    loop {
        let mut ok_body: Option<String> = None;
        let status = match device_bearer().await {
            // coord-auth-exempt(device-jwt-required): same remint-awaiting resolver as
            // `post_progress`, and fails closed — a dispatch result must never be filed
            // anonymously, since coord authorises it against the assignee.
            Some(bearer) => match client
                .post(&url)
                .bearer_auth(bearer)
                .json(&body)
                .send()
                .await
            {
                Ok(resp) => {
                    let code = resp.status().as_u16();
                    if (200..300).contains(&code) {
                        ok_body = resp.text().await.ok();
                    }
                    Some(code)
                }
                Err(_) => None,
            },
            None => {
                warn!("ci_node: no device JWT for result POST (dispatch {dispatch_id})");
                None
            }
        };
        match result_post_disposition(status) {
            PostDisposition::Done => {
                debug!("ci_node: result POST ok dispatch={dispatch_id} conclusion={conclusion}");
                // Coord echoes what it did with the artifact. Surfaced at WARN
                // when it rejected one: a runner that captured a report and a
                // coord that stored nothing must be visible HERE, not inferred
                // days later from a fail-closed credibility tier.
                if let Some(note) = test_results_note(ok_body.as_deref(), test_results.is_some()) {
                    warn!("ci_node: dispatch {dispatch_id} {note}");
                }
                return ResultReported(());
            }
            PostDisposition::TerminalConflict => {
                // Coord already holds a terminal state (e.g. the lease
                // sweeper marked it `lost` while we were finishing). The
                // ledger stands — a late result is coord's problem, not a
                // retry loop's (plan §4.5).
                warn!(
                    "ci_node: result POST for dispatch {dispatch_id} conflicted (409) — \
                     coord already recorded a terminal state; dropping"
                );
                return ResultReported(());
            }
            PostDisposition::GiveUp => {
                warn!(
                    "ci_node: result POST for dispatch {dispatch_id} rejected \
                     (status {status:?}) — non-retryable; dropping"
                );
                return ResultReported(());
            }
            PostDisposition::Retry => {}
        }
        if attempts >= RESULT_RETRY_SECS.len() {
            warn!(
                "ci_node: result POST failed after {} attempts for dispatch {} — \
                 coord's dispatch-lease sweeper will mark it lost",
                attempts + 1,
                dispatch_id
            );
            return ResultReported(());
        }
        let delay = RESULT_RETRY_SECS[attempts];
        warn!(
            "ci_node: result POST failed (attempt {}, status {status:?}); retrying in {delay}s",
            attempts + 1
        );
        tokio::time::sleep(Duration::from_secs(delay)).await;
        attempts += 1;
    }
}

/// Turn coord's result-POST response into a WARN-worthy note about the test
/// artifact, or `None` when there is nothing worth saying.
///
/// PURE over the response body so the "did the artifact land?" reporting is
/// unit-testable without a coord. Three cases matter:
/// - we sent an artifact and coord REJECTED it (`{"rejected": reason}`) — loud;
/// - we sent an artifact and coord parsed it into ZERO rows — loud, because a
///   zero-row ingest leaves the credibility tier fail-closed just as an absent
///   artifact would, and the two look identical downstream;
/// - we sent an artifact and coord persisted rows — silent (the happy path).
pub(crate) fn test_results_note(body: Option<&str>, sent_artifact: bool) -> Option<String> {
    if !sent_artifact {
        return None;
    }
    let Some(body) = body else {
        return Some(
            "sent a test-results artifact but coord's response was unreadable — \
             cannot confirm the Tier-7 gate input landed"
                .to_string(),
        );
    };
    let Ok(v) = serde_json::from_str::<serde_json::Value>(body) else {
        return Some(
            "sent a test-results artifact but coord's response was not JSON — \
             cannot confirm the Tier-7 gate input landed"
                .to_string(),
        );
    };
    let Some(tr) = v.get("test_results") else {
        return Some(
            "sent a test-results artifact but coord's response carried no `test_results` key — \
             the coord on the other end predates artifact transport"
                .to_string(),
        );
    };
    if let Some(reason) = tr.get("rejected").and_then(|r| r.as_str()) {
        return Some(format!("test-results artifact REJECTED by coord: {reason}"));
    }
    let persisted = tr.get("persisted").and_then(|p| p.as_u64()).unwrap_or(0);
    if persisted == 0 {
        let parsed = tr.get("parsed").and_then(|p| p.as_u64()).unwrap_or(0);
        return Some(format!(
            "test-results artifact ingested but persisted 0 of {parsed} parsed rows — \
             coord's credibility tier will still fail closed for this head"
        ));
    }
    None
}

/// The body of a queue heartbeat: no lines, `phase: "queued"`. Coord's progress
/// route renews the lease for this phase and writes nothing else, and it
/// REFUSES a queued POST that carries lines, so `lines` is always empty.
#[derive(Serialize)]
struct QueuedHeartbeatBody {
    lines: [&'static str; 0],
    phase: &'static str,
}

/// The wire token coord's `ProgressPhase` reads for a queued dispatch.
pub(crate) const QUEUED_PHASE: &str = "queued";

fn queued_heartbeat_body() -> QueuedHeartbeatBody {
    QueuedHeartbeatBody {
        lines: [],
        phase: QUEUED_PHASE,
    }
}

/// What one queue heartbeat learned.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum QueueHeartbeat {
    /// Coord renewed the lease; keep the dispatch queued.
    Renewed,
    /// Coord already holds a terminal state (`lost`, `cancelled` …): it no
    /// longer wants this dispatch, so the caller drops it from the queue and
    /// reports nothing (the ledger row is settled).
    Terminal(String),
    /// Coord refused the renewal (409 `queued_renewal_refused`): the row is no
    /// longer a not-yet-started dispatch, or it is past coord's queued-age
    /// ceiling. Retrying cannot change either, so the caller releases it.
    Refused,
    /// The POST did not land (no credential, transport error, other non-2xx).
    /// The dispatch stays queued and the next heartbeat tries again.
    Failed(String),
}

/// Classify a heartbeat response. Pure over `(status, body)`, unit-tested.
pub(crate) fn classify_queue_heartbeat(status: u16, body: &str) -> QueueHeartbeat {
    if status == 409 {
        return QueueHeartbeat::Refused;
    }
    if !(200..300).contains(&status) {
        return QueueHeartbeat::Failed(format!("status {status}"));
    }
    match parse_response_state(body) {
        Some(state) if is_terminal_dispatch_state(&state) => QueueHeartbeat::Terminal(state),
        _ => QueueHeartbeat::Renewed,
    }
}

/// The one HTTP client every queue heartbeat shares (10 s request timeout).
///
/// The keeper renews EVERY queued dispatch whose coord advertised the queued
/// phase on each tick (one tick per minute), with at most
/// [`super::admission::QUEUE_HEARTBEAT_CONCURRENCY`] renewals in flight at
/// once, for as long as anything is queued. A client per heartbeat would
/// rebuild the TLS config and connection pool each time and never reuse a
/// connection to coord. `None` if the build failed — a TLS backend that cannot
/// initialise will not succeed on a retry either.
///
/// Idle pooled connections are dropped after 45 s, inside the keeper's 60 s
/// period, so the client does not keep relying on a connection that a proxy
/// or load balancer in front of coord with an idle timeout longer than 45 s
/// may have closed. That is a narrowing, not a guarantee: a proxy that closes
/// sooner can still hand back a stale connection, and such a heartbeat may
/// then fail and be retried on the next tick.
fn queue_heartbeat_client() -> Option<&'static reqwest::Client> {
    static CLIENT: std::sync::OnceLock<Option<reqwest::Client>> = std::sync::OnceLock::new();
    CLIENT
        .get_or_init(|| {
            qontinui_runner_lib::outbound_net::client_builder()
                .timeout(Duration::from_secs(10))
                .pool_idle_timeout(Duration::from_secs(45))
                .build()
                .ok()
        })
        .as_ref()
}

/// Renew coord's lease on a dispatch this runner holds in its admission queue.
/// One attempt, 10 s bound: the admission queue-keeper calls this on a timer
/// far shorter than the lease, so a miss is retried by the next tick rather
/// than here.
pub(crate) async fn post_queued_heartbeat(coord_base: &str, dispatch_id: &str) -> QueueHeartbeat {
    let url = format!(
        "{}/coord/ci/dispatches/{}/progress",
        coord_base.trim_end_matches('/'),
        dispatch_id
    );
    let Some(client) = queue_heartbeat_client() else {
        return QueueHeartbeat::Failed("reqwest client build failed".to_string());
    };
    let Some(bearer) = device_bearer().await else {
        return QueueHeartbeat::Failed("no device JWT".to_string());
    };
    // coord-auth-exempt(device-jwt-required): the same remint-awaiting resolver as
    // the progress flusher and `post_result`; coord authorises the renewal against
    // the dispatch's assignee, so it must never go anonymous.
    match client
        .post(&url)
        .bearer_auth(bearer)
        .json(&queued_heartbeat_body())
        .send()
        .await
    {
        Ok(resp) => {
            let status = resp.status().as_u16();
            let body = resp.text().await.unwrap_or_default();
            classify_queue_heartbeat(status, &body)
        }
        Err(e) => QueueHeartbeat::Failed(format!("transport: {e}")),
    }
}

/// Fire-and-forget a `cancelled` result with a reason and no steps — the
/// admission-rejection path (hard reject / disk floor / cancelled-while-
/// queued).
pub(crate) fn post_cancelled_result_detached(
    coord_base: String,
    dispatch_id: String,
    reason: String,
) {
    tokio::spawn(async move {
        // No artifact by construction: admission rejects BEFORE any checkout
        // exists, so there is no worktree that could have produced a report.
        let _reported = post_result(
            &coord_base,
            &dispatch_id,
            "cancelled",
            &[],
            Some(&reason),
            "",
            None,
            // Admission rejected this before a manifest existed, so the gate
            // could not have run: `not_evaluated`.
            None,
        )
        .await;
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tail_ring_keeps_newest_within_budget() {
        let mut ring = TailRing::new(64);
        for i in 0..100 {
            ring.push(&format!("line-{i:03}"));
        }
        let contents = ring.contents();
        assert!(contents.len() <= 64 + 9, "must stay near budget");
        assert!(contents.contains("line-099"), "newest line must survive");
        assert!(!contents.contains("line-000"), "oldest must be evicted");
    }

    #[test]
    fn tail_ring_single_oversize_line_still_bounded() {
        let mut ring = TailRing::new(16);
        ring.push(&"x".repeat(100));
        // One oversized line: ring holds at most that line, and the next
        // push evicts it.
        ring.push("short");
        let contents = ring.contents();
        assert_eq!(contents, "short\n");
    }

    #[test]
    fn flush_trigger_logic() {
        assert!(
            !should_flush(0, Duration::from_secs(60), false),
            "no lines → no flush"
        );
        assert!(
            !should_flush(1, Duration::from_millis(100), false),
            "young + few → wait"
        );
        assert!(
            should_flush(FLUSH_MAX_LINES, Duration::from_millis(0), false),
            "batch full → flush"
        );
        assert!(
            should_flush(1, FLUSH_INTERVAL, false),
            "interval elapsed → flush"
        );
        assert!(
            !should_flush(FLUSH_MAX_LINES * 10, Duration::from_millis(100), true),
            "backing off after a failed POST → a full batch waits for the interval"
        );
        assert!(
            should_flush(FLUSH_MAX_LINES * 10, FLUSH_INTERVAL, true),
            "backing off → the interval re-arms the retry"
        );
    }

    /// A coord that refuses every progress POST must not be re-POSTed once
    /// per received line: a step pushing thousands of lines would then make
    /// thousands of failing POSTs (each up to a 10 s timeout or a device-JWT
    /// re-mint wait) before `finish()` returned. The old size trigger did
    /// exactly that once the retry queue passed `FLUSH_MAX_LINES`.
    #[tokio::test(start_paused = true)]
    async fn a_failing_coord_is_retried_per_interval_not_per_line() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let (tx, rx) = mpsc::unbounded_channel::<String>();
        for i in 0..5_000 {
            tx.send(format!("line {i}")).unwrap();
        }
        drop(tx);
        let attempts = Arc::new(AtomicUsize::new(0));
        let counter = attempts.clone();
        run_flusher(rx, "test-dispatch", move |_batch, _seq| {
            counter.fetch_add(1, Ordering::SeqCst);
            async { false }
        })
        .await;
        let n = attempts.load(Ordering::SeqCst);
        assert!(
            n <= 4,
            "a refusing coord must be retried per FLUSH_INTERVAL, not per line: {n} POSTs"
        );
    }

    /// The back-off must not cost delivery once coord answers again: while
    /// the step is still writing (channel open), the FLUSH_INTERVAL retry
    /// delivers every line queued during the failure, in order.
    #[tokio::test(start_paused = true)]
    async fn lines_queued_during_a_failure_are_delivered_by_the_interval_retry() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let (tx, rx) = mpsc::unbounded_channel::<String>();
        let calls = Arc::new(AtomicUsize::new(0));
        let delivered = Arc::new(Mutex::new(Vec::<String>::new()));
        let (c, d) = (calls.clone(), delivered.clone());
        let flusher = tokio::spawn(async move {
            run_flusher(rx, "test-dispatch", move |batch, _seq| {
                let first = c.fetch_add(1, Ordering::SeqCst) == 0;
                if !first {
                    d.lock().unwrap().extend(batch);
                }
                async move { !first }
            })
            .await;
        });
        for i in 0..1_200 {
            tx.send(format!("line {i}")).unwrap();
        }
        // Paused clock: this sleep lets the flusher take every line, fail its
        // first POST, then retry on each FLUSH_INTERVAL deadline (all earlier
        // than ours) — 500 lines per POST, so three retries — all before the
        // channel closes.
        tokio::time::sleep(FLUSH_INTERVAL * 5).await;
        {
            let got = delivered.lock().unwrap();
            assert_eq!(
                got.len(),
                1_200,
                "the interval retry delivers the backlog while the step still writes \
                 ({} POSTs)",
                calls.load(Ordering::SeqCst)
            );
            assert_eq!(got.first().map(String::as_str), Some("line 0"));
            assert_eq!(got.last().map(String::as_str), Some("line 1199"));
        }
        drop(tx);
        flusher.await.unwrap();
    }

    /// REGRESSION (plan 2026-09-27 Phase 3), driven end to end under a paused
    /// clock: an open stream with NO lines still reaches coord — one EMPTY batch
    /// per [`BUILD_KEEPALIVE_INTERVAL`] — so a silent step keeps its lease.
    /// Before the keepalive, the flusher posted only pending lines and this saw
    /// zero POSTs.
    #[tokio::test(start_paused = true)]
    async fn a_silent_open_stream_sends_an_empty_keepalive_every_interval() {
        // A fake progress route: records `(when, batch length)` per POST.
        let posts = Arc::new(Mutex::new(Vec::<(tokio::time::Instant, usize)>::new()));
        let (tx, rx) = mpsc::unbounded_channel::<String>();
        let started = tokio::time::Instant::now();
        let task = {
            let posts = posts.clone();
            tokio::spawn(async move {
                run_flusher(rx, "d-keepalive", move |batch, _seq| {
                    posts
                        .lock()
                        .unwrap()
                        .push((tokio::time::Instant::now(), batch.len()));
                    async { true }
                })
                .await
            })
        };

        tokio::time::sleep(BUILD_KEEPALIVE_INTERVAL - Duration::from_secs(5)).await;
        assert!(
            posts.lock().unwrap().is_empty(),
            "nothing is sent before the keepalive interval"
        );
        tokio::time::sleep(Duration::from_secs(10)).await;
        {
            let posts = posts.lock().unwrap();
            assert_eq!(
                posts.len(),
                1,
                "exactly one keepalive by one interval: {posts:?}"
            );
            assert_eq!(posts[0].1, 0, "the keepalive is an EMPTY batch");
            assert!(posts[0].0 - started >= BUILD_KEEPALIVE_INTERVAL);
        }
        tokio::time::sleep(BUILD_KEEPALIVE_INTERVAL).await;
        assert_eq!(posts.lock().unwrap().len(), 2, "and one per interval after");

        drop(tx);
        task.await.expect("flusher exits when the stream closes");
    }

    /// REGRESSION (plan 2026-09-27 Phase 3): a build step that printed nothing
    /// for 15 minutes lost coord's lease mid-build, because the flusher only
    /// POSTed pending lines. An idle flusher must renew within one lease.
    #[test]
    fn an_idle_flusher_renews_the_lease_well_inside_one_lease() {
        assert!(!should_keepalive(0, Duration::from_secs(59)));
        assert!(should_keepalive(0, BUILD_KEEPALIVE_INTERVAL));
        assert!(
            !should_keepalive(3, Duration::from_secs(600)),
            "pending lines renew the lease themselves"
        );
    }

    #[test]
    fn queued_heartbeat_wire_shape_matches_coord_progress_phase() {
        let v = serde_json::to_value(queued_heartbeat_body()).unwrap();
        assert_eq!(v, serde_json::json!({"lines": [], "phase": "queued"}));
    }

    #[test]
    fn queued_heartbeat_classification() {
        assert_eq!(
            classify_queue_heartbeat(200, r#"{"state":"dispatched"}"#),
            QueueHeartbeat::Renewed
        );
        for terminal in ["lost", "cancelled", "failed", "succeeded"] {
            assert_eq!(
                classify_queue_heartbeat(200, &format!(r#"{{"state":"{terminal}"}}"#)),
                QueueHeartbeat::Terminal(terminal.to_string())
            );
        }
        assert_eq!(
            classify_queue_heartbeat(409, r#"{"error":"queued_renewal_refused"}"#),
            QueueHeartbeat::Refused
        );
        assert!(matches!(
            classify_queue_heartbeat(400, r#"{"error":"invalid_phase"}"#),
            QueueHeartbeat::Failed(_)
        ));
        assert!(matches!(
            classify_queue_heartbeat(503, ""),
            QueueHeartbeat::Failed(_)
        ));
    }

    #[test]
    fn terminal_dispatch_states_pinned_to_coord_contract() {
        // Mirrors coord ci_dispatch::is_terminal exactly.
        for s in ["succeeded", "failed", "lost", "cancelled"] {
            assert!(is_terminal_dispatch_state(s), "{s} must be terminal");
        }
        for s in ["queued", "dispatched", "running", ""] {
            assert!(!is_terminal_dispatch_state(s), "{s} must be live");
        }
    }

    /// Plan 2026-10-19 Phase 2b: only a parsed non-terminal state is a lease
    /// renewal. Named `sd_` so the watchdog-gate filter runs it.
    #[test]
    fn sd_progress_response_renews_lease_only_on_a_non_terminal_state() {
        assert!(progress_response_renews_lease(r#"{"state":"running"}"#));
        assert!(progress_response_renews_lease(r#"{"state":"leased"}"#));
        for terminal in ["succeeded", "failed", "lost", "cancelled"] {
            assert!(
                !progress_response_renews_lease(&format!(r#"{{"state":"{terminal}"}}"#)),
                "{terminal}"
            );
        }
        assert!(!progress_response_renews_lease(r#"{"error":"x"}"#));
        assert!(!progress_response_renews_lease("not json"));
        assert!(!progress_response_renews_lease(""));
    }

    #[test]
    fn response_state_parses_ingest_shape() {
        assert_eq!(
            parse_response_state(r#"{"state":"running"}"#),
            Some("running".to_string())
        );
        assert_eq!(parse_response_state(r#"{"error":"x"}"#), None);
        assert_eq!(parse_response_state("not json"), None);
    }

    #[test]
    fn result_disposition_policy() {
        assert_eq!(result_post_disposition(Some(200)), PostDisposition::Done);
        assert_eq!(
            result_post_disposition(Some(409)),
            PostDisposition::TerminalConflict
        );
        // Contract errors: retrying an identical body cannot heal these.
        for s in [400, 403, 404] {
            assert_eq!(result_post_disposition(Some(s)), PostDisposition::GiveUp);
        }
        // Transient shapes retry.
        for s in [401, 408, 429, 500, 503] {
            assert_eq!(result_post_disposition(Some(s)), PostDisposition::Retry);
        }
        assert_eq!(result_post_disposition(None), PostDisposition::Retry);
    }

    /// Coord's echo is the runner's only confirmation that the Tier-7 gate
    /// input actually landed. Silence is reserved for the happy path.
    #[test]
    fn coord_artifact_echo_is_loud_on_every_non_happy_path() {
        // Nothing sent ⇒ nothing to say (the log already carries the capture
        // outcome via `junit::CaptureOutcome::log_line`).
        assert_eq!(
            test_results_note(Some(r#"{"state":"succeeded"}"#), false),
            None
        );

        // Happy path: rows landed ⇒ silent.
        assert_eq!(
            test_results_note(
                r#"{"state":"succeeded","test_results":{"parsed":42,"persisted":42,"failed":0}}"#
                    .into(),
                true
            ),
            None
        );

        // Rejected ⇒ names the reason.
        let note = test_results_note(
            r#"{"state":"succeeded","test_results":{"rejected":"artifact_too_large"}}"#.into(),
            true,
        )
        .expect("a rejection must be reported");
        assert!(note.contains("artifact_too_large"), "{note}");

        // Parsed but persisted nothing ⇒ the gate still fails closed, so loud.
        let note = test_results_note(
            r#"{"state":"succeeded","test_results":{"parsed":7,"persisted":0,"failed":7}}"#.into(),
            true,
        )
        .expect("a zero-persist ingest must be reported");
        assert!(note.contains("fail closed"), "{note}");

        // A coord with no artifact support, an unreadable body, and non-JSON
        // are all distinguishable from success.
        assert!(test_results_note(Some(r#"{"state":"succeeded"}"#), true).is_some());
        assert!(test_results_note(None, true).is_some());
        assert!(test_results_note(Some("<html>502</html>"), true).is_some());
    }

    /// The result body pins the artifact under `test_results` with exactly the
    /// two keys coord's `validate_test_artifact` reads — and the artifact is
    /// absent from the body entirely when there is none.
    #[test]
    fn result_body_carries_the_artifact_under_test_results() {
        let artifact = super::super::junit::TestArtifact {
            format: super::super::junit::FORMAT_JUNIT_XML,
            raw: "<testsuites/>".to_string(),
        };
        let mut body = serde_json::json!({
            "conclusion": "success",
            "summary": {"steps": []},
            "log_tail": "",
        });
        body["test_results"] = serde_json::to_value(&artifact).unwrap();
        assert_eq!(body["test_results"]["format"], "junit_xml");
        assert_eq!(body["test_results"]["raw"], "<testsuites/>");

        let without = serde_json::json!({
            "conclusion": "success",
            "summary": {"steps": []},
            "log_tail": "",
        });
        assert!(without.get("test_results").is_none());
    }

    #[test]
    fn step_summary_wire_shape() {
        let s = StepSummary {
            name: "rust-test".into(),
            conclusion: "success".into(),
            duration_secs: 42,
        };
        let v = serde_json::to_value(&s).unwrap();
        assert_eq!(
            v,
            serde_json::json!({"name": "rust-test", "conclusion": "success", "duration_secs": 42})
        );
    }
}
