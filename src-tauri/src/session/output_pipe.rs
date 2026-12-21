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
/// the byte threshold. Keeps live-tail latency low (sub-100ms) while still
/// batching bursts. Plan §Phase 8 "rate-limited".
const FLUSH_INTERVAL: Duration = Duration::from_millis(50);

/// Flush early once the buffer reaches this many bytes, so a burst doesn't
/// wait the full interval. 16 KiB comfortably under coord's 1 MiB
/// per-chunk sanity bound.
const FLUSH_BYTES: usize = 16 * 1024;

/// Drop (and warn once) if a single coalesced flush would exceed this —
/// the runner should never build a chunk anywhere near coord's 1 MiB
/// ceiling, but bound it defensively so a runaway producer can't OOM the
/// buffer.
const MAX_BUFFER_BYTES: usize = 512 * 1024;

/// First pause after coord answers a STANDING refusal (a 429 whose `error` is
/// `warm_quota_exceeded` or `transcript_sync_disabled`, see
/// [`crate::session::coord_sync::output_chunk_terminal_429_reason`]). Retrying
/// such an answer every [`FLUSH_INTERVAL`] cannot succeed until the tenant's
/// state changes. Measured on spaceship 2026-12-20 (coord finding d37296f1),
/// a busy box did it about 2.7 million times a day: one refused POST to coord
/// per flush per session, plus one INFO line each. So the pipe stops posting
/// for a while instead.
const STANDING_REFUSAL_BACKOFF_START: Duration = Duration::from_secs(30);

/// The cap the doubling pause grows to. A tenant that frees quota or turns
/// sync back on is mirrored again within this long, which is fine for a
/// courtesy mirror.
const STANDING_REFUSAL_BACKOFF_MAX: Duration = Duration::from_secs(10 * 60);

/// What one [`flush`] observed: only a standing refusal changes the pipe's
/// pacing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FlushOutcome {
    /// Nothing posted (empty buffer, or the egress switch is off), or an
    /// answer that does not pace the pipe (stored, 5xx, transport error,
    /// retryable 429).
    Neutral,
    /// coord stored the chunk.
    Stored,
    /// coord answered a standing 429 (`error` verbatim).
    StandingRefusal(&'static str),
}

/// Per-pipe pause after a standing refusal. While paused, buffered output is
/// dropped locally (no POST, so coord answers nothing). That is the same loss a
/// refused POST already caused, because a refused chunk is never re-sent.
#[derive(Debug)]
struct RefusalBackoff {
    paused_until: Option<tokio::time::Instant>,
    next_pause: Duration,
    /// Chunks dropped locally during the current pause, reported by the first
    /// flush after it ends (or when the pipe exits).
    dropped_chunks: u64,
    dropped_bytes: u64,
}

impl RefusalBackoff {
    fn new() -> Self {
        Self {
            paused_until: None,
            next_pause: STANDING_REFUSAL_BACKOFF_START,
            dropped_chunks: 0,
            dropped_bytes: 0,
        }
    }

    /// Whether a flush at `now` must be skipped (and the buffer dropped).
    fn paused(&self, now: tokio::time::Instant) -> bool {
        self.paused_until.is_some_and(|until| now < until)
    }

    /// Record a standing refusal at `now`. Returns the pause just started.
    fn on_refusal(&mut self, now: tokio::time::Instant) -> Duration {
        let pause = self.next_pause;
        self.paused_until = Some(now + pause);
        self.next_pause = (pause * 2).min(STANDING_REFUSAL_BACKOFF_MAX);
        pause
    }

    /// A stored chunk ends any backoff: the next refusal starts small again.
    fn on_stored(&mut self) {
        self.paused_until = None;
        self.next_pause = STANDING_REFUSAL_BACKOFF_START;
    }

    fn count_drop(&mut self, bytes: usize) {
        self.dropped_chunks += 1;
        self.dropped_bytes += bytes as u64;
    }

    /// Take (and reset) the drop counters for the pause that just ended.
    fn take_drops(&mut self) -> (u64, u64) {
        let out = (self.dropped_chunks, self.dropped_bytes);
        self.dropped_chunks = 0;
        self.dropped_bytes = 0;
        out
    }
}

/// Flush through the backoff: skip the POST while paused (dropping the
/// buffer), otherwise post and update the backoff from the answer. Logs one
/// INFO line per pause started, never one per chunk.
#[allow(clippy::too_many_arguments)]
async fn paced_flush(
    http: &reqwest::Client,
    url: &str,
    session_id: Uuid,
    buffer: &mut Vec<u8>,
    next_offset: &mut i64,
    tenant: TenantScope,
    backoff: &mut RefusalBackoff,
) {
    if buffer.is_empty() {
        return;
    }
    let now = tokio::time::Instant::now();
    if backoff.paused(now) {
        backoff.count_drop(buffer.len());
        buffer.clear();
        return;
    }
    let (dropped_chunks, dropped_bytes) = backoff.take_drops();
    if dropped_chunks > 0 {
        tracing::info!(
            session = %session_id,
            dropped_chunks,
            dropped_bytes,
            "session output_pipe: mirror pause ended — {dropped_chunks} chunks \
             ({dropped_bytes} bytes) were dropped locally during it"
        );
    }
    match flush(http, url, session_id, buffer, next_offset, tenant).await {
        FlushOutcome::Stored => backoff.on_stored(),
        FlushOutcome::StandingRefusal(reason) => {
            let pause = backoff.on_refusal(now);
            tracing::info!(
                session = %session_id,
                reason,
                pause_secs = pause.as_secs(),
                "session output_pipe: coord refused chunk (429 {reason}) — pausing the mirror \
                 for {}s; output in the pause is dropped locally",
                pause.as_secs()
            );
        }
        FlushOutcome::Neutral => {}
    }
}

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
    tokio::spawn(run_pipe(coord_sync, session_id, rx, redact, tenant))
}

/// The pipe loop. Coalesces decoded (+ optionally redacted) output and
/// flushes to coord on timer or byte threshold. Exits when the broadcast
/// sender is dropped (terminal closed) and the buffer is drained.
async fn run_pipe(
    coord_sync: CoordSync,
    session_id: Uuid,
    mut rx: broadcast::Receiver<String>,
    redact: bool,
    tenant: TenantScope,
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
    let mut backoff = RefusalBackoff::new();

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
                                    paced_flush(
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
                                    paced_flush(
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
                        paced_flush(
                            &http, &url, session_id, &mut buffer, &mut next_offset,
                            tenant, &mut backoff,
                        )
                        .await;
                        let (dropped_chunks, dropped_bytes) = backoff.take_drops();
                        tracing::info!(
                            session = %session_id,
                            dropped_chunks,
                            dropped_bytes,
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
                    paced_flush(
                        &http, &url, session_id, &mut buffer, &mut next_offset,
                        tenant, &mut backoff,
                    )
                    .await;
                }
            }
        }
    }
}

/// POST the buffered bytes as one coalesced chunk + advance the offset.
/// Best-effort: a coord-side failure (network, 429 quota, 5xx) is logged
/// and the buffer is cleared — output streaming is a courtesy mirror, so
/// we never block the operator's session or retry-storm coord. A STANDING 429
/// (`warm_quota_exceeded`, `transcript_sync_disabled`) is returned as
/// [`FlushOutcome::StandingRefusal`] so [`paced_flush`] can pause the mirror
/// and log it once. Any other 429 is logged at info under coord's parsed
/// reason ([`refusal_log_reason`]), as before, and the next flush tries again.
async fn flush(
    http: &reqwest::Client,
    url: &str,
    session_id: Uuid,
    buffer: &mut Vec<u8>,
    next_offset: &mut i64,
    tenant: TenantScope,
) -> FlushOutcome {
    if buffer.is_empty() {
        return FlushOutcome::Neutral;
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
        return FlushOutcome::Neutral;
    }
    let payload_b64 = crate::terminal::transport_stats::pipe_reencode(&buffer[..]);
    let offset = *next_offset;
    let len = buffer.len() as i64;
    let body = serde_json::json!({
        "chunk_offset": offset,
        "payload_b64": payload_b64,
    });

    let outcome = match crate::auth::attach_device_auth_for(http.post(url).json(&body), tenant)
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
                FlushOutcome::Stored
            } else if status == reqwest::StatusCode::TOO_MANY_REQUESTS {
                // Drop the chunk (don't advance offset — but also don't
                // resend; the bytes are gone for the shared tail). Clearing
                // below handles it.
                let body = resp.text().await.unwrap_or_default();
                match crate::session::coord_sync::output_chunk_terminal_429_reason(&body) {
                    Some(reason) => FlushOutcome::StandingRefusal(reason),
                    None => {
                        let reason = refusal_log_reason(&body);
                        tracing::info!(
                            session = %session_id,
                            reason = %reason,
                            "session output_pipe: coord refused chunk (429 {reason}) — dropping chunk"
                        );
                        FlushOutcome::Neutral
                    }
                }
            } else {
                drain_body(resp).await;
                tracing::debug!(
                    session = %session_id,
                    %status,
                    "session output_pipe: coord rejected chunk — dropping"
                );
                FlushOutcome::Neutral
            }
        }
        Err(e) => {
            tracing::debug!(
                session = %session_id,
                error = %e,
                "session output_pipe: POST failed — dropping chunk (courtesy mirror)"
            );
            FlushOutcome::Neutral
        }
    };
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
    use super::refusal_log_reason;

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
        let http = reqwest::Client::builder()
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
            let http = reqwest::Client::new();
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

/// A standing 429 pauses the mirror instead of re-posting every flush tick
/// (the 2.7M-refused-POSTs-a-day shape measured on spaceship 2026-12-20).
#[cfg(test)]
mod backoff_tests {
    use super::*;
    use crate::egress::test_support::pin;
    use crate::egress::{Flow, Level};
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[test]
    fn the_pause_doubles_to_its_cap_and_a_store_resets_it() {
        let mut b = RefusalBackoff::new();
        let t0 = tokio::time::Instant::now();
        assert!(!b.paused(t0), "a fresh pipe is not paused");
        assert_eq!(b.on_refusal(t0), STANDING_REFUSAL_BACKOFF_START);
        assert!(b.paused(t0 + Duration::from_secs(1)));
        assert!(!b.paused(t0 + STANDING_REFUSAL_BACKOFF_START));
        let seq: Vec<u64> = (0..6).map(|_| b.on_refusal(t0).as_secs()).collect();
        assert_eq!(
            seq,
            vec![60, 120, 240, 480, 600, 600],
            "doubles, then capped"
        );
        b.on_stored();
        assert!(!b.paused(t0));
        assert_eq!(b.on_refusal(t0), STANDING_REFUSAL_BACKOFF_START);
    }

    /// A loopback coord answering every POST with `status` and `body`, counting
    /// requests.
    async fn refusing_coord(status: u16, body: &'static str) -> (String, Arc<AtomicUsize>) {
        let hits = Arc::new(AtomicUsize::new(0));
        let h = hits.clone();
        let app = axum::Router::new().fallback(move || {
            let h = h.clone();
            async move {
                h.fetch_add(1, Ordering::SeqCst);
                axum::response::Response::builder()
                    .status(status)
                    .header("content-type", "application/json")
                    .body(axum::body::Body::from(body))
                    .unwrap()
            }
        });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        (format!("http://{addr}"), hits)
    }

    async fn paced_flushes(status: u16, body: &'static str, n: usize) -> (usize, RefusalBackoff) {
        let _amb = crate::test_env::isolated_ambient();
        let _pin = pin(Flow::TerminalStream, Level::On);
        let (base, hits) = refusing_coord(status, body).await;
        let url = format!("{base}/sessions/{}/output", Uuid::nil());
        let http = reqwest::Client::builder().no_proxy().build().unwrap();
        let mut backoff = RefusalBackoff::new();
        let mut offset = 0i64;
        for _ in 0..n {
            let mut buffer = b"terminal bytes".to_vec();
            paced_flush(
                &http,
                &url,
                Uuid::nil(),
                &mut buffer,
                &mut offset,
                TenantScope::Unresolved,
                &mut backoff,
            )
            .await;
            assert!(buffer.is_empty(), "a flush always clears the buffer");
            assert_eq!(
                offset, 0,
                "a refused or dropped chunk never advances the offset"
            );
        }
        (hits.load(Ordering::SeqCst), backoff)
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_standing_refusal_posts_once_then_drops_locally() {
        let (hits, mut backoff) =
            paced_flushes(429, r#"{"error":"warm_quota_exceeded","quota":5}"#, 5).await;
        assert_eq!(hits, 1, "one POST, then the pause drops output locally");
        assert_eq!(backoff.take_drops(), (4, 4 * 14));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_stored_chunk_after_the_pause_resumes_and_resets_the_backoff() {
        let _amb = crate::test_env::isolated_ambient();
        let _pin = pin(Flow::TerminalStream, Level::On);
        let hits = Arc::new(AtomicUsize::new(0));
        let h = hits.clone();
        let app = axum::Router::new().fallback(move || {
            let h = h.clone();
            async move {
                let n = h.fetch_add(1, Ordering::SeqCst);
                let (status, body) = if n == 0 {
                    (429, r#"{"error":"warm_quota_exceeded","quota":5}"#)
                } else {
                    (200, "{}")
                };
                axum::response::Response::builder()
                    .status(status)
                    .header("content-type", "application/json")
                    .body(axum::body::Body::from(body))
                    .unwrap()
            }
        });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        let url = format!("http://{addr}/sessions/{}/output", Uuid::nil());
        let http = reqwest::Client::builder().no_proxy().build().unwrap();
        let mut backoff = RefusalBackoff::new();
        let mut offset = 0i64;
        for i in 0..3 {
            if i == 2 {
                // End the pause without sleeping.
                backoff.paused_until = Some(tokio::time::Instant::now() - Duration::from_millis(1));
            }
            let mut buffer = b"terminal bytes".to_vec();
            paced_flush(
                &http,
                &url,
                Uuid::nil(),
                &mut buffer,
                &mut offset,
                TenantScope::Unresolved,
                &mut backoff,
            )
            .await;
        }
        assert_eq!(
            hits.load(Ordering::SeqCst),
            2,
            "refused, dropped locally, then posted"
        );
        assert_eq!(offset, 14, "the stored chunk advances the offset");
        assert_eq!(
            backoff.next_pause, STANDING_REFUSAL_BACKOFF_START,
            "a store resets"
        );
        assert!(backoff.paused_until.is_none());
        assert_eq!(
            backoff.take_drops(),
            (0, 0),
            "the ended pause's drops were reported"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_retryable_429_does_not_pause() {
        let (hits, _) = paced_flushes(429, r#"{"error":"rate_limited"}"#, 3).await;
        assert_eq!(hits, 3, "an edge/pacing 429 keeps posting");
    }
}
