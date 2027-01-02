//! PTY output pipe — taps a session's terminal output and publishes it to
//! coord's warm/hot/cold retention tiers. Plan
//! [`2026-05-23-coord-native-sessions-phase-7-10`] §Phase 8 (plan §D10 +
//! §D11).
//!
//! ## When it runs
//!
//! Only when the session's [`Intent::share_output`] is `true`. Default
//! `true` as of plan
//! `2026-09-22-transcript-sync-default-on-with-tenant-and-user-controls`
//! §3.5 (ship-on with a reachable off-switch, per `engineering-priorities`
//! `capability-ships-enabled`) — a session that explicitly opts out (or an
//! Intent body that carried an explicit `false` before the flip) still pays
//! **zero overhead**: no task is spawned, no receiver is subscribed, no
//! bytes leave the machine.
//!
//! ## What it does
//!
//! 1. Subscribes to the transport's output broadcast (the same
//!    base64-encoded chunk stream the runner frontend renders — see
//!    [`crate::terminal::TerminalSession::subscribe_output`]).
//! 2. Decodes each chunk to raw bytes.
//! 3. When [`Intent::effective_redact_secrets`] is on, runs a fast regex
//!    sweep masking `key=value`-shaped secrets. **Defense in depth, NOT a
//!    security boundary** (plan §D11) — a determined leak (multi-line
//!    secrets, base64 blobs, custom formats) still gets through. The
//!    operator opts a session into sharing; redaction is a courtesy
//!    backstop, documented as such.
//! 4. Coalesces + rate-limits: buffers bytes and flushes on whichever
//!    comes first — a ~[`FLUSH_INTERVAL`] timer tick or the buffer
//!    reaching [`FLUSH_BYTES`]. This keeps a chatty session from flooding
//!    coord with one HTTP POST per keystroke-echo.
//! 5. POSTs each coalesced chunk to coord
//!    `POST /sessions/:id/output {chunk_offset, payload_b64}`. The
//!    `chunk_offset` is a monotonic per-session byte counter, giving the
//!    warm tier a stable FIFO order + idempotency key. coord resolves the
//!    session's tenant server-side, so the runner sends no tenant in the
//!    PAYLOAD — but it does present the owning session's device-JWT slot as
//!    the bearer, which is what coord resolves that tenant FROM.
//!
//! ## Transport coupling
//!
//! The tap is reached via [`crate::session::transport::Transport::tap_output`],
//! implemented by every transport whose handle names a real PTY. Both
//! `TerminalShell` (the PTY transport) and `TerminalClaude` (the claude_cli
//! transport) stream: their `start` returns the same
//! [`crate::session::transport::TransportHandle::Pty`] and both tap it through
//! the shared `transport::tap_pty_output`, so there is one code path and one
//! set of guarantees for both.
//!
//! Two arms still return `None`, and the reasons are recorded at each impl
//! rather than here: the `Agentic` arm of the claude_cli transport and the
//! whole workflow transport. Both stamp a `pending-<uuid>` placeholder handle
//! that names no live process — `SessionRegistry::link_task_run`, the linker
//! their docs name, does not exist and
//! `SessionRecord::transport_handle` is never mutated after
//! `SessionRegistry::start_inner` writes it — and a workflow run has no byte
//! stream at all (it is step-driven; its output is structured events). For
//! those the pipe is simply never spawned.
//!
//! Everything downstream of the tap is transport-agnostic: `run_pipe` below
//! applies [`super::redact::redact_secrets`] and the coalescing / rate-limit
//! loop to whatever receiver it is handed, and `SessionRegistry::start_inner`
//! is the single site that pairs a tap with
//! [`Intent::effective_redact_secrets`]. A newly wired transport therefore
//! inherits redaction and coalescing by construction, with nothing to opt in
//! to.

use std::sync::Arc;
use std::time::Duration;

use tokio::sync::broadcast;
use uuid::Uuid;

use crate::auth::TenantScope;

use super::coord_sync::drain_body;
use super::coord_sync::CoordSync;

/// Flush the coalescing buffer at least this often, even if it hasn't hit
/// the byte threshold. Plan §Phase 8 "rate-limited".
///
/// One second, not the 50 ms this started at. A Claude Code pane repaints its
/// spinner and status line several times a second, so at 50 ms nearly every
/// repaint became its own POST: on prod coord on 2026-12-21 the PTY chunks of
/// the last day had a median of 74 bytes and a mean of 126 (218k rows), and the
/// fleet's few devices drove up to ~40 `POST /sessions/:id/output` per second.
/// Each POST costs coord a session lookup, a policy read, an egress read and a
/// counter read before the insert. A second of live-tail latency on a shared
/// mirror buys roughly a tenfold cut in requests, which is what turning coord
/// sync on for every computer needs.
const FLUSH_INTERVAL: Duration = Duration::from_secs(1);

/// After coord refuses a chunk with a 429 (`warm_quota_exceeded`, a
/// `transcript_sync_disabled` egress refusal, or an edge rate limit), stop
/// posting for this long. Output produced meanwhile is dropped exactly as the
/// refused chunk was — the refusal says it would be dropped anyway — instead of
/// re-asking coord on every tick. Before this, every live session re-posted on
/// every flush while its tenant sat at quota (~324k refusals in 6 h on prod,
/// 2026-12-21). Coord's warm-pressure reclaim runs every 60 s, so a refusal
/// caused by a full quota clears within about one back-off.
const REFUSAL_BACKOFF: Duration = Duration::from_secs(30);

/// Flush early once the buffer reaches this many bytes, so a burst doesn't
/// wait the full interval. 16 KiB comfortably under coord's 1 MiB
/// per-chunk sanity bound.
const FLUSH_BYTES: usize = 16 * 1024;

/// Drop (and warn once) if a single coalesced flush would exceed this —
/// the runner should never build a chunk anywhere near coord's 1 MiB
/// ceiling, but bound it defensively so a runaway producer can't OOM the
/// buffer.
const MAX_BUFFER_BYTES: usize = 512 * 1024;

// Secret redaction moved to the shared [`super::redact`] module (plan
// `2026-07-09-runner-session-history-cloud-sync` Phase 3) so the transcript
// emitter and this pipe run the exact same sweep. Tests live there too.

/// Spawn the output pipe for a session. Returns the [`JoinHandle`] so the
/// registry can keep it alive for the session's lifetime (dropping it
/// aborts the task; the registry holds it in the session record).
///
/// `redact` is the resolved [`Intent::effective_redact_secrets`] value.
/// `rx` is the transport's output broadcast receiver.
///
/// `tenant` is the OWNING session's scope, supplied by the caller. It is not
/// resolved here: this pipe can start BEFORE the session record is inserted, so
/// a self-resolving version would answer `Unresolved` for early chunks and
/// (on a multi-bound device) drop their authentication for no reason. A wrong
/// `Owned` would be worse still — `/sessions/{id}/output` is a route where
/// coord derives the row's tenant from the verified bearer, so it would file
/// another tenant's transcript with no observable.
pub fn spawn(
    coord_sync: CoordSync,
    session_id: Uuid,
    rx: broadcast::Receiver<String>,
    redact: bool,
    tenant: TenantScope,
) -> tokio::task::JoinHandle<()> {
    // Not `tokio::spawn`, which panics on the thread `session_start` runs on.
    let runtime = tauri::async_runtime::handle();
    let pipe = run_pipe(coord_sync, session_id, rx, redact, tenant);
    runtime.inner().spawn(pipe)
}

/// The pipe loop. Coalesces decoded (+ optionally redacted) output and
/// flushes to coord on timer or byte threshold. Exits when the broadcast
/// sender is dropped (terminal closed) and the buffer is drained.
async fn run_pipe(
    coord_sync: CoordSync,
    session_id: Uuid,
    mut rx: broadcast::Receiver<String>,
    redact: bool,
    mut tenant: TenantScope,
) {
    let http = coord_sync.http_client();
    let base = coord_sync.coord_url().trim_end_matches('/').to_string();
    let url = format!("{base}/sessions/{session_id}/output");

    tracing::info!(
        session = %session_id,
        redact,
        "session output_pipe: streaming enabled"
    );

    let mut buffer: Vec<u8> = Vec::with_capacity(FLUSH_BYTES);
    // Monotonic per-session byte offset of the first byte in the NEXT
    // chunk we POST. coord uses (session_id, chunk_offset) as the warm-tier
    // PK so a retry of the same offset is idempotent.
    let mut next_offset: i64 = 0;
    let mut ticker = tokio::time::interval(FLUSH_INTERVAL);
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    // Set by a 429 refusal; while it is in the future, buffered output is
    // dropped instead of posted (see [`REFUSAL_BACKOFF`]).
    let mut backoff = RefusalBackoff::default();

    loop {
        tokio::select! {
            // New output chunk (base64 string) from the transport.
            recv = rx.recv() => {
                match recv {
                    Ok(encoded) => {
                        match crate::terminal::transport_stats::pipe_decode(&encoded) {
                            Ok(raw) => {
                                let processed = if redact {
                                    crate::terminal::transport_stats::pipe_redact(&raw)
                                } else {
                                    raw
                                };
                                buffer.extend_from_slice(&processed);
                                if buffer.len() >= FLUSH_BYTES {
                                    tenant = rescoped(tenant, || coord_sync.session_tenant(session_id));
                                    flush_or_drop(
                                        &http, &url, session_id, &mut buffer,
                                        &mut next_offset, tenant, &mut backoff,
                                    )
                                    .await;
                                }
                                if buffer.len() > MAX_BUFFER_BYTES {
                                    // Should never happen (we flush at
                                    // FLUSH_BYTES) but bound defensively.
                                    tracing::warn!(
                                        session = %session_id,
                                        len = buffer.len(),
                                        "session output_pipe: buffer over hard cap — force flush"
                                    );
                                    tenant = rescoped(tenant, || coord_sync.session_tenant(session_id));
                                    flush_or_drop(
                                        &http, &url, session_id, &mut buffer,
                                        &mut next_offset, tenant, &mut backoff,
                                    )
                                    .await;
                                }
                            }
                            Err(e) => {
                                tracing::debug!(
                                    session = %session_id,
                                    error = %e,
                                    "session output_pipe: base64 decode failed — skipping chunk"
                                );
                            }
                        }
                    }
                    Err(broadcast::error::RecvError::Lagged(skipped)) => {
                        // The broadcast channel dropped chunks because the
                        // pipe fell behind the producer. Log + continue —
                        // a shared tail tolerating gaps is acceptable
                        // (the operator's own view is the source of truth;
                        // this is a courtesy mirror).
                        tracing::warn!(
                            session = %session_id,
                            skipped,
                            "session output_pipe: lagged — dropped output chunks"
                        );
                    }
                    Err(broadcast::error::RecvError::Closed) => {
                        // Terminal closed. Final flush + exit.
                        tenant = rescoped(tenant, || coord_sync.session_tenant(session_id));
                        flush_or_drop(
                            &http, &url, session_id, &mut buffer, &mut next_offset,
                            tenant, &mut backoff,
                        )
                        .await;
                        tracing::info!(
                            session = %session_id,
                            dropped_during_backoff = backoff.dropped_bytes,
                            "session output_pipe: transport closed — pipe exiting"
                        );
                        return;
                    }
                }
            }
            // Timer tick — flush whatever's buffered so live-tail latency
            // stays low even on a trickle of output.
            _ = ticker.tick() => {
                if !buffer.is_empty() {
                    tenant = rescoped(tenant, || coord_sync.session_tenant(session_id));
                    flush_or_drop(
                        &http, &url, session_id, &mut buffer, &mut next_offset,
                        tenant, &mut backoff,
                    )
                    .await;
                }
            }
        }
    }
}

/// What one [`flush`] call learned about coord's answer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FlushOutcome {
    /// Stored, rejected for another reason, transport failure, egress off at
    /// the source, or nothing to send: keep posting.
    Continue,
    /// Coord answered 429: back off for [`REFUSAL_BACKOFF`].
    Refused,
}

/// The per-pipe 429 back-off window.
#[derive(Debug, Default)]
struct RefusalBackoff {
    until: Option<tokio::time::Instant>,
    /// Bytes dropped unsent during the current window, logged when it ends.
    dropped_bytes: usize,
}

impl RefusalBackoff {
    /// PURE given `now`: is the pipe inside a back-off window?
    fn active(&self, now: tokio::time::Instant) -> bool {
        self.until.is_some_and(|until| now < until)
    }

    fn start(&mut self, now: tokio::time::Instant) {
        self.until = Some(now + REFUSAL_BACKOFF);
    }
}

/// [`flush`], unless a 429 back-off window is open — then the buffer is dropped
/// unsent and counted.
async fn flush_or_drop(
    http: &reqwest::Client,
    url: &str,
    session_id: Uuid,
    buffer: &mut Vec<u8>,
    next_offset: &mut i64,
    tenant: TenantScope,
    backoff: &mut RefusalBackoff,
) {
    let now = tokio::time::Instant::now();
    if backoff.active(now) {
        backoff.dropped_bytes += buffer.len();
        buffer.clear();
        return;
    }
    if backoff.until.take().is_some() && backoff.dropped_bytes > 0 {
        tracing::info!(
            session = %session_id,
            dropped_bytes = backoff.dropped_bytes,
            "session output_pipe: refusal back-off ended — output produced during it was not sent"
        );
    }
    backoff.dropped_bytes = 0;
    if flush(http, url, session_id, buffer, next_offset, tenant).await == FlushOutcome::Refused {
        // Measured after the POST, so a slow 429 does not shorten the window.
        backoff.start(tokio::time::Instant::now());
    }
}

/// The scope a flush posts under. A pipe attached to a row whose tenant was
/// WITHHELD captured [`TenantScope::Unresolved`]; once the terminal create's
/// re-decision (`coord_wiring::spawn_tenant_redecision`) stamps the record, the
/// next flush reads the registry again and posts under the decided tenant. A
/// resolved scope is kept: only the unresolved capture is re-read.
fn rescoped(captured: TenantScope, current: impl FnOnce() -> TenantScope) -> TenantScope {
    if matches!(captured, TenantScope::Unresolved) {
        current()
    } else {
        captured
    }
}

/// POST the buffered bytes as one coalesced chunk + advance the offset.
/// Best-effort: a coord-side failure (network, 429 quota, 5xx) is logged
/// and the buffer is cleared — output streaming is a courtesy mirror, so
/// we never block the operator's session or retry-storm coord. A 429 is
/// logged at info naming coord's parsed reason (`warm_quota_exceeded`,
/// `transcript_sync_disabled`, … — see [`refusal_log_reason`]) and treated
/// as "stop trying for now"; the next flush simply tries again on fresh
/// output (coord re-checks its policy each call).
async fn flush(
    http: &reqwest::Client,
    url: &str,
    session_id: Uuid,
    buffer: &mut Vec<u8>,
    next_offset: &mut i64,
    tenant: TenantScope,
) -> FlushOutcome {
    if buffer.is_empty() {
        return FlushOutcome::Continue;
    }
    // The tenant's `egress_terminal_stream` switch, checked on EVERY flush so a
    // flip takes effect on the next coalesced chunk (plan
    // 2026-10-10-spec-front-end-phase-9-generic-boundary, Phase 7), in the
    // owning session's tenant scope. A refused
    // chunk is dropped and counted, never held: the offset does not advance,
    // exactly like a quota drop, and nothing is released by a later flip.
    if !crate::egress::permit_or_count_session(crate::egress::Flow::TerminalStream, tenant.into()) {
        tracing::debug!(
            session = %session_id,
            bytes = buffer.len(),
            "session output_pipe: terminal streaming is off for this tenant — dropping chunk"
        );
        buffer.clear();
        return FlushOutcome::Continue;
    }
    let payload_b64 = crate::terminal::transport_stats::pipe_reencode(&buffer[..]);
    let offset = *next_offset;
    let len = buffer.len() as i64;
    let body = serde_json::json!({
        "chunk_offset": offset,
        "payload_b64": payload_b64,
    });

    let mut outcome = FlushOutcome::Continue;
    match crate::auth::attach_device_auth_for(http.post(url).json(&body), tenant)
        .send()
        .await
    {
        Ok(resp) => {
            let status = resp.status();
            if status.is_success() {
                // Advance the offset only on a confirmed store so a
                // transient failure re-sends the same offset (idempotent
                // on coord). On success, the bytes are durably in warm.
                *next_offset += len;
                drain_body(resp).await;
            } else if status == reqwest::StatusCode::TOO_MANY_REQUESTS {
                let reason = refusal_log_reason(&resp.text().await.unwrap_or_default());
                tracing::info!(
                    session = %session_id,
                    reason = %reason,
                    "session output_pipe: coord refused chunk (429 {reason}) — dropping chunk, backing off"
                );
                outcome = FlushOutcome::Refused;
                // Drop the chunk (don't advance offset — but also don't
                // resend; the bytes are gone for the shared tail). Clearing
                // below handles it.
            } else {
                drain_body(resp).await;
                tracing::debug!(
                    session = %session_id,
                    %status,
                    "session output_pipe: coord rejected chunk — dropping"
                );
            }
        }
        Err(e) => {
            tracing::debug!(
                session = %session_id,
                error = %e,
                "session output_pipe: POST failed — dropping chunk (courtesy mirror)"
            );
        }
    }
    buffer.clear();
    outcome
}

/// The reason a 429 on `POST /sessions/:id/output` is logged under: coord's
/// parsed `error` code through the same parser `coord_sync`'s outbox drain
/// uses, or a generic "rate limited" when the body carries none (an edge or
/// proxy limit). Every 429 is dropped here either way — this only names it.
fn refusal_log_reason(body: &str) -> String {
    crate::session::coord_sync::output_chunk_429_log_reason(body)
}

#[cfg(test)]
mod tests {
    use super::{refusal_log_reason, rescoped, RefusalBackoff, FLUSH_INTERVAL, REFUSAL_BACKOFF};
    use crate::auth::TenantScope;
    use std::time::Duration;

    #[test]
    fn a_refusal_opens_a_backoff_window_that_ends() {
        let now = tokio::time::Instant::now();
        let mut b = RefusalBackoff::default();
        assert!(!b.active(now), "no window before any refusal");
        b.start(now);
        assert!(b.active(now));
        assert!(b.active(now + REFUSAL_BACKOFF - Duration::from_millis(1)));
        assert!(!b.active(now + REFUSAL_BACKOFF));
    }

    #[test]
    fn the_flush_interval_batches_repaints_and_the_backoff_outlasts_it() {
        assert!(
            FLUSH_INTERVAL >= Duration::from_millis(500),
            "a sub-second tick posts most TUI repaints as their own chunk"
        );
        assert!(REFUSAL_BACKOFF > FLUSH_INTERVAL);
    }

    /// A pipe that captured no tenant (a withheld row) re-reads the registry
    /// at each flush and takes the re-decided tenant; a resolved capture is
    /// never re-read.
    #[test]
    fn an_unresolved_capture_is_re_read_and_a_resolved_one_is_kept() {
        let t = uuid::Uuid::parse_str("66666666-6666-4666-8666-666666666666").unwrap();
        assert_eq!(
            rescoped(TenantScope::Unresolved, || TenantScope::Owned(t)),
            TenantScope::Owned(t)
        );
        assert_eq!(
            rescoped(TenantScope::Unresolved, || TenantScope::Unresolved),
            TenantScope::Unresolved
        );
        assert_eq!(
            rescoped(TenantScope::Owned(t), || panic!(
                "a resolved scope is not re-read"
            )),
            TenantScope::Owned(t)
        );
    }

    #[test]
    fn a_429_is_logged_under_coords_parsed_reason() {
        assert_eq!(
            refusal_log_reason(r#"{"error":"warm_quota_exceeded","quota":5}"#),
            "warm_quota_exceeded"
        );
        assert_eq!(
            refusal_log_reason(r#"{"error":"transcript_sync_disabled","column_missing":false}"#),
            "transcript_sync_disabled"
        );
        assert_eq!(
            refusal_log_reason(r#"{"error":"transcript_sync_disabled","column_missing":true}"#),
            "transcript_sync_disabled",
            "column_missing is not read"
        );
        assert_eq!(
            refusal_log_reason(crate::session::coord_sync::COORD_EGRESS_REFUSAL_429),
            "transcript_sync_disabled (egress_off)",
            "coord's egress refusal names its reason"
        );
    }

    #[test]
    fn a_429_without_a_parsed_reason_is_logged_as_rate_limited() {
        assert_eq!(refusal_log_reason(""), "rate limited");
        assert_eq!(
            refusal_log_reason("upstream says warm_quota_exceeded"),
            "rate limited"
        );
        assert_eq!(
            refusal_log_reason(r#"{"detail":"slow down"}"#),
            "rate limited"
        );
    }
}

/// The registered flow test for terminal streaming
/// (`crate::egress::FLOW_TESTS`): [`flush`] against a counting loopback
/// listener, with the switch pinned each way.
#[cfg(test)]
pub(crate) mod egress_tests {
    use super::*;
    use crate::egress::test_support::{pin, ConnCounter};
    use crate::egress::{Flow, Level};

    async fn flush_once(level: Level) -> (usize, bool) {
        let counter = ConnCounter::start();
        let url = format!("{}/sessions/{}/output", counter.http_base(), Uuid::nil());
        let http = qontinui_runner_lib::outbound_net::client_builder()
            .timeout(Duration::from_secs(5))
            .no_proxy()
            .build()
            .unwrap();
        let mut buffer = b"terminal bytes".to_vec();
        let mut offset = 0i64;
        let _pin = pin(Flow::TerminalStream, level);
        flush(
            &http,
            &url,
            Uuid::nil(),
            &mut buffer,
            &mut offset,
            TenantScope::Unresolved,
        )
        .await;
        (
            counter.wait_for(1, Duration::from_millis(300)),
            buffer.is_empty(),
        )
    }

    #[tokio::test]
    pub(crate) async fn terminal_stream_pinned_off_makes_zero_connections() {
        let (connects, cleared) = flush_once(Level::Off).await;
        assert_eq!(
            connects, 0,
            "no byte of terminal output may leave with the switch off"
        );
        assert!(cleared, "a refused chunk is dropped, never held");
    }

    #[tokio::test]
    pub(crate) async fn terminal_stream_pinned_on_makes_a_connection() {
        let _amb = crate::test_env::isolated_ambient();
        let (connects, _) = flush_once(Level::On).await;
        assert!(connects >= 1, "with the switch on the chunk is posted");
    }
}

/// `flush` reads coord's answer to the end on every status (lifecycle plan
/// Phase 85) — fails if either drain in `flush` is removed.
#[cfg(test)]
mod drain_tests {
    use super::*;
    use crate::session::drain_probe::DrainProbe;

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn flush_reads_the_body_on_2xx_and_on_rejection() {
        let _amb = crate::test_env::isolated_ambient();
        for status in [200, 500] {
            let probe = DrainProbe::spawn(status).await;
            let http = qontinui_runner_lib::outbound_net::client();
            let url = format!("{}/sessions/{}/output", probe.base, Uuid::new_v4());
            let mut buffer = b"hello".to_vec();
            let mut offset = 0;
            flush(
                &http,
                &url,
                Uuid::new_v4(),
                &mut buffer,
                &mut offset,
                TenantScope::Unresolved,
            )
            .await;
            probe.assert_all_drained().await;
        }
    }
}
