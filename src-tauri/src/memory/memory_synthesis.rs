//! Tenant agentic-memory **job poller** — the runner half of plan
//! `2026-07-11-tenant-memory-v1-1-close-the-loop` (Phase 2, synthesis) and
//! `2026-07-13-runner-paid-embedding` (Phase 3, kind-dispatch + embedding).
//!
//! ## What it does
//!
//! The web backend queues *memory jobs* the runner is the compute for. Each
//! job carries a [`JobKind`] that says what work it wants. This poller:
//!
//! 1. **Claims** a small batch of pending jobs, filtered to the kinds this
//!    runner can serve
//!    (`POST /api/v1/memory/jobs/claim {"limit": 4, "kinds": [...]}`).
//! 2. **Dispatches on `kind`**:
//!    - [`JobKind::Synthesis`] — feeds `input_texts` to the **warm Claude
//!      provider** ([`crate::ai_provider::claude_api_warm`]) under a stable,
//!      cache-friendly system prompt ("Memory-synthesis v1"), gets back one
//!      mental-model paragraph, then embeds that paragraph locally.
//!    - [`JobKind::Embedding`] — batches `input_texts` through the local
//!      embedding service; no LLM is involved.
//! 3. **Reports** the result back to
//!    `POST /api/v1/memory/jobs/{job_id}/result`:
//!    - synthesis → `{"result": {"result_text", "embedding", "embedding_model"}}`
//!    - embedding → `{"result": {"embeddings": [...], "embedding_model"}}`
//!      (one vector per `input_texts` entry, same order)
//!    - failure   → `{"failure": "<reason>"}`
//!
//!    Both kinds ship a VECTOR, which is what lets the backend drop its own
//!    embed call entirely. The runner NEVER writes memory rows — it only
//!    claims, computes, and posts; the backend owns the inserts and supersedes.
//!
//! ## Every bound tenant, each with its own credential
//!
//! The backend hands out jobs per bearer, and a device can be bound to several
//! tenants, so one tick serves **every** tenant in `paired_user.json`: one
//! claim batch per tenant in turn, round after round, until all are empty. Each
//! tenant's jobs are claimed and posted with that tenant's own device JWT; a
//! tenant whose credential is missing is skipped, never served with another's.
//! A device with no recorded binding polls once with the default JWT.
//!
//! Before the first claim the tick embeds one short fixed string. A machine
//! that cannot embed claims nothing: a claim takes a lease, and holding it
//! would keep the job from a machine that can.
//!
//! ## Gates + posture (mirrors [`crate::memory::tenant_sync`])
//!
//! 1. **Consent gate (hard)** — the user's `Settings.coord_sync_enabled` AND
//!    the tenant's own `egress_transcript_sync`. Closed ⇒ ZERO network calls
//!    for that tenant (not even the claim), and **warns once** naming the
//!    switch. This governs EVERY kind: claiming an `embedding` job pulls tenant
//!    content onto this device exactly as a `synthesis` job does.
//!
//! ## Saying so — this poller is observable, not merely spawned
//!
//! Every idle branch below is *silent per tick* by design (600 s cadence), so
//! three signals carry the state instead (plan
//! `2026-07-22-memory-job-poller-consent-gate-is-silent`):
//!
//! - a **warn-once** per blocking gate, naming what to change;
//! - the **startup line** carries the resolved consent state, because
//!   `job poller started` is actively misleading when the poller cannot act;
//! - **`/health`** carries `memoryJobPoller` (see [`poller_health`]), which is
//!   what a spawn-and-verify script reads.
//!
//! A closed gate is a legitimate configuration. What must not happen is a
//! poller that is idle because of one and does not say so.
//!
//! 2. **No device JWT for a tenant** ⇒ no calls for it, warn once. Jobs are
//!    never failed for lack of auth.
//! 3. **This runner can't do the work right now** ⇒ leave the claimed jobs
//!    *un-resulted*; the backend reaper returns them to
//!    `pending` after its lease timeout, and another runner (or this one,
//!    later) picks them up. Do NOT post a `failure` — a failure burns the
//!    job's `attempt` and eventually wedges a perfectly good job.
//!    - **No LLM credentials** (headless / temp runner: no keychain API key
//!      and no Claude CLI OAuth token) — the warm provider returns `Disabled`.
//!      Only synthesis needs them, so the rest of the tick claims `embedding`
//!      jobs alone.
//!    - **Local embedding service unavailable** — the embed call errors, and so
//!      does a second try with the preflight text. Every kind needs a vector, so
//!      the tick ENDS for every tenant. When the second try works, only that one
//!      job is left behind; two such jobs, with no embedding
//!      job succeeding in between, end the tick all the same.
//!    - **Local embedding service off-spec** — it ANSWERS, but with a vector
//!      that is not [`EMBEDDING_DIM`] wide, so it is not in the space
//!      [`EMBEDDING_MODEL_TAG`] names. Posting it would tag a foreign space as
//!      ours and earn a backend 422 that the best-effort result POST swallows,
//!      spinning claim → embed → 422 → reap forever. An embedder answering
//!      wrong is an embedder not working, so it shares this branch — under its
//!      own reason string, because unlike an outage it will not fix itself.
//!
//!      [`EMBEDDING_DIM`]: crate::database::embeddings::EMBEDDING_DIM
//! 4. **Bad job** (empty input, LLM error, empty/oversize output, unservable
//!    kind) ⇒ a `failure` POST so the job doesn't wedge, then the loop
//!    continues. The distinction from (3) is the whole failure taxonomy: (3)
//!    is about THIS RUNNER, (4) is about THE JOB.
//! 5. **Never panics / never wedges** — every network or provider error is
//!    caught, logged via `tracing`, and the loop continues after backoff.
//!
//! ## Cadence
//!
//! One tick every ~10 min; a tick claims again right away while any tenant's
//! jobs keep arriving. A tenant whose claim fails is dropped until the next
//! tick; when that is every tenant that could claim, the loop backs off
//! exponentially instead of waiting the full interval.

use std::collections::HashSet;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, LazyLock, Mutex, Once, PoisonError};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde_json::{json, Value as JsonValue};
use tracing::{debug, info, warn};
use uuid::Uuid;

use super::tenant_sync::resolve_web_base;
use crate::database::embedding_client::{EmbedFailure, EmbeddingClient, EMBEDDING_MODEL_TAG};
use crate::egress::TranscriptGate;
use qontinui_runner_lib::wedge_diagnostics::spawn_blocking_tracked;

/// Number of jobs to claim per request (server accepts 1..4).
const CLAIM_LIMIT: u32 = 4;

/// Job kinds this runner can serve, sent as the claim's `kinds` filter so the
/// server never hands us work we'd only have to fail.
const CLAIM_KINDS: &[&str] = &["synthesis", "embedding"];
/// The kinds left to claim once this machine has shown it has no LLM
/// credentials. Holds for the rest of the tick; the next one tries both again.
const CLAIM_KINDS_NO_LLM: &[&str] = &["embedding"];

/// What a tick embeds before its first claim, to prove this machine can.
const PREFLIGHT_TEXT: &str = "memory job preflight";

/// Reason string for the "no LLM credentials" arm of [`PollOutcome::Disabled`].
const DISABLED_NO_LLM: &str = "warm provider has no credentials";
/// Reason string for the "local embedder down" arm of [`PollOutcome::Disabled`].
const DISABLED_NO_EMBEDDER: &str = "local embedding service unavailable";
/// Reason string for the "local embedder is UP and wrong" arm of
/// [`PollOutcome::Disabled`] — it answered 200 with a vector that is not in
/// this machine's embedding space.
///
/// Kept apart from [`DISABLED_NO_EMBEDDER`] because the operator action
/// differs: an outage resolves itself when the service comes back, an off-spec
/// vector is a misconfiguration that will keep answering wrong until someone
/// fixes it. Both leave the job for the reaper; only one of them is worth
/// waiting on.
const DISABLED_EMBEDDER_OFF_SPEC: &str = "local embedding service returned an off-spec vector";

/// Model for synthesis calls. Haiku-class — cheap + fast for a
/// distill-N-into-one summarization. Mirrors the emitter / coordinator
/// callout default.
const SYNTHESIS_MODEL: &str = "claude-haiku-4-5-20251001";

/// Output token cap. ~2 KB of prose lands well under this; the cap is a
/// backstop against a runaway generation.
const MAX_SYNTHESIS_TOKENS: u32 = 700;

/// Hard ceiling on the synthesized text (bytes). The system prompt asks for
/// ≤ 2 KB; this is the safety ceiling above which we post a `failure` rather
/// than pushing a garbage/runaway payload at the backend.
const MAX_RESULT_BYTES: usize = 4096;

/// Versioned, stable system prompt for the synthesis call ("Memory-synthesis
/// v1"). Stable text so the warm provider's ephemeral prompt cache can key off
/// it across calls in a session.
pub const MEMORY_SYNTHESIS_SYSTEM_V1: &str = "\
You distill several related memory episodes or facts from one tenant's agentic \
work history into a SINGLE durable mental model.\n\
\n\
Rules:\n\
- Output ONE mental model as plain prose. No preamble, no headings, no bullet \
lists, no markdown, no meta-commentary — just the model text itself.\n\
- Capture ONLY the durable generalization the episodes share: the pattern, \
rule, or stable fact that will still be true next week.\n\
- Do NOT speculate. Do NOT invent specifics (names, numbers, IDs, dates, file \
paths) that are not present in the episodes. If the episodes disagree, describe \
the general tendency rather than fabricating a resolution.\n\
- Be concise: stay under 2 KB. Drop episode-specific noise, timestamps, and \
one-off details that will not generalize.";

/// Initial delay before the first poll — let the app finish booting.
const INITIAL_DELAY: Duration = Duration::from_secs(60);
/// Time between ticks. A tick drains every tenant before it ends.
const TICK_IDLE: Duration = Duration::from_secs(600);
/// Small pause between a tick's rounds (keeps a backlog from being drained in a
/// spin). Tests drain without it.
const ROUND_PAUSE: Duration = if cfg!(test) {
    Duration::ZERO
} else {
    Duration::from_secs(1)
};
/// Initial retry backoff for transient claim/transport failures.
const BACKOFF_INITIAL: Duration = Duration::from_secs(30);
/// Backoff ceiling.
const BACKOFF_MAX: Duration = Duration::from_secs(300);

/// Outcome of synthesizing one job's member texts. The `Synthesizer` seam
/// returns this so tests can drive every branch without a live LLM.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SynthOutcome {
    /// A mental model was produced. Carries warm-provider cache telemetry.
    Ok {
        text: String,
        cache_read_tokens: u64,
        cache_creation_tokens: u64,
    },
    /// No warm credentials available (headless / temp runner without a key or
    /// OAuth token). The job is LEFT un-resulted — never failed.
    Disabled,
    /// Any other synthesis failure (LLM error, empty/oversize output). The job
    /// gets a `failure` POST so it doesn't wedge.
    Failed(String),
}

/// The synthesis function seam. Production wraps the warm Claude provider;
/// tests inject a deterministic closure. Called inside `spawn_blocking` since
/// the production impl uses the blocking warm client.
pub type Synthesizer = Arc<dyn Fn(&[String]) -> SynthOutcome + Send + Sync>;

/// What work a claimed job wants. The server is the authority on the wire
/// values; [`JobKind::Unknown`] catches a kind this runner build predates so a
/// newer server can never make an older runner panic (it gets a `failure`
/// instead — see [`PollOutcome`] rule 4).
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum JobKind {
    /// Distill `input_texts` into one mental model, and embed the result.
    Synthesis,
    /// Embed each of `input_texts`. No LLM involved.
    Embedding,
    #[serde(other)]
    Unknown,
}

/// One job as returned by the claim endpoint.
#[derive(Debug, Clone, serde::Deserialize)]
struct ClaimedJob {
    job_id: String,
    kind: JobKind,
    /// The texts to operate on. For `synthesis` these are the member
    /// episodes/facts; for `embedding` they are the texts to vectorize.
    #[serde(default)]
    input_texts: Vec<String>,
    /// The memory rows this job's result applies to. The runner does not write
    /// them (the backend owns the inserts) — they are carried for provenance
    /// and logging, so a job's blast radius is visible in the runner's logs.
    #[serde(default)]
    target_ids: Vec<String>,
}

#[derive(Debug, serde::Deserialize)]
struct ClaimResponse {
    #[serde(default)]
    jobs: Vec<ClaimedJob>,
}

/// How one tenant's part of a tick ended, and — ranked by
/// [`TickReport::new`] — how the whole tick did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PollOutcome {
    /// The user's consent (`coord_sync_enabled`) is off — no calls made.
    ConsentOff,
    /// The tenant's `egress_transcript_sync` switch is off, or not known yet —
    /// no calls made.
    EgressOff,
    /// Unpaired (no device JWT) — no calls made.
    NoAuth,
    /// Nothing this tick could serve was waiting. Once a tick has shown that
    /// this machine has no LLM credentials it stops asking about synthesis, so
    /// a tenant read after that may still have synthesis jobs; the tick itself
    /// then normally ranks as `Disabled`.
    Idle,
    /// This runner can't do the work right now (no LLM credentials, or the
    /// local embedding service is down). Jobs it had claimed and could not do
    /// are left un-resulted for the backend reaper — never failed. Carries the
    /// reason for logs/tests.
    Disabled(&'static str),
    /// Processed this many jobs (each got a `result` or `failure` POST).
    Processed(usize),
    /// Transient claim/transport failure — retry after backoff.
    Retry(String),
}

/// The tenants to poll for. Production reads the device's recorded bindings.
type TenantsProvider = Arc<dyn Fn() -> Vec<Uuid> + Send + Sync>;
/// One tenant's consent gate (`None` = the default scope), with the reason when
/// it is closed.
type TenantGate = Arc<dyn Fn(Option<Uuid>) -> TranscriptGate + Send + Sync>;
/// One tenant's device JWT (`None` = the default slot). `None` back means there
/// is no credential for THAT tenant; it never answers with another's.
type TenantBearer = Arc<dyn Fn(Option<&Uuid>) -> Option<String> + Send + Sync>;

/// How a tick ended for one tenant.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct TenantTick {
    /// `None` = the default scope, polled when no binding is recorded.
    tenant: Option<Uuid>,
    outcome: PollOutcome,
}

/// Everything one tick did: a line per tenant, and the outcome they add up to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct TickReport {
    outcome: PollOutcome,
    tenants: Vec<TenantTick>,
}

impl TickReport {
    /// Rank the tenants' outcomes into one. A failure comes first, so the tick
    /// never reads `idle` or `processed` while a tenant that could be claimed
    /// for failed; a closed gate comes last, so it shows only when no tenant
    /// got past its own.
    fn new(tenants: Vec<TenantTick>) -> Self {
        let first = |wanted: fn(&PollOutcome) -> bool| {
            tenants
                .iter()
                .map(|t| &t.outcome)
                .find(|o| wanted(o))
                .cloned()
        };
        let processed: usize = tenants
            .iter()
            .map(|t| match t.outcome {
                PollOutcome::Processed(n) => n,
                _ => 0,
            })
            .sum();
        let outcome = first(|o| matches!(o, PollOutcome::Disabled(_)))
            .or_else(|| first(|o| matches!(o, PollOutcome::Retry(_))))
            .or_else(|| (processed > 0).then_some(PollOutcome::Processed(processed)))
            .or_else(|| first(|o| matches!(o, PollOutcome::Idle)))
            .or_else(|| first(|_| true))
            .unwrap_or(PollOutcome::Idle);
        Self { outcome, tenants }
    }

    /// The reason to back off: every tenant that could be claimed for answered
    /// `Retry`. One tenant's failure among others that worked is not a reason
    /// to poll them all again sooner.
    fn backoff_reason(&self) -> Option<&str> {
        let mut reason = None;
        for t in &self.tenants {
            match &t.outcome {
                PollOutcome::Retry(r) => reason = reason.or(Some(r.as_str())),
                PollOutcome::ConsentOff | PollOutcome::EgressOff | PollOutcome::NoAuth => {}
                PollOutcome::Idle | PollOutcome::Processed(_) | PollOutcome::Disabled(_) => {
                    return None;
                }
            }
        }
        reason
    }
}

/// One tenant's progress through a tick.
struct Lane {
    tenant: Option<Uuid>,
    processed: usize,
    /// A synthesis job was left behind for lack of LLM credentials.
    left_synthesis: bool,
    /// A job was left behind because it could not be embedded, and why.
    unembedded: Option<&'static str>,
    /// Set once the tick is finished with this tenant.
    ended: Option<PollOutcome>,
}

impl Lane {
    /// What this tenant has come to, if its queue is empty now.
    fn drained(&self) -> PollOutcome {
        if self.left_synthesis {
            PollOutcome::Disabled(DISABLED_NO_LLM)
        } else if self.processed > 0 {
            PollOutcome::Processed(self.processed)
        } else if let Some(reason) = self.unembedded {
            PollOutcome::Disabled(reason)
        } else {
            PollOutcome::Idle
        }
    }
}

/// What one claim batch came to.
enum Batch {
    Empty,
    Served {
        processed: usize,
        left_synthesis: bool,
        unembedded: Option<&'static str>,
    },
    /// The claim itself failed.
    Retry(String),
    /// The local embedder stopped working; see [`JobHalt::NoEmbedder`].
    NoEmbedder(&'static str),
}

/// Consent-gated, credential-aware memory-job poller.
pub struct MemoryJobPoller {
    tenants: TenantsProvider,
    gate: TenantGate,
    bearer: TenantBearer,
    synthesizer: Synthesizer,
    /// Local embedding service client — both job kinds route through it.
    embedder: EmbeddingClient,
    /// Warn-once latch per tenant and blocking gate (its health code).
    ///
    /// Before plan `2026-07-22-memory-job-poller-consent-gate-is-silent` the
    /// consent branch returned with no log at any level, so a runner spawned
    /// with consent off said `job poller started` once and then nothing,
    /// forever — three temp runners were diagnosed for hours on exactly that
    /// silence.
    warned: Mutex<HashSet<(Option<Uuid>, u8)>>,
    /// How many closed-gate warnings were logged.
    #[cfg(test)]
    warnings: std::sync::atomic::AtomicUsize,
    /// Where each tick is recorded for `/health`.
    health: Arc<PollerState>,
}

impl std::fmt::Debug for MemoryJobPoller {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MemoryJobPoller").finish()
    }
}

/// The device's bound tenants, the default binding first.
fn bound_tenants() -> Vec<Uuid> {
    default_first(
        qontinui_runner_lib::pair::read_paired_binding_tenant_ids(),
        crate::auth::default_binding_tenant(),
    )
}

fn default_first(mut tenants: Vec<Uuid>, default: Option<Uuid>) -> Vec<Uuid> {
    // Stable, so the other tenants keep the order they were recorded in.
    tenants.sort_by_key(|t| Some(*t) != default);
    tenants
}

impl MemoryJobPoller {
    /// Production constructor: every bound tenant, each behind its own
    /// [`crate::egress::transcript_sync_gate_for`] (the user's
    /// `Settings.coord_sync_enabled` AND that tenant's `egress_transcript_sync`)
    /// and with its own device-JWT slot, synthesizer = warm Claude, embedder =
    /// the local embedding service.
    pub fn new() -> Self {
        let mut poller = Self::for_tenants(
            Arc::new(bound_tenants),
            Arc::new(crate::egress::transcript_sync_gate_for),
            Arc::new(crate::auth::device_bearer_for),
            Arc::new(warm_synthesize),
        );
        poller.health = Arc::clone(&POLLER_STATE);
        poller
    }

    /// Injectable constructor. Records its ticks in a state of its own, not the
    /// process-wide one.
    fn for_tenants(
        tenants: TenantsProvider,
        gate: TenantGate,
        bearer: TenantBearer,
        synthesizer: Synthesizer,
    ) -> Self {
        Self {
            tenants,
            gate,
            bearer,
            synthesizer,
            embedder: EmbeddingClient::new(),
            warned: Mutex::new(HashSet::new()),
            #[cfg(test)]
            warnings: std::sync::atomic::AtomicUsize::new(0),
            health: Arc::new(PollerState::default()),
        }
    }

    /// A poller with no recorded binding: one scope, the default credential's.
    #[cfg(test)]
    fn with_probes(
        gate: Box<dyn Fn() -> bool + Send + Sync>,
        bearer: Box<dyn Fn() -> Option<String> + Send + Sync>,
        synthesizer: Synthesizer,
    ) -> Self {
        Self::for_tenants(
            Arc::new(Vec::new),
            Arc::new(move |_| {
                if gate() {
                    TranscriptGate::Open
                } else {
                    TranscriptGate::UserConsentOff
                }
            }),
            Arc::new(move |_| bearer()),
            synthesizer,
        )
    }

    /// How many closed-gate warnings were logged.
    #[cfg(test)]
    fn warnings(&self) -> usize {
        self.warnings.load(std::sync::atomic::Ordering::Relaxed)
    }

    /// Point the poller at a specific embedding service (tests aim this at a
    /// local fake, or at an unroutable host to drive the embedder-down path).
    #[cfg(test)]
    fn with_embedder(mut self, embedder: EmbeddingClient) -> Self {
        self.embedder = embedder;
        self
    }

    /// Who this tick polls for: each bound tenant, or the default scope when no
    /// binding is recorded.
    ///
    /// The bindings are read from disk, so this runs on the blocking pool.
    async fn scopes(&self) -> Vec<Option<Uuid>> {
        let read = Arc::clone(&self.tenants);
        let tenants = spawn_blocking_tracked(move || read())
            .await
            .unwrap_or_else(|e| {
                warn!("memory_jobs: reading this device's bound tenants failed: {e}");
                Vec::new()
            });
        if tenants.is_empty() {
            vec![None]
        } else {
            tenants.into_iter().map(Some).collect()
        }
    }

    /// Read the consent gates without polling: is any tenant's open? The
    /// startup log line uses this so `job poller started` can say whether the
    /// poller can act at all — `started` on its own is not evidence it works.
    pub(crate) async fn consent_open(&self) -> bool {
        let scopes = self.scopes().await;
        let gate = Arc::clone(&self.gate);
        spawn_blocking_tracked(move || scopes.into_iter().any(|t| gate(t).is_open()))
            .await
            .unwrap_or(false)
    }

    /// The bearer to claim with for `tenant`, or the closed gate that stops us.
    ///
    /// The gate reads settings and the bearer reads secure storage, so both run
    /// on the blocking pool.
    async fn admit(&self, tenant: Option<Uuid>) -> Result<String, PollOutcome> {
        let (gate, bearer) = (Arc::clone(&self.gate), Arc::clone(&self.bearer));
        let read = spawn_blocking_tracked(move || (gate(tenant), bearer(tenant.as_ref()))).await;
        let read = match read {
            Ok(read) => read,
            Err(e) => {
                warn!(
                    ?tenant,
                    "memory_jobs: reading this tenant's gate and credential failed: {e}"
                );
                return Err(PollOutcome::Retry(format!("credential_read: {e}")));
            }
        };
        let closed = match read {
            (TranscriptGate::Open, Some(bearer)) => return Ok(bearer),
            (TranscriptGate::UserConsentOff, _) => PollOutcome::ConsentOff,
            // Without a credential coord is never asked for this tenant's
            // switch, so the switch reads off because it is unknown. The
            // missing credential is what has to be fixed.
            (TranscriptGate::Open | TranscriptGate::TenantSwitchOff, None) => PollOutcome::NoAuth,
            (TranscriptGate::TenantSwitchOff, Some(_)) => PollOutcome::EgressOff,
        };
        let first_time = self
            .warned
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert((tenant, outcome_code(&closed)));
        if first_time {
            #[cfg(test)]
            self.warnings
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let tenant = tenant.map_or_else(|| "default".to_string(), |t| t.to_string());
            match closed {
                PollOutcome::ConsentOff => warn!(
                    %tenant,
                    "memory_jobs: coord_sync_enabled is false — no jobs will be claimed for \
                     this tenant. Enable it in Settings, or write it into this instance's \
                     settings.json."
                ),
                PollOutcome::EgressOff => warn!(
                    %tenant,
                    "memory_jobs: egress_transcript_sync is off for this tenant, or not known \
                     yet — no jobs will be claimed for it. It is the tenant's switch, changed in the web console \
                     under Coord → Tenant policy."
                ),
                _ => warn!(
                    %tenant,
                    "memory_jobs: no device JWT for this tenant — no jobs will be claimed for \
                     it until this runner is paired with it"
                ),
            }
        }
        Err(closed)
    }

    /// Run one tick: serve every bound tenant until none has a job left. See
    /// [`PollOutcome`] for the branches.
    ///
    /// Every return path is recorded so `/health` can report what the poller is
    /// actually doing — see [`poller_health`]. A long drain is recorded after
    /// each round too: a poller working through a backlog must not look hung.
    pub(crate) async fn poll_once(&self, client: &reqwest::Client, base: &str) -> TickReport {
        let report = self.run_tick(client, base.trim_end_matches('/')).await;
        self.record(&report);
        report
    }

    fn record(&self, report: &TickReport) {
        self.health
            .record(outcome_code(&report.outcome), &report.tenants);
    }

    /// Record a tick that could not start: no web backend to claim from.
    fn record_no_web_base(&self) {
        self.health.record(OUTCOME_NO_WEB_BASE, &[]);
    }

    async fn run_tick(&self, client: &reqwest::Client, base: &str) -> TickReport {
        let mut lanes: Vec<Lane> = Vec::new();
        for tenant in self.scopes().await {
            lanes.push(Lane {
                tenant,
                processed: 0,
                left_synthesis: false,
                unembedded: None,
                ended: self.admit(tenant).await.err(),
            });
        }

        // Claiming takes a lease, so prove this machine can embed first: a job
        // claimed here and then dropped waits out the lease before a machine
        // that could have done it gets to try.
        if lanes.iter().any(|lane| lane.ended.is_none()) {
            if let Err(reason) = self.preflight().await {
                info!(%reason, "memory_jobs: this runner can't embed right now — claiming nothing");
                return Self::end_all(&mut lanes, reason);
            }
        }

        let mut kinds = CLAIM_KINDS;
        let mut last_embed_failed = false;
        loop {
            let mut served_any = false;
            for i in 0..lanes.len() {
                let lane = &mut lanes[i];
                if lane.ended.is_some() {
                    continue;
                }
                // Read again before every claim: a long drain must notice that
                // consent was withdrawn, and pick up a refreshed JWT.
                let bearer = match self.admit(lane.tenant).await {
                    Ok(bearer) => bearer,
                    Err(closed) => {
                        lane.ended = Some(closed);
                        continue;
                    }
                };
                match self
                    .serve_batch(client, base, &bearer, kinds, &mut last_embed_failed)
                    .await
                {
                    Batch::Empty => lane.ended = Some(lane.drained()),
                    Batch::Served {
                        processed,
                        left_synthesis,
                        unembedded,
                    } => {
                        served_any = true;
                        lane.processed += processed;
                        lane.unembedded = lane.unembedded.or(unembedded);
                        if left_synthesis {
                            lane.left_synthesis = true;
                            kinds = CLAIM_KINDS_NO_LLM;
                        }
                    }
                    Batch::Retry(reason) => {
                        debug!(tenant = ?lane.tenant, %reason, "memory_jobs: claim failed");
                        lane.ended = Some(PollOutcome::Retry(reason));
                    }
                    Batch::NoEmbedder(reason) => return Self::end_all(&mut lanes, reason),
                }
            }
            if !served_any {
                return Self::report(&lanes);
            }
            self.record(&Self::report(&lanes));
            tokio::time::sleep(ROUND_PAUSE).await;
        }
    }

    /// Prove the local embedder works, and in our space, before claiming.
    async fn preflight(&self) -> Result<(), &'static str> {
        match self.embed_one("preflight", PREFLIGHT_TEXT).await {
            Err(JobHalt::NoEmbedder(reason)) => Err(reason),
            _ => Ok(()),
        }
    }

    /// End the tick for every tenant still being served: no embedder, no work.
    fn end_all(lanes: &mut [Lane], reason: &'static str) -> TickReport {
        for lane in &mut *lanes {
            lane.ended.get_or_insert(PollOutcome::Disabled(reason));
        }
        Self::report(lanes)
    }

    /// The lanes as they stand. One still being served reads as what it has
    /// done so far.
    fn report(lanes: &[Lane]) -> TickReport {
        TickReport::new(
            lanes
                .iter()
                .map(|lane| TenantTick {
                    tenant: lane.tenant,
                    outcome: lane.ended.clone().unwrap_or_else(|| lane.drained()),
                })
                .collect(),
        )
    }

    /// Claim one batch with `bearer` and process it. Results are posted with the
    /// same bearer: the backend applies a result to the tenant that presents it.
    ///
    /// `last_embed_failed` spans the tick: one job that cannot be embedded is
    /// left behind; two, with no embedding job succeeding in between, mean this
    /// machine cannot embed real jobs.
    async fn serve_batch(
        &self,
        client: &reqwest::Client,
        base: &str,
        bearer: &str,
        kinds: &[&str],
        last_embed_failed: &mut bool,
    ) -> Batch {
        let claim_url = format!("{base}/api/v1/memory/jobs/claim");
        // coord-auth-exempt(not-coord): `qontinui-web` `/api/v1/memory/jobs/claim`.
        // It carries the device JWT, but the peer is the web backend, not coord.
        let resp = client
            .post(&claim_url)
            .header("Authorization", format!("Bearer {bearer}"))
            .json(&json!({ "limit": CLAIM_LIMIT, "kinds": kinds }))
            .send()
            .await;

        let jobs = match parse_claim(resp).await {
            Ok(j) => j,
            Err(reason) => return Batch::Retry(reason),
        };
        if jobs.is_empty() {
            return Batch::Empty;
        }

        let mut processed = 0usize;
        let mut left_synthesis = false;
        let mut unembedded = None;
        for job in jobs {
            // Dispatch on the job's kind. Each arm yields either a result body
            // to post, or a halt that leaves this job for the backend reaper.
            let (kind, result) = match job.kind {
                // Known by now: don't ask the warm provider again.
                JobKind::Synthesis if left_synthesis => ("synthesis", Err(JobHalt::NoLlm)),
                JobKind::Synthesis => ("synthesis", self.run_synthesis_job(&job).await),
                JobKind::Embedding => ("embedding", self.run_embedding_job(&job).await),
                JobKind::Unknown => {
                    // We asked for kinds we can serve, so this is a server
                    // contract break, not a capability gap. Fail it: leaving it
                    // un-resulted would have the reaper hand it straight back.
                    warn!(
                        job_id = %job.job_id,
                        "memory_jobs: claimed a job of an unknown kind — posting failure"
                    );
                    let reason = "runner cannot serve this job kind (unknown to this build)";
                    ("unknown", Ok(ResultBody::Failure(reason.to_string())))
                }
            };
            let body = match result {
                Ok(body) => body,
                Err(JobHalt::Skip) => continue,
                Err(JobHalt::NoLlm) => {
                    info!(
                        job_id = %job.job_id,
                        kind,
                        reason = DISABLED_NO_LLM,
                        "memory_jobs: leaving claimed job un-resulted for the backend reaper; \
                         embedding jobs go on"
                    );
                    left_synthesis = true;
                    continue;
                }
                Err(JobHalt::NoEmbedder(reason)) => {
                    // The embedding service answers a text it cannot handle the
                    // way it answers when it is broken, so one bad job must not
                    // cost every tenant its tick. A second failure is
                    // the machine: the preflight text is short, and real jobs
                    // can fail while it still works.
                    let leave_only_this = !*last_embed_failed && self.preflight().await.is_ok();
                    *last_embed_failed = true;
                    warn!(
                        job_id = %job.job_id,
                        kind,
                        %reason,
                        ends_tick = !leave_only_this,
                        "memory_jobs: could not embed this job — leaving it un-resulted for \
                         the backend reaper"
                    );
                    if leave_only_this {
                        unembedded = Some(reason);
                        continue;
                    }
                    return Batch::NoEmbedder(reason);
                }
            };

            // Not reset by a synthesis: it embeds through another route.
            if matches!(body, ResultBody::Embedding(_)) {
                *last_embed_failed = false;
            }
            self.post_result(client, base, bearer, &job.job_id, body)
                .await;
            processed += 1;
        }

        Batch::Served {
            processed,
            left_synthesis,
            unembedded,
        }
    }

    /// `kind="synthesis"`: distill the member texts via the warm Claude
    /// provider, then embed the synthesized text locally. Posting the vector
    /// alongside the text is what lets the backend drop its own embed call.
    async fn run_synthesis_job(&self, job: &ClaimedJob) -> Result<ResultBody, JobHalt> {
        let synth = Arc::clone(&self.synthesizer);
        let texts = job.input_texts.clone();
        let outcome = match spawn_blocking_tracked(move || synth(&texts)).await {
            Ok(o) => o,
            Err(e) => {
                // Join failure (panic in the closure) — treat as transient:
                // leave the job un-resulted for the reaper, keep going.
                warn!(job_id = %job.job_id, error = %e, "memory_jobs: synth task join failed");
                return Err(JobHalt::Skip);
            }
        };

        let (text, cache_read_tokens, cache_creation_tokens) = match outcome {
            SynthOutcome::Disabled => return Err(JobHalt::NoLlm),
            SynthOutcome::Failed(reason) => {
                warn!(job_id = %job.job_id, %reason, "memory_jobs: synthesis failed — posting failure");
                return Ok(ResultBody::Failure(reason));
            }
            SynthOutcome::Ok {
                text,
                cache_read_tokens,
                cache_creation_tokens,
            } => (text, cache_read_tokens, cache_creation_tokens),
        };

        let embedding = self.embed_one(&job.job_id, &text).await?;

        info!(
            job_id = %job.job_id,
            targets = job.target_ids.len(),
            result_bytes = text.len(),
            cache_read_tokens,
            cache_creation_tokens,
            "memory_jobs: synthesized mental model + embedded it locally"
        );
        Ok(ResultBody::Synthesis { text, embedding })
    }

    /// `kind="embedding"`: batch the job's texts through the local embedding
    /// service. One vector per input, same order — the backend zips them back
    /// onto `target_ids` positionally.
    async fn run_embedding_job(&self, job: &ClaimedJob) -> Result<ResultBody, JobHalt> {
        if job.input_texts.is_empty() {
            // A bad job, not a runner outage: fail it rather than letting the
            // reaper hand back an empty job forever.
            warn!(job_id = %job.job_id, "memory_jobs: embedding job has no input texts — posting failure");
            return Ok(ResultBody::Failure(
                "embedding job carried no input texts".to_string(),
            ));
        }

        // `_checked`: the count check below already treats a broken embedder
        // contract as "leave it for the reaper", and a vector of the wrong
        // WIDTH is the same class of break — one the backend, not this runner,
        // would otherwise be the first to notice (with a 422 `post_result`
        // swallows).
        let embeddings = match self
            .embedder
            .compute_batch_embeddings_checked(&job.input_texts)
            .await
        {
            Ok(e) => e,
            Err(EmbedFailure::WrongWidth { got }) => {
                warn!(
                    job_id = %job.job_id,
                    got,
                    want = crate::database::embeddings::EMBEDDING_DIM,
                    "memory_jobs: local embedder returned an off-spec vector width"
                );
                return Err(JobHalt::NoEmbedder(DISABLED_EMBEDDER_OFF_SPEC));
            }
            Err(e) => {
                debug!(job_id = %job.job_id, error = %e, "memory_jobs: local embed failed");
                return Err(JobHalt::NoEmbedder(DISABLED_NO_EMBEDDER));
            }
        };
        if embeddings.len() != job.input_texts.len() {
            // The embedding service broke its contract. That's this runner
            // misbehaving, not a bad job — leave the job for the reaper.
            warn!(
                job_id = %job.job_id,
                got = embeddings.len(),
                want = job.input_texts.len(),
                "memory_jobs: embedding service returned the wrong vector count"
            );
            return Err(JobHalt::NoEmbedder(DISABLED_NO_EMBEDDER));
        }

        info!(
            job_id = %job.job_id,
            targets = job.target_ids.len(),
            vectors = embeddings.len(),
            "memory_jobs: embedded job inputs locally"
        );
        Ok(ResultBody::Embedding(embeddings))
    }

    /// Embed one text, mapping a local-embedder outage onto the leave-it-for-
    /// the-reaper branch rather than a `failure`.
    ///
    /// `_checked` because this vector LEAVES the machine, tagged with
    /// [`EMBEDDING_MODEL_TAG`]: the backend rejects a non-`EMBEDDING_DIM`
    /// vector with a 422, and `post_result` swallows a rejected POST
    /// best-effort — so an off-spec embedder would spin claim → embed → 422 →
    /// reap forever, with a debug line as the only trace. An off-spec vector is
    /// the embedder not working, so it takes the same branch as one that is
    /// down.
    async fn embed_one(&self, job_id: &str, text: &str) -> Result<Vec<f32>, JobHalt> {
        match self.embedder.compute_text_embedding_checked(text).await {
            Ok(e) => Ok(e),
            Err(EmbedFailure::WrongWidth { got }) => {
                warn!(
                    job_id,
                    got,
                    want = crate::database::embeddings::EMBEDDING_DIM,
                    "memory_jobs: local embedder returned an off-spec vector width"
                );
                Err(JobHalt::NoEmbedder(DISABLED_EMBEDDER_OFF_SPEC))
            }
            Err(e) => {
                debug!(job_id, error = %e, "memory_jobs: local embed failed");
                Err(JobHalt::NoEmbedder(DISABLED_NO_EMBEDDER))
            }
        }
    }

    /// POST a job result (success or failure). Best-effort: a rejected/failed
    /// POST is logged and the job is left for the backend reaper — never a
    /// panic, never a wedge.
    async fn post_result(
        &self,
        client: &reqwest::Client,
        base: &str,
        bearer: &str,
        job_id: &str,
        body: ResultBody,
    ) {
        let url = format!("{base}/api/v1/memory/jobs/{job_id}/result");
        let payload = match &body {
            ResultBody::Synthesis { text, embedding } => json!({
                "result": {
                    "result_text": text,
                    "embedding": embedding,
                    "embedding_model": EMBEDDING_MODEL_TAG,
                }
            }),
            ResultBody::Embedding(embeddings) => json!({
                "result": {
                    "embeddings": embeddings,
                    "embedding_model": EMBEDDING_MODEL_TAG,
                }
            }),
            ResultBody::Failure(reason) => json!({ "failure": reason }),
        };
        // coord-auth-exempt(not-coord): `qontinui-web` `/api/v1/memory/jobs/*`
        // result publish.
        match client
            .post(&url)
            .header("Authorization", format!("Bearer {bearer}"))
            .json(&payload)
            .send()
            .await
        {
            Ok(resp) if resp.status().is_success() => {
                debug!(job_id, kind = body.kind(), "memory_jobs: result posted");
            }
            Ok(resp) => {
                warn!(
                    job_id,
                    status = %resp.status(),
                    kind = body.kind(),
                    "memory_jobs: result POST rejected — job left for reaper"
                );
            }
            Err(e) => {
                warn!(job_id, error = %e, kind = body.kind(), "memory_jobs: result POST failed — job left for reaper");
            }
        }
    }
}

impl Default for MemoryJobPoller {
    fn default() -> Self {
        Self::new()
    }
}

/// What we're posting back for a job.
enum ResultBody {
    /// A synthesized mental model plus its locally-computed vector.
    Synthesis { text: String, embedding: Vec<f32> },
    /// One vector per the job's `input_texts`, in order.
    Embedding(Vec<Vec<f32>>),
    /// The job itself is bad — burn an `attempt` so it can't wedge.
    Failure(String),
}

impl ResultBody {
    fn kind(&self) -> &'static str {
        match self {
            ResultBody::Synthesis { .. } => "synthesis_result",
            ResultBody::Embedding(_) => "embedding_result",
            ResultBody::Failure(_) => "failure",
        }
    }
}

/// Why an arm produced no result body. Distinct from [`ResultBody::Failure`],
/// which IS a result (a negative one) — these two never post anything.
enum JobHalt {
    /// No LLM credentials. Leave this job un-resulted for the backend reaper
    /// and claim no more synthesis this tick; embedding jobs go on. Never a
    /// `failure` POST — that would burn the job's `attempt` for a condition the
    /// job did not cause.
    NoLlm,
    /// The local embedder gave no usable vector for this job. Leave it
    /// un-resulted, for the same reason; [`MemoryJobPoller::serve_batch`]
    /// decides whether the tick goes on.
    NoEmbedder(&'static str),
    /// Skip just this job (e.g. a panicking synthesizer closure) and continue
    /// the batch. Also leaves the job for the reaper.
    Skip,
}

/// Parse the claim response, mapping every failure class to a `Retry` reason.
async fn parse_claim(
    resp: Result<reqwest::Response, reqwest::Error>,
) -> Result<Vec<ClaimedJob>, String> {
    let resp = resp.map_err(|e| format!("claim transport: {e}"))?;
    let status = resp.status();
    if !status.is_success() {
        let detail = resp.text().await.unwrap_or_default();
        let detail: String = detail.chars().take(256).collect();
        return Err(format!("claim {status}: {detail}"));
    }
    let parsed: ClaimResponse = resp.json().await.map_err(|e| format!("claim parse: {e}"))?;
    Ok(parsed.jobs)
}

/// Build the per-job user message from the member texts.
fn build_synthesis_user_message(member_texts: &[String]) -> String {
    let mut msg = String::from(
        "Distill the following related memory episodes/facts into ONE durable mental \
         model, following the rules exactly:\n\n",
    );
    for (i, t) in member_texts.iter().enumerate() {
        msg.push_str(&format!("Episode {}:\n{}\n\n", i + 1, t.trim()));
    }
    msg.push_str("Mental model:");
    msg
}

/// Production synthesizer: run the member texts through the warm Claude
/// provider. Runs on a blocking thread (the warm client is `reqwest::blocking`).
fn warm_synthesize(member_texts: &[String]) -> SynthOutcome {
    use crate::ai_provider::claude_api_warm;

    if member_texts.is_empty() {
        return SynthOutcome::Failed("no member texts to synthesize".to_string());
    }

    let claude_api_settings = crate::settings::get_ai_settings().claude_api;
    let user_message = build_synthesis_user_message(member_texts);

    let response = claude_api_warm::run_claude_api_warm(
        MEMORY_SYNTHESIS_SYSTEM_V1,
        &user_message,
        &claude_api_settings,
        Some(SYNTHESIS_MODEL),
        None,      // no doctor handle
        Some(0.2), // low temperature — durable generalization, not creativity
        Some(MAX_SYNTHESIS_TOKENS),
    );

    // No credentials (keychain key absent AND no Claude CLI OAuth): leave the
    // job for the reaper rather than failing it.
    if claude_api_warm::is_no_credential_error(&response) {
        return SynthOutcome::Disabled;
    }

    if !response.success {
        return SynthOutcome::Failed(
            response
                .error
                .unwrap_or_else(|| "warm provider returned an unspecified error".to_string()),
        );
    }

    let text = response.output.trim().to_string();
    if text.is_empty() {
        return SynthOutcome::Failed("synthesis produced empty output".to_string());
    }
    if text.len() > MAX_RESULT_BYTES {
        return SynthOutcome::Failed(format!(
            "synthesis exceeded {MAX_RESULT_BYTES} bytes ({} bytes)",
            text.len()
        ));
    }

    SynthOutcome::Ok {
        text,
        cache_read_tokens: response.cache_read_tokens.unwrap_or(0),
        cache_creation_tokens: response.cache_creation_tokens.unwrap_or(0),
    }
}

// ---------------------------------------------------------------------------
// Observability — the poller's effective state, for `/health`
// ---------------------------------------------------------------------------
//
// Plan `2026-07-22-memory-job-poller-consent-gate-is-silent` item 3. A poll
// loop is invisible from outside itself: `job poller started` is emitted once
// and every subsequent tick is silent by design (a 600 s cadence that logged
// per tick would be noise). So each tick stamps its outcome here and `/health`
// renders it as `memoryJobPoller`, which is what a spawn-and-verify script
// needs — "the process is up" is not "the poller can claim".
//
// Deliberately NOT part of `/health`'s `status` derivation: consent off is a
// legitimate configuration, not a degradation, and downgrading a healthy
// runner for honouring a consent gate would be wrong. The bug this closes is
// silence, not the default.

const OUTCOME_NONE: u8 = 0;
const OUTCOME_CONSENT_OFF: u8 = 1;
const OUTCOME_NO_AUTH: u8 = 2;
const OUTCOME_NO_WEB_BASE: u8 = 3;
const OUTCOME_IDLE: u8 = 4;
const OUTCOME_DISABLED: u8 = 5;
const OUTCOME_PROCESSED: u8 = 6;
const OUTCOME_RETRY: u8 = 7;
const OUTCOME_EGRESS_OFF: u8 = 8;

/// The poller as `/health` sees it.
#[derive(Debug, Default)]
struct PollerState {
    /// Set once the poll loop task has been spawned.
    spawned: AtomicBool,
    /// The most recent tick, or the running one as of its last round; `None` =
    /// nothing recorded yet.
    last_tick: Mutex<Option<RecordedTick>>,
}

#[derive(Debug, Clone)]
struct RecordedTick {
    code: u8,
    unix_ms: u64,
    /// Each bound tenant's outcome code, rebuilt from the bindings every tick.
    tenants: Vec<(Uuid, u8)>,
}

/// The production poller's state.
static POLLER_STATE: LazyLock<Arc<PollerState>> = LazyLock::new(Arc::default);

impl PollerState {
    fn record(&self, code: u8, tenants: &[TenantTick]) {
        let unix_ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_millis() as u64)
            .unwrap_or(0);
        let tick = RecordedTick {
            code,
            unix_ms,
            tenants: tenants
                .iter()
                .filter_map(|t| Some((t.tenant?, outcome_code(&t.outcome))))
                .collect(),
        };
        *self
            .last_tick
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = Some(tick);
    }

    fn render(&self) -> JsonValue {
        let tick = self
            .last_tick
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        render_poller_health(self.spawned.load(Ordering::Relaxed), tick.as_ref())
    }
}

fn outcome_code(outcome: &PollOutcome) -> u8 {
    match outcome {
        PollOutcome::ConsentOff => OUTCOME_CONSENT_OFF,
        PollOutcome::EgressOff => OUTCOME_EGRESS_OFF,
        PollOutcome::NoAuth => OUTCOME_NO_AUTH,
        PollOutcome::Idle => OUTCOME_IDLE,
        PollOutcome::Disabled(_) => OUTCOME_DISABLED,
        PollOutcome::Processed(_) => OUTCOME_PROCESSED,
        PollOutcome::Retry(_) => OUTCOME_RETRY,
    }
}

/// The `(lastOutcome, gatesOpen, blockedBy)` an outcome code stands for.
fn describe_outcome(code: u8) -> (Option<&'static str>, Option<bool>, Option<&'static str>) {
    // `gatesOpen` answers "were consent, auth and a resolvable base all
    // satisfied?". It is NOT "a claim went out" (a failed preflight stops the
    // tick before one) nor "the work succeeded": `disabled` and `retry` both got
    // through the gates.
    match code {
        OUTCOME_CONSENT_OFF => (Some("consent_off"), Some(false), Some("coord_sync_enabled")),
        OUTCOME_EGRESS_OFF => (
            Some("egress_off"),
            Some(false),
            Some("egress_transcript_sync"),
        ),
        OUTCOME_NO_AUTH => (Some("no_auth"), Some(false), Some("device_jwt")),
        OUTCOME_NO_WEB_BASE => (Some("no_web_base"), Some(false), Some("web_backend_base")),
        OUTCOME_IDLE => (Some("idle"), Some(true), None),
        OUTCOME_DISABLED => (
            Some("disabled"),
            Some(true),
            Some("llm_credentials_or_embedding_service"),
        ),
        OUTCOME_PROCESSED => (Some("processed"), Some(true), None),
        OUTCOME_RETRY => (Some("retry"), Some(true), Some("transient_transport")),
        // Nothing recorded yet (the loop waits `INITIAL_DELAY` before its first
        // poll). UNKNOWN — deliberately not rendered as "fine".
        _ => (None, None, None),
    }
}

/// Pure renderer, split out so each case is testable on its own.
fn render_poller_health(spawned: bool, tick: Option<&RecordedTick>) -> JsonValue {
    let (last_outcome, gates_open, blocked_by) =
        describe_outcome(tick.map_or(OUTCOME_NONE, |t| t.code));
    let tenants: Vec<JsonValue> = tick
        .into_iter()
        .flat_map(|t| {
            t.tenants
                .iter()
                .map(move |(tenant, code)| (t, tenant, *code))
        })
        .map(|(t, tenant, code)| {
            let (last_outcome, gates_open, blocked_by) = describe_outcome(code);
            json!({
                "tenant_id": tenant,
                "lastOutcome": last_outcome,
                "gatesOpen": gates_open,
                "blockedBy": blocked_by,
                "lastTickUnixMs": t.unix_ms,
            })
        })
        .collect();
    json!({
        "spawned": spawned,
        "lastOutcome": last_outcome,
        "gatesOpen": gates_open,
        "blockedBy": blocked_by,
        "lastTickUnixMs": tick.map(|t| t.unix_ms),
        "tenants": tenants,
    })
}

/// The memory job poller's effective state, for `/health`.
///
/// `lastOutcome` / `gatesOpen` / `blockedBy` are `null` until the first round
/// of the first tick is done — that is UNKNOWN, never "healthy". A tick is
/// recorded after each of its rounds and at its end. `tenants` has one entry
/// per bound tenant that tick looked at; the top-level fields rank them (see
/// [`TickReport::new`]).
pub fn poller_health() -> JsonValue {
    POLLER_STATE.render()
}

/// Spawn the memory-job poll loop as a Tauri background task. Mirrors
/// `memory::scheduler::start_memory_scheduler`'s spawn shape.
pub fn start_memory_job_poller() -> tauri::async_runtime::JoinHandle<()> {
    let poller = Arc::new(MemoryJobPoller::new());
    POLLER_STATE.spawned.store(true, Ordering::Relaxed);
    tauri::async_runtime::spawn(run_poll_loop(poller))
}

async fn run_poll_loop(poller: Arc<MemoryJobPoller>) {
    tokio::time::sleep(INITIAL_DELAY).await;
    // Say whether the poller can ACT, not just that it exists. `job poller
    // started` on its own is actively misleading when the consent gate is
    // closed.
    let consent_open = poller.consent_open().await;
    info!(
        kinds = ?CLAIM_KINDS,
        consent = consent_open,
        "memory_jobs: job poller started (tick every {}s, consent={} — {})",
        TICK_IDLE.as_secs(),
        if consent_open { "on" } else { "off" },
        if consent_open { "ACTIVE" } else { "IDLE" }
    );

    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(30))
        .build()
        .unwrap_or_else(|e| {
            warn!(error = %e, "memory_jobs: reqwest client build failed; using default");
            reqwest::Client::new()
        });

    let warned_no_base = Once::new();
    let mut backoff = BACKOFF_INITIAL;

    loop {
        let Some(base) = resolve_web_base() else {
            poller.record_no_web_base();
            warned_no_base.call_once(|| {
                warn!(
                    "memory_jobs: no web backend base resolvable (QONTINUI_WEB_BASE unset \
                     and no profile coord_url) — job poller idle until configured"
                );
            });
            tokio::time::sleep(TICK_IDLE).await;
            continue;
        };

        let report = poller.poll_once(&client, &base).await;
        if let Some(reason) = report.backoff_reason() {
            debug!(%reason, "memory_jobs: every claim failed; backing off");
            tokio::time::sleep(backoff).await;
            backoff = std::cmp::min(backoff * 2, BACKOFF_MAX);
        } else {
            backoff = BACKOFF_INITIAL;
            tokio::time::sleep(TICK_IDLE).await;
        }
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{
        extract::{Path, State as AxumState},
        routing::post,
        Json, Router,
    };
    use tokio::net::TcpListener;
    use tokio::sync::Mutex as TokMutex;

    #[derive(Default)]
    struct JobRecorder {
        claim_calls: usize,
        /// Bodies of each claim POST — proves the `kinds` filter goes out.
        claim_bodies: Vec<JsonValue>,
        /// (job_id, body) for each result POST.
        result_calls: Vec<(String, JsonValue)>,
        /// Jobs to serve on the (first) claim; taken so a re-poll sees empty.
        jobs: Vec<JsonValue>,
    }

    fn synth_job(id: &str, texts: &[&str]) -> JsonValue {
        json!({
            "job_id": id,
            "kind": "synthesis",
            "input_texts": texts.iter().map(|t| t.to_string()).collect::<Vec<_>>(),
            "target_ids": ["11111111-1111-4111-8111-111111111111"],
        })
    }

    fn embed_job(id: &str, texts: &[&str]) -> JsonValue {
        json!({
            "job_id": id,
            "kind": "embedding",
            "input_texts": texts.iter().map(|t| t.to_string()).collect::<Vec<_>>(),
            "target_ids": texts
                .iter()
                .enumerate()
                .map(|(i, _)| format!("2222222{i}-2222-4222-8222-222222222222"))
                .collect::<Vec<_>>(),
        })
    }

    async fn spawn_fake_jobs_web(jobs: Vec<JsonValue>) -> (String, Arc<TokMutex<JobRecorder>>) {
        let rec = Arc::new(TokMutex::new(JobRecorder {
            jobs,
            ..JobRecorder::default()
        }));
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let app: Router = Router::new()
            .route(
                "/api/v1/memory/jobs/claim",
                post(
                    |AxumState(state): AxumState<Arc<TokMutex<JobRecorder>>>,
                     Json(body): Json<JsonValue>| async move {
                        let mut g = state.lock().await;
                        g.claim_calls += 1;
                        g.claim_bodies.push(body);
                        let jobs = std::mem::take(&mut g.jobs);
                        Json(json!({ "jobs": jobs }))
                    },
                ),
            )
            .route(
                "/api/v1/memory/jobs/{job_id}/result",
                post(
                    |AxumState(state): AxumState<Arc<TokMutex<JobRecorder>>>,
                     Path(job_id): Path<String>,
                     Json(body): Json<JsonValue>| async move {
                        let mut g = state.lock().await;
                        let status = if body.get("failure").is_some() {
                            "recorded"
                        } else {
                            "applied"
                        };
                        g.result_calls.push((job_id, body));
                        Json(json!({ "status": status }))
                    },
                ),
            )
            .with_state(rec.clone());
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        (format!("http://{addr}"), rec)
    }

    /// Deterministic stand-in for the local embedding service. Serves both
    /// routes `EmbeddingClient` uses (`compute-text`, and the `compute-batch`
    /// URL it derives from it) and returns index-keyed 384-dim vectors so a
    /// test can prove per-input alignment.
    async fn spawn_fake_embedder() -> String {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let app: Router = Router::new()
            .route(
                "/api/embeddings/compute-batch",
                post(|Json(body): Json<JsonValue>| async move {
                    let n = body["texts"].as_array().map(Vec::len).unwrap_or(0);
                    let embeddings: Vec<Vec<f32>> = (0..n).map(|i| vec![i as f32; 384]).collect();
                    Json(json!({ "embeddings": embeddings }))
                }),
            )
            .route(
                "/api/embeddings/compute-text",
                post(|| async { Json(json!({ "embedding": vec![0.5f32; 384] })) }),
            );
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        format!("http://{addr}/api/embeddings/compute-text")
    }

    /// A poller whose embedder is up (points at a local fake).
    async fn poller(
        gate_open: bool,
        bearer: Option<&'static str>,
        synth: Synthesizer,
    ) -> MemoryJobPoller {
        let embed_url = spawn_fake_embedder().await;
        poller_with_embed_url(gate_open, bearer, synth, &embed_url)
    }

    fn poller_with_embed_url(
        gate_open: bool,
        bearer: Option<&'static str>,
        synth: Synthesizer,
        embed_url: &str,
    ) -> MemoryJobPoller {
        MemoryJobPoller::with_probes(
            Box::new(move || gate_open),
            Box::new(move || bearer.map(str::to_string)),
            synth,
        )
        .with_embedder(EmbeddingClient::with_url(embed_url))
    }

    /// Nothing listens on port 1 — connection refused for both the batch route
    /// and `compute_batch_embeddings`' per-text fallback.
    const EMBEDDER_DOWN_URL: &str = "http://127.0.0.1:1/api/embeddings/compute-text";

    fn ok_synth() -> Synthesizer {
        Arc::new(|texts: &[String]| SynthOutcome::Ok {
            text: format!("synth:{}", texts.join("|")),
            cache_read_tokens: 5,
            cache_creation_tokens: 2,
        })
    }

    // -----------------------------------------------------------------------
    // Gates — these govern EVERY kind, not just synthesis
    // -----------------------------------------------------------------------

    #[tokio::test(flavor = "multi_thread")]
    async fn consent_gate_off_makes_no_http_calls() {
        let (base, rec) = spawn_fake_jobs_web(vec![synth_job("j1", &["a", "b"])]).await;
        let p = poller(
            false,
            Some("test.jwt"),
            Arc::new(|_| SynthOutcome::Disabled),
        )
        .await;
        let outcome = p.poll_once(&reqwest::Client::new(), &base).await.outcome;
        assert_eq!(outcome, PollOutcome::ConsentOff);
        let g = rec.lock().await;
        assert_eq!(g.claim_calls, 0, "consent off ⇒ no claim call");
        assert!(g.result_calls.is_empty());
    }

    /// Plan `2026-07-22-memory-job-poller-consent-gate-is-silent`, Acceptance
    /// bullet 4: the consent branch must WARN, and warn exactly once across N
    /// calls — the silence, not the default, was the bug.
    #[tokio::test(flavor = "multi_thread")]
    async fn consent_gate_off_warns_exactly_once_across_many_polls() {
        let (base, rec) = spawn_fake_jobs_web(vec![synth_job("j1", &["a"])]).await;
        let p = poller(false, Some("test.jwt"), ok_synth()).await;
        assert_eq!(p.warnings(), 0, "nothing warned before the first tick");
        let client = reqwest::Client::new();
        for _ in 0..5 {
            assert_eq!(
                p.poll_once(&client, &base).await.outcome,
                PollOutcome::ConsentOff,
                "the gate stays closed"
            );
        }
        assert_eq!(
            p.warnings(),
            1,
            "consent warn fires ONCE across N ticks, not once per 600s tick"
        );
        assert_eq!(rec.lock().await.claim_calls, 0, "still zero network calls");
    }

    /// The mirror image: consent ON must log no consent warning at all
    /// (Acceptance bullet 3). Flipping the gate open also produces a real
    /// claim attempt on the very next tick — the poller re-reads the gate per
    /// tick, so no restart is needed (Acceptance bullet 2).
    #[tokio::test(flavor = "multi_thread")]
    async fn consent_on_never_warns_and_claims_on_the_next_tick() {
        let (base, rec) = spawn_fake_jobs_web(vec![]).await;
        let open = Arc::new(AtomicBool::new(false));
        let gate_flag = Arc::clone(&open);
        let embed_url = spawn_fake_embedder().await;
        let p = MemoryJobPoller::with_probes(
            Box::new(move || gate_flag.load(Ordering::Relaxed)),
            Box::new(|| Some("test.jwt".to_string())),
            ok_synth(),
        )
        .with_embedder(EmbeddingClient::with_url(&embed_url));
        let client = reqwest::Client::new();

        assert_eq!(
            p.poll_once(&client, &base).await.outcome,
            PollOutcome::ConsentOff
        );
        assert_eq!(rec.lock().await.claim_calls, 0);

        // No restart — just flip the flag the gate reads.
        open.store(true, Ordering::Relaxed);
        assert_eq!(
            p.poll_once(&client, &base).await.outcome,
            PollOutcome::Idle,
            "gate open ⇒ the claim actually goes out"
        );
        assert_eq!(
            rec.lock().await.claim_calls,
            1,
            "a claim attempt on the next tick, no restart"
        );
        assert_eq!(
            p.warnings(),
            1,
            "the one warn was from the closed tick; the open tick adds none"
        );
    }

    /// A poller that has NEVER seen a closed gate warns zero times.
    #[tokio::test(flavor = "multi_thread")]
    async fn consent_on_from_the_start_logs_no_consent_warning() {
        let (base, _rec) = spawn_fake_jobs_web(vec![]).await;
        let p = poller(true, Some("test.jwt"), ok_synth()).await;
        assert_eq!(
            p.poll_once(&reqwest::Client::new(), &base).await.outcome,
            PollOutcome::Idle
        );
        assert_eq!(p.warnings(), 0);
    }

    // -----------------------------------------------------------------------
    // `/health` surface (plan 2026-07-22 item 3)
    // -----------------------------------------------------------------------

    fn tick(code: u8, unix_ms: u64) -> RecordedTick {
        RecordedTick {
            code,
            unix_ms,
            tenants: Vec::new(),
        }
    }

    /// Before the first tick the poller state is UNKNOWN, and must render as
    /// nulls rather than as a healthy-looking default.
    #[test]
    fn poller_health_before_first_tick_is_unknown_not_healthy() {
        let h = render_poller_health(true, None);
        assert_eq!(h["spawned"], json!(true));
        assert!(h["lastOutcome"].is_null());
        assert!(h["gatesOpen"].is_null());
        assert!(h["blockedBy"].is_null());
        assert!(h["lastTickUnixMs"].is_null());
    }

    /// The case the plan exists for: spawned, ticking, and unable to claim —
    /// and `/health` says so, naming the flag.
    #[test]
    fn poller_health_names_the_consent_flag_when_the_gate_is_closed() {
        let h = render_poller_health(true, Some(&tick(OUTCOME_CONSENT_OFF, 1_700_000_000_000)));
        assert_eq!(h["spawned"], json!(true));
        assert_eq!(h["lastOutcome"], json!("consent_off"));
        assert_eq!(h["gatesOpen"], json!(false));
        assert_eq!(h["blockedBy"], json!("coord_sync_enabled"));
        assert_eq!(h["lastTickUnixMs"], json!(1_700_000_000_000u64));
    }

    /// L3: when the TENANT's `egress_transcript_sync` switch is what closed the
    /// gate, `/health` names that switch — not the user's toggle.
    #[tokio::test]
    async fn poller_health_names_the_tenant_switch_when_it_closed_the_gate() {
        use crate::egress::{test_support::pin, Flow, Level};
        let _pin = pin(Flow::TranscriptSync, Level::Off);
        // Read here: the pin holds on this thread, and a tick reads its gates on
        // the blocking pool.
        let gate = crate::egress::transcript_gate_with(
            crate::egress::permit_for(Flow::TranscriptSync, None).allowed,
            || true,
        );
        let p = MemoryJobPoller::for_tenants(
            Arc::new(Vec::new),
            Arc::new(move |_| gate),
            Arc::new(|_| Some("test.jwt".to_string())),
            ok_synth(),
        );
        p.poll_once(&reqwest::Client::new(), "http://127.0.0.1:9")
            .await;
        assert_eq!(
            p.health.render()["blockedBy"],
            json!("egress_transcript_sync")
        );
    }

    /// `gatesOpen` is "did the gates pass", not "did the work succeed":
    /// `disabled` and `retry` both cleared consent + auth + base.
    #[test]
    fn poller_health_separates_gates_from_outcome() {
        for (code, outcome, gates) in [
            (OUTCOME_NO_AUTH, "no_auth", false),
            (OUTCOME_NO_WEB_BASE, "no_web_base", false),
            (OUTCOME_IDLE, "idle", true),
            (OUTCOME_DISABLED, "disabled", true),
            (OUTCOME_PROCESSED, "processed", true),
            (OUTCOME_RETRY, "retry", true),
        ] {
            let h = render_poller_health(true, Some(&tick(code, 1)));
            assert_eq!(h["lastOutcome"], json!(outcome));
            assert_eq!(h["gatesOpen"], json!(gates), "gatesOpen for {outcome}");
        }
    }

    /// Every `PollOutcome` variant maps to a distinct, non-`NONE` code — so a
    /// new variant added later cannot silently render as "no tick yet".
    #[test]
    fn every_poll_outcome_has_a_health_code() {
        let all = [
            PollOutcome::ConsentOff,
            PollOutcome::EgressOff,
            PollOutcome::NoAuth,
            PollOutcome::Idle,
            PollOutcome::Disabled("x"),
            PollOutcome::Processed(1),
            PollOutcome::Retry("x".into()),
        ];
        let mut seen = std::collections::BTreeSet::new();
        for o in &all {
            let c = outcome_code(o);
            assert_ne!(c, OUTCOME_NONE, "{o:?} must not map to NONE");
            assert!(seen.insert(c), "{o:?} reuses code {c}");
            assert!(
                render_poller_health(true, Some(&tick(c, 1)))["lastOutcome"].is_string(),
                "{o:?} must render a label"
            );
        }
    }

    /// Claiming an `embedding` job pulls tenant content onto this device just
    /// as a `synthesis` job does, so the SAME consent gate must govern it.
    #[tokio::test(flavor = "multi_thread")]
    async fn consent_gate_off_blocks_embedding_jobs_too() {
        let (base, rec) = spawn_fake_jobs_web(vec![embed_job("e1", &["a"])]).await;
        let p = poller(false, Some("test.jwt"), ok_synth()).await;
        assert_eq!(
            p.poll_once(&reqwest::Client::new(), &base).await.outcome,
            PollOutcome::ConsentOff
        );
        assert_eq!(
            rec.lock().await.claim_calls,
            0,
            "consent off ⇒ not even a claim for embedding work"
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn unpaired_no_bearer_makes_no_http_calls() {
        let (base, rec) = spawn_fake_jobs_web(vec![synth_job("j1", &["a"])]).await;
        let p = poller(true, None, Arc::new(|_| SynthOutcome::Disabled)).await;
        let outcome = p.poll_once(&reqwest::Client::new(), &base).await.outcome;
        assert_eq!(outcome, PollOutcome::NoAuth);
        let g = rec.lock().await;
        assert_eq!(g.claim_calls, 0, "no device JWT ⇒ no claim call");
        assert!(g.result_calls.is_empty());
    }

    // -----------------------------------------------------------------------
    // Claim contract
    // -----------------------------------------------------------------------

    #[tokio::test(flavor = "multi_thread")]
    async fn claim_filters_to_the_kinds_this_runner_serves() {
        let (base, rec) = spawn_fake_jobs_web(vec![]).await;
        let p = poller(true, Some("test.jwt"), ok_synth()).await;
        p.poll_once(&reqwest::Client::new(), &base).await;

        let g = rec.lock().await;
        assert_eq!(g.claim_bodies.len(), 1);
        assert_eq!(g.claim_bodies[0]["limit"], CLAIM_LIMIT);
        assert_eq!(
            g.claim_bodies[0]["kinds"],
            json!(["synthesis", "embedding"]),
            "the claim must name the kinds we can serve, so the server never \
             hands us work we'd only have to fail"
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn empty_claim_is_idle() {
        let (base, rec) = spawn_fake_jobs_web(vec![]).await;
        let p = poller(true, Some("test.jwt"), Arc::new(|_| SynthOutcome::Disabled)).await;
        let outcome = p.poll_once(&reqwest::Client::new(), &base).await.outcome;
        assert_eq!(outcome, PollOutcome::Idle);
        assert!(rec.lock().await.result_calls.is_empty());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn claim_transport_error_is_retry() {
        let p = poller(true, Some("test.jwt"), Arc::new(|_| SynthOutcome::Disabled)).await;
        // Unroutable — connection refused.
        let client = reqwest::Client::builder()
            .timeout(Duration::from_secs(2))
            .build()
            .unwrap();
        let outcome = p.poll_once(&client, "http://127.0.0.1:1").await.outcome;
        assert!(matches!(outcome, PollOutcome::Retry(_)), "got {outcome:?}");
    }

    // -----------------------------------------------------------------------
    // kind = "synthesis"
    // -----------------------------------------------------------------------

    /// Synthesis now posts the text AND its vector — that pair is what lets
    /// the backend drop its own embed call.
    #[tokio::test(flavor = "multi_thread")]
    async fn synthesis_job_posts_text_and_its_embedding() {
        let (base, rec) = spawn_fake_jobs_web(vec![synth_job("j1", &["ep one", "ep two"])]).await;
        let p = poller(true, Some("test.jwt"), ok_synth()).await;
        let outcome = p.poll_once(&reqwest::Client::new(), &base).await.outcome;
        assert_eq!(outcome, PollOutcome::Processed(1));

        let g = rec.lock().await;
        assert_eq!(g.claim_calls, 2, "claims again until the queue is empty");
        assert_eq!(g.result_calls.len(), 1);
        assert_eq!(g.result_calls[0].0, "j1");
        let result = &g.result_calls[0].1["result"];
        assert_eq!(result["result_text"], "synth:ep one|ep two");
        assert_eq!(
            result["embedding"].as_array().map(Vec::len),
            Some(384),
            "the synthesized text must ship WITH its vector"
        );
        assert_eq!(result["embedding_model"], EMBEDDING_MODEL_TAG);
        assert!(
            g.result_calls[0].1.get("failure").is_none(),
            "success path must not send a failure"
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn synthesis_failure_posts_failure() {
        let (base, rec) = spawn_fake_jobs_web(vec![synth_job("j1", &["a"])]).await;
        let p = poller(
            true,
            Some("test.jwt"),
            Arc::new(|_| SynthOutcome::Failed("boom".to_string())),
        )
        .await;
        let outcome = p.poll_once(&reqwest::Client::new(), &base).await.outcome;
        assert_eq!(outcome, PollOutcome::Processed(1));

        let g = rec.lock().await;
        assert_eq!(g.result_calls.len(), 1);
        assert_eq!(g.result_calls[0].1["failure"], "boom");
        assert!(g.result_calls[0].1.get("result").is_none());
    }

    // -----------------------------------------------------------------------
    // kind = "embedding"
    // -----------------------------------------------------------------------

    /// One vector per `input_texts` entry, SAME ORDER — the backend zips them
    /// back onto `target_ids` positionally, so an order bug silently attaches
    /// every vector to the wrong memory. The fake embedder returns index-keyed
    /// vectors so that bug cannot pass.
    #[tokio::test(flavor = "multi_thread")]
    async fn embedding_job_posts_one_vector_per_input_in_order() {
        let (base, rec) =
            spawn_fake_jobs_web(vec![embed_job("e1", &["first", "second", "third"])]).await;
        let p = poller(true, Some("test.jwt"), ok_synth()).await;
        let outcome = p.poll_once(&reqwest::Client::new(), &base).await.outcome;
        assert_eq!(outcome, PollOutcome::Processed(1));

        let g = rec.lock().await;
        assert_eq!(g.result_calls.len(), 1);
        assert_eq!(g.result_calls[0].0, "e1");
        let result = &g.result_calls[0].1["result"];
        let embeddings = result["embeddings"].as_array().expect("embeddings array");
        assert_eq!(embeddings.len(), 3, "one vector per input text");
        for (i, e) in embeddings.iter().enumerate() {
            let v = e.as_array().unwrap();
            assert_eq!(v.len(), 384, "MiniLM-L6-v2 is 384-dimensional");
            assert_eq!(
                v[0].as_f64().unwrap(),
                i as f64,
                "vector {i} is out of order — the backend zips these onto \
                 target_ids positionally"
            );
        }
        assert_eq!(result["embedding_model"], EMBEDDING_MODEL_TAG);
        assert!(
            result.get("result_text").is_none(),
            "an embedding job has no text result"
        );
    }

    /// The embedding arm must not touch the LLM at all: a synthesizer that
    /// would panic if called proves the dispatch never routes there.
    #[tokio::test(flavor = "multi_thread")]
    async fn embedding_job_never_calls_the_llm() {
        let (base, rec) = spawn_fake_jobs_web(vec![embed_job("e1", &["a"])]).await;
        let never: Synthesizer =
            Arc::new(|_| panic!("the embedding arm must never invoke the synthesizer"));
        let p = poller(true, Some("test.jwt"), never).await;
        assert_eq!(
            p.poll_once(&reqwest::Client::new(), &base).await.outcome,
            PollOutcome::Processed(1)
        );
        assert!(rec.lock().await.result_calls[0].1["result"]["embeddings"].is_array());
    }

    /// An embedding job with no inputs is a BAD JOB (not a runner outage), so
    /// it gets a failure — leaving it un-resulted would have the reaper hand
    /// the same empty job back forever.
    #[tokio::test(flavor = "multi_thread")]
    async fn embedding_job_with_no_inputs_posts_failure() {
        let (base, rec) = spawn_fake_jobs_web(vec![embed_job("e1", &[])]).await;
        let p = poller(true, Some("test.jwt"), ok_synth()).await;
        assert_eq!(
            p.poll_once(&reqwest::Client::new(), &base).await.outcome,
            PollOutcome::Processed(1)
        );
        let g = rec.lock().await;
        assert!(g.result_calls[0].1["failure"]
            .as_str()
            .unwrap()
            .contains("no input texts"));
    }

    // -----------------------------------------------------------------------
    // "This runner can't do the work right now" — the shared branch
    // -----------------------------------------------------------------------

    #[tokio::test(flavor = "multi_thread")]
    async fn no_llm_credentials_leaves_jobs_unresulted() {
        let (base, rec) = spawn_fake_jobs_web(vec![synth_job("j1", &["a"])]).await;
        let p = poller(true, Some("test.jwt"), Arc::new(|_| SynthOutcome::Disabled)).await;
        let outcome = p.poll_once(&reqwest::Client::new(), &base).await.outcome;
        assert_eq!(outcome, PollOutcome::Disabled(DISABLED_NO_LLM));

        let g = rec.lock().await;
        assert_eq!(
            g.claim_bodies[0]["kinds"],
            json!(["synthesis", "embedding"])
        );
        assert_eq!(
            g.claim_bodies[1]["kinds"],
            json!(["embedding"]),
            "no more synthesis is claimed this tick"
        );
        assert!(
            g.result_calls.is_empty(),
            "warm provider disabled ⇒ no result/failure POST; job left for the reaper"
        );
    }

    /// A local embedder that is down is "this runner can't do the work right
    /// now", NOT a bad job: it takes the same branch as missing LLM
    /// credentials. Posting a `failure` here would burn the job's `attempt`
    /// and eventually wedge a perfectly good job. The preflight finds the outage
    /// first, so the job is not even claimed.
    #[tokio::test(flavor = "multi_thread")]
    async fn embedder_down_claims_no_embedding_job() {
        let (base, rec) = spawn_fake_jobs_web(vec![embed_job("e1", &["a", "b"])]).await;
        let p = poller_with_embed_url(true, Some("test.jwt"), ok_synth(), EMBEDDER_DOWN_URL);
        let outcome = p.poll_once(&reqwest::Client::new(), &base).await.outcome;
        assert_eq!(outcome, PollOutcome::Disabled(DISABLED_NO_EMBEDDER));

        let g = rec.lock().await;
        assert_eq!(g.claim_calls, 0, "a claim takes a lease; take none");
        assert!(
            g.result_calls.is_empty(),
            "embedder down ⇒ NO failure POST (that would burn `attempt`)"
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn embedder_down_claims_no_synthesis_job_either() {
        let (base, rec) = spawn_fake_jobs_web(vec![synth_job("j1", &["a"])]).await;
        let p = poller_with_embed_url(true, Some("test.jwt"), ok_synth(), EMBEDDER_DOWN_URL);
        let outcome = p.poll_once(&reqwest::Client::new(), &base).await.outcome;
        assert_eq!(outcome, PollOutcome::Disabled(DISABLED_NO_EMBEDDER));
        assert_eq!(
            rec.lock().await.claim_calls,
            0,
            "a synthesized text needs a vector too"
        );
    }

    /// A fake embedding service that is UP and answering with vectors of
    /// `dims` width, on both endpoints (`compute_batch_embeddings`
    /// derives the batch URL from the single one).
    async fn spawn_embedder_of_width(dims: usize) -> String {
        let app: Router = Router::new()
            .route(
                "/api/embeddings/compute-text",
                post(move || async move { Json(json!({ "embedding": vec![0.1f32; dims] })) }),
            )
            .route(
                "/api/embeddings/compute-batch",
                post(move |Json(body): Json<JsonValue>| async move {
                    let n = body
                        .get("texts")
                        .and_then(|t| t.as_array())
                        .map(|a| a.len())
                        .unwrap_or(0);
                    Json(json!({ "embeddings": vec![vec![0.1f32; dims]; n] }))
                }),
            );
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        format!("http://{addr}/api/embeddings/compute-text")
    }

    /// An embedder that ANSWERS but in the wrong space is the embedder not
    /// working. Posting its vectors would tag a foreign space as
    /// `EMBEDDING_MODEL_TAG` and earn a backend 422 that `post_result`
    /// swallows — claim → embed → 422 → reap, forever. The preflight catches it,
    /// under its own reason.
    #[tokio::test(flavor = "multi_thread")]
    async fn an_off_spec_embedder_claims_no_embedding_job() {
        let (base, rec) = spawn_fake_jobs_web(vec![embed_job("e1", &["a", "b"])]).await;
        let url = spawn_embedder_of_width(crate::database::embeddings::EMBEDDING_DIM / 2).await;
        let p = poller_with_embed_url(true, Some("test.jwt"), ok_synth(), &url);

        assert_eq!(
            p.poll_once(&reqwest::Client::new(), &base).await.outcome,
            PollOutcome::Disabled(DISABLED_EMBEDDER_OFF_SPEC),
            "an up-but-wrong embedder must be named as such, NOT as an outage — \
             the operator action differs"
        );
        assert_eq!(
            rec.lock().await.claim_calls,
            0,
            "an off-spec vector must never be POSTed, so there is nothing to claim for"
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn an_off_spec_embedder_claims_no_synthesis_job() {
        let (base, rec) = spawn_fake_jobs_web(vec![synth_job("j1", &["a"])]).await;
        let url = spawn_embedder_of_width(7).await;
        let p = poller_with_embed_url(true, Some("test.jwt"), ok_synth(), &url);

        assert_eq!(
            p.poll_once(&reqwest::Client::new(), &base).await.outcome,
            PollOutcome::Disabled(DISABLED_EMBEDDER_OFF_SPEC)
        );
        assert_eq!(rec.lock().await.claim_calls, 0);
    }

    /// The positive control for both tests above: a right-width embedder
    /// posts its result as usual, so the guard is proven to reject the wrong
    /// width rather than everything.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_right_width_embedder_still_posts_its_result() {
        let (base, rec) = spawn_fake_jobs_web(vec![embed_job("e1", &["a"])]).await;
        let url = spawn_embedder_of_width(crate::database::embeddings::EMBEDDING_DIM).await;
        let p = poller_with_embed_url(true, Some("test.jwt"), ok_synth(), &url);

        assert_eq!(
            p.poll_once(&reqwest::Client::new(), &base).await.outcome,
            PollOutcome::Processed(1)
        );
        let g = rec.lock().await;
        let (_, body) = g.result_calls.first().expect("the result must be posted");
        assert_eq!(body["result"]["embedding_model"], EMBEDDING_MODEL_TAG);
        assert_eq!(
            body["result"]["embeddings"][0].as_array().unwrap().len(),
            crate::database::embeddings::EMBEDDING_DIM
        );
    }

    // -----------------------------------------------------------------------
    // Kind parsing
    // -----------------------------------------------------------------------

    #[test]
    fn job_kind_parses_known_kinds_and_tolerates_new_ones() {
        let parse = |k: &str| -> JobKind {
            serde_json::from_value(json!({
                "job_id": "j", "kind": k, "input_texts": [], "target_ids": []
            }))
            .map(|j: ClaimedJob| j.kind)
            .unwrap()
        };
        assert_eq!(parse("synthesis"), JobKind::Synthesis);
        assert_eq!(parse("embedding"), JobKind::Embedding);
        // A kind from a newer server must not fail deserialization — that
        // would strand the WHOLE claim batch as a parse Retry.
        assert_eq!(parse("reranking"), JobKind::Unknown);
    }

    /// An unservable kind is failed, not left for the reaper: we asked for the
    /// kinds we serve, so getting another back is a server contract break, and
    /// the reaper would only hand it straight back.
    #[tokio::test(flavor = "multi_thread")]
    async fn unknown_kind_posts_failure() {
        let (base, rec) = spawn_fake_jobs_web(vec![json!({
            "job_id": "x1", "kind": "reranking", "input_texts": ["a"], "target_ids": []
        })])
        .await;
        let p = poller(true, Some("test.jwt"), ok_synth()).await;
        assert_eq!(
            p.poll_once(&reqwest::Client::new(), &base).await.outcome,
            PollOutcome::Processed(1)
        );
        let g = rec.lock().await;
        assert!(g.result_calls[0].1["failure"]
            .as_str()
            .unwrap()
            .contains("kind"));
    }

    #[test]
    fn user_message_includes_each_episode() {
        let msg = build_synthesis_user_message(&["alpha".to_string(), "beta".to_string()]);
        assert!(msg.contains("Episode 1:"));
        assert!(msg.contains("alpha"));
        assert!(msg.contains("Episode 2:"));
        assert!(msg.contains("beta"));
        assert!(msg.trim_end().ends_with("Mental model:"));
    }

    /// A claim takes a lease, so a machine that cannot embed takes none. Says it
    /// through [`MemoryJobPoller::poll_once`] and the requests alone, so it also
    /// runs against a poller that has no preflight.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_machine_that_cannot_embed_claims_nothing() {
        let (base, rec) = spawn_fake_jobs_web(vec![embed_job("e1", &["a"])]).await;
        let p = poller_with_embed_url(true, Some("test.jwt"), ok_synth(), EMBEDDER_DOWN_URL);
        p.poll_once(&reqwest::Client::new(), &base).await;
        assert_eq!(rec.lock().await.claim_calls, 0);
    }

    /// One tick serves every bound tenant (plan
    /// `2026-12-25-devops-the-runner-embeds-memories-for-its-default-tenant-only`).
    mod bound_tenants {
        use super::*;

        const TENANT_A: Uuid = Uuid::from_u128(0xa);
        const TENANT_B: Uuid = Uuid::from_u128(0xb);
        const TENANT_C: Uuid = Uuid::from_u128(0xc);

        fn jwt(tenant: &Uuid) -> String {
            format!("jwt-{tenant}")
        }

        /// A jobs backend that, like the real one, answers each bearer with its own
        /// tenant's jobs.
        #[derive(Default)]
        struct TenantWeb {
            /// Batches still to hand out, by bearer.
            batches: std::collections::HashMap<String, std::collections::VecDeque<Vec<JsonValue>>>,
            /// Bearers whose claims fail with a 503.
            broken: HashSet<String>,
            /// (bearer, kinds) of each claim.
            claims: Vec<(String, JsonValue)>,
            /// (bearer, job_id, body) of each result.
            results: Vec<(String, String, JsonValue)>,
        }

        impl TenantWeb {
            fn queue(mut self, tenant: &Uuid, batches: Vec<Vec<JsonValue>>) -> Self {
                self.batches.insert(jwt(tenant), batches.into());
                self
            }

            fn claimed_by(&self, tenant: &Uuid) -> usize {
                let bearer = jwt(tenant);
                self.claims.iter().filter(|(b, _)| *b == bearer).count()
            }

            /// (bearer, job_id) of each result, in the order they arrived.
            fn posted(&self) -> Vec<(String, &str)> {
                self.results
                    .iter()
                    .map(|(b, id, _)| (b.clone(), id.as_str()))
                    .collect()
            }
        }

        fn bearer_of(headers: &axum::http::HeaderMap) -> String {
            headers["authorization"]
                .to_str()
                .unwrap()
                .trim_start_matches("Bearer ")
                .to_string()
        }

        async fn spawn_tenant_web(web: TenantWeb) -> (String, Arc<TokMutex<TenantWeb>>) {
            type Web = AxumState<Arc<TokMutex<TenantWeb>>>;
            let state = Arc::new(TokMutex::new(web));
            let app: Router = Router::new()
                .route(
                    "/api/v1/memory/jobs/claim",
                    post(
                        |AxumState(web): Web,
                         headers: axum::http::HeaderMap,
                         Json(body): Json<JsonValue>| async move {
                            let bearer = bearer_of(&headers);
                            let mut web = web.lock().await;
                            web.claims.push((bearer.clone(), body["kinds"].clone()));
                            if web.broken.contains(&bearer) {
                                return Err(axum::http::StatusCode::SERVICE_UNAVAILABLE);
                            }
                            let jobs = web
                                .batches
                                .get_mut(&bearer)
                                .and_then(|b| b.pop_front())
                                .unwrap_or_default();
                            Ok(Json(json!({ "jobs": jobs })))
                        },
                    ),
                )
                .route(
                    "/api/v1/memory/jobs/{job_id}/result",
                    post(
                        |AxumState(web): Web,
                         Path(job_id): Path<String>,
                         headers: axum::http::HeaderMap,
                         Json(body): Json<JsonValue>| async move {
                            let bearer = bearer_of(&headers);
                            web.lock().await.results.push((bearer, job_id, body));
                            Json(json!({ "status": "applied" }))
                        },
                    ),
                )
                .with_state(state.clone());
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            tokio::spawn(async move {
                let _ = axum::serve(listener, app).await;
            });
            (format!("http://{addr}"), state)
        }

        /// A poller bound to `tenants`, every gate open and every credential held.
        async fn bound_poller(tenants: &[Uuid], synth: Synthesizer) -> MemoryJobPoller {
            let tenants = tenants.to_vec();
            MemoryJobPoller::for_tenants(
                Arc::new(move || tenants.clone()),
                Arc::new(|_| TranscriptGate::Open),
                Arc::new(|tenant| Some(jwt(tenant.expect("a bound tenant is always named")))),
                synth,
            )
            .with_embedder(EmbeddingClient::with_url(&spawn_fake_embedder().await))
        }

        fn outcome_of(report: &TickReport, tenant: Uuid) -> &PollOutcome {
            &report
                .tenants
                .iter()
                .find(|t| t.tenant == Some(tenant))
                .expect("the report names every bound tenant")
                .outcome
        }

        #[tokio::test(flavor = "multi_thread")]
        async fn every_bound_tenant_is_served_with_its_own_credential() {
            let (base, web) = spawn_tenant_web(
                TenantWeb::default()
                    .queue(&TENANT_A, vec![vec![embed_job("a1", &["x"])]])
                    .queue(&TENANT_B, vec![vec![embed_job("b1", &["y"])]]),
            )
            .await;
            let p = bound_poller(&[TENANT_A, TENANT_B], ok_synth()).await;
            let report = p.poll_once(&reqwest::Client::new(), &base).await;

            assert_eq!(report.outcome, PollOutcome::Processed(2));
            assert_eq!(
                web.lock().await.posted(),
                [(jwt(&TENANT_A), "a1"), (jwt(&TENANT_B), "b1")],
                "each result goes back under the credential that claimed it"
            );
        }

        /// A slot miss skips that tenant. It must not be claimed for with anyone
        /// else's credential, and the others go on.
        #[tokio::test(flavor = "multi_thread")]
        async fn a_tenant_without_a_credential_is_skipped_and_said_so() {
            let (base, web) = spawn_tenant_web(
                TenantWeb::default()
                    .queue(&TENANT_A, vec![vec![embed_job("a1", &["x"])]])
                    .queue(&TENANT_B, vec![vec![embed_job("b1", &["y"])]]),
            )
            .await;
            let mut p = bound_poller(&[TENANT_B, TENANT_A], ok_synth()).await;
            p.bearer = Arc::new(|tenant| tenant.filter(|t| **t != TENANT_B).map(jwt));
            // What production answers for a tenant whose switch coord could not be
            // asked about.
            p.gate = Arc::new(|tenant| {
                if tenant == Some(TENANT_B) {
                    TranscriptGate::TenantSwitchOff
                } else {
                    TranscriptGate::Open
                }
            });
            let report = p.poll_once(&reqwest::Client::new(), &base).await;

            assert_eq!(
                *outcome_of(&report, TENANT_B),
                PollOutcome::NoAuth,
                "the missing credential is the cause to name, not the unread switch"
            );
            assert_eq!(*outcome_of(&report, TENANT_A), PollOutcome::Processed(1));
            let web = web.lock().await;
            assert!(web.claims.iter().all(|(b, _)| *b == jwt(&TENANT_A)));
            assert_eq!(web.posted(), [(jwt(&TENANT_A), "a1")]);
        }

        #[tokio::test(flavor = "multi_thread")]
        async fn a_tenant_whose_egress_switch_is_off_gets_no_request() {
            let (base, web) = spawn_tenant_web(
                TenantWeb::default()
                    .queue(&TENANT_A, vec![vec![embed_job("a1", &["x"])]])
                    .queue(&TENANT_B, vec![vec![embed_job("b1", &["y"])]]),
            )
            .await;
            let mut p = bound_poller(&[TENANT_B, TENANT_A], ok_synth()).await;
            p.gate = Arc::new(|tenant| {
                if tenant == Some(TENANT_B) {
                    TranscriptGate::TenantSwitchOff
                } else {
                    TranscriptGate::Open
                }
            });
            let report = p.poll_once(&reqwest::Client::new(), &base).await;

            assert_eq!(*outcome_of(&report, TENANT_B), PollOutcome::EgressOff);
            assert_eq!(*outcome_of(&report, TENANT_A), PollOutcome::Processed(1));
            assert_eq!(web.lock().await.claimed_by(&TENANT_B), 0);
        }

        /// Tenants take turns, one batch each, so a long backlog delays the others
        /// by a batch and not by its whole length.
        #[tokio::test(flavor = "multi_thread")]
        async fn a_long_backlog_does_not_starve_the_next_tenant() {
            let backlog = ["a1", "a2", "a3"].map(|id| vec![embed_job(id, &["x"])]);
            let (base, web) = spawn_tenant_web(
                TenantWeb::default()
                    .queue(&TENANT_A, backlog.to_vec())
                    .queue(&TENANT_B, vec![vec![embed_job("b1", &["y"])]]),
            )
            .await;
            let p = bound_poller(&[TENANT_A, TENANT_B], ok_synth()).await;
            let report = p.poll_once(&reqwest::Client::new(), &base).await;

            assert_eq!(report.outcome, PollOutcome::Processed(4));
            let web = web.lock().await;
            let order: Vec<&str> = web.posted().into_iter().map(|(_, id)| id).collect();
            assert_eq!(order, ["a1", "b1", "a2", "a3"]);
        }

        /// A device with no recorded binding keeps polling the default scope.
        #[tokio::test(flavor = "multi_thread")]
        async fn no_recorded_binding_polls_once_with_the_default_credential() {
            let (base, web) = spawn_tenant_web(TenantWeb::default()).await;
            let mut p = bound_poller(&[], ok_synth()).await;
            p.bearer = Arc::new(|tenant| tenant.is_none().then(|| "default.jwt".to_string()));
            let report = p.poll_once(&reqwest::Client::new(), &base).await;

            assert_eq!(report.outcome, PollOutcome::Idle);
            let web = web.lock().await;
            assert_eq!(web.claims.len(), 1);
            assert_eq!(web.claims[0].0, "default.jwt");
            assert_eq!(p.health.render()["tenants"], json!([]));
        }

        #[test]
        fn the_default_binding_is_polled_first() {
            assert_eq!(
                default_first(vec![TENANT_A, TENANT_B, TENANT_C], Some(TENANT_C)),
                [TENANT_C, TENANT_A, TENANT_B]
            );
            assert_eq!(
                default_first(vec![TENANT_B, TENANT_A], None),
                [TENANT_B, TENANT_A]
            );
        }

        /// The production poller reads this device's own pairing file.
        #[test]
        fn the_production_poller_serves_every_paired_tenant() {
            let ambient = crate::test_env::isolated_ambient();
            let binding = |t: Uuid| json!({ "tenant_id": t, "user_id": "u" });
            std::fs::write(
                ambient.dir().join("paired_user.json"),
                json!({
                    "user_id": "u",
                    "default_tenant_id": TENANT_B,
                    "bindings": [binding(TENANT_A), binding(TENANT_B)],
                })
                .to_string(),
            )
            .unwrap();
            assert_eq!((MemoryJobPoller::new().tenants)(), [TENANT_B, TENANT_A]);
        }

        /// `/health` has a line per bound tenant, and its top level does not call
        /// the tick idle while one of them failed.
        #[tokio::test(flavor = "multi_thread")]
        async fn health_names_every_bound_tenant_and_ranks_a_failure_first() {
            let mut web = TenantWeb::default();
            web.broken.insert(jwt(&TENANT_B));
            let (base, _web) = spawn_tenant_web(web).await;
            let mut p = bound_poller(&[TENANT_A, TENANT_B, TENANT_C], ok_synth()).await;
            p.bearer = Arc::new(|tenant| tenant.filter(|t| **t != TENANT_C).map(jwt));
            let report = p.poll_once(&reqwest::Client::new(), &base).await;

            let health = p.health.render();
            assert_eq!(health["lastOutcome"], json!("retry"));
            let tenants = health["tenants"].as_array().unwrap();
            let lines: Vec<_> = tenants
                .iter()
                .map(|t| (&t["tenant_id"], &t["lastOutcome"], &t["blockedBy"]))
                .collect();
            assert_eq!(
                lines,
                [
                    (&json!(TENANT_A), &json!("idle"), &JsonValue::Null),
                    (
                        &json!(TENANT_B),
                        &json!("retry"),
                        &json!("transient_transport")
                    ),
                    (&json!(TENANT_C), &json!("no_auth"), &json!("device_jwt")),
                ]
            );
            assert!(tenants.iter().all(|t| t["lastTickUnixMs"].is_u64()));
            assert_eq!(
                report.backoff_reason(),
                None,
                "A answered, so the loop keeps its normal interval"
            );
        }

        /// A failed claim drops that tenant for the tick; the loop backs off only
        /// when every tenant it could claim for failed.
        #[tokio::test(flavor = "multi_thread")]
        async fn the_loop_backs_off_only_when_every_claim_failed() {
            let mut web = TenantWeb::default().queue(
                &TENANT_A,
                vec![vec![embed_job("a1", &["x"])], vec![embed_job("a2", &["x"])]],
            );
            web.broken.insert(jwt(&TENANT_B));
            let (base, web) = spawn_tenant_web(web).await;
            let mut p = bound_poller(&[TENANT_A, TENANT_B, TENANT_C], ok_synth()).await;
            p.bearer = Arc::new(|tenant| tenant.filter(|t| **t != TENANT_C).map(jwt));
            let client = reqwest::Client::new();

            let report = p.poll_once(&client, &base).await;
            assert_eq!(*outcome_of(&report, TENANT_A), PollOutcome::Processed(2));
            assert_eq!(web.lock().await.claimed_by(&TENANT_B), 1);
            assert_eq!(report.backoff_reason(), None);

            web.lock().await.broken.insert(jwt(&TENANT_A));
            let report = p.poll_once(&client, &base).await;
            assert!(
                report.backoff_reason().is_some(),
                "C has no credential, so A and B are every claim there was"
            );
        }

        /// Serves vectors until `works_for` single-text calls have been answered,
        /// then fails. The batch route fails from the start, which sends the client
        /// down its one-text-at-a-time fallback.
        async fn spawn_dying_embedder(works_for: usize) -> String {
            use axum::http::StatusCode;
            let left = Arc::new(std::sync::atomic::AtomicUsize::new(works_for));
            let app: Router = Router::new().route(
                "/api/embeddings/compute-text",
                post(move || {
                    let alive = left
                        .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |n| n.checked_sub(1))
                        .is_ok();
                    async move {
                        if alive {
                            Ok(Json(json!({ "embedding": vec![0.5f32; 384] })))
                        } else {
                            Err(StatusCode::INTERNAL_SERVER_ERROR)
                        }
                    }
                }),
            );
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            tokio::spawn(async move {
                let _ = axum::serve(listener, app).await;
            });
            format!("http://{addr}/api/embeddings/compute-text")
        }

        /// The preflight passed and then the embedder died: the claimed batch is
        /// left for the reaper, all of it, and nobody else's jobs are claimed.
        #[tokio::test(flavor = "multi_thread")]
        async fn an_embedder_that_dies_mid_tick_ends_it_for_every_tenant() {
            for batch in [
                vec![embed_job("a1", &["x"]), embed_job("a2", &["x"])],
                // One failure ends the tick when the embedder fails a recheck.
                vec![embed_job("a1", &["x"])],
                // The LLM answers, and then there is no vector to post with it.
                vec![synth_job("a1", &["x"]), synth_job("a2", &["x"])],
            ] {
                let (base, web) = spawn_tenant_web(
                    TenantWeb::default()
                        .queue(&TENANT_A, vec![batch])
                        .queue(&TENANT_B, vec![vec![embed_job("b1", &["y"])]]),
                )
                .await;
                let url = spawn_dying_embedder(1).await;
                let p = bound_poller(&[TENANT_A, TENANT_B], ok_synth())
                    .await
                    .with_embedder(EmbeddingClient::with_url(&url));
                let report = p.poll_once(&reqwest::Client::new(), &base).await;

                for tenant in [TENANT_A, TENANT_B] {
                    assert_eq!(
                        *outcome_of(&report, tenant),
                        PollOutcome::Disabled(DISABLED_NO_EMBEDDER)
                    );
                }
                let web = web.lock().await;
                assert_eq!(web.claimed_by(&TENANT_A), 1, "the preflight had passed");
                assert_eq!(web.claimed_by(&TENANT_B), 0);
                assert!(web.results.is_empty(), "no failure POST either");
            }
        }

        /// One text the embedder cannot handle costs that job, not the tick.
        #[tokio::test(flavor = "multi_thread")]
        async fn one_job_that_cannot_be_embedded_does_not_end_the_tick() {
            let app: Router = Router::new().route(
                "/api/embeddings/compute-text",
                post(|Json(body): Json<JsonValue>| async move {
                    if body["text"] == "poison" {
                        return Err(axum::http::StatusCode::INTERNAL_SERVER_ERROR);
                    }
                    Ok(Json(json!({ "embedding": vec![0.5f32; 384] })))
                }),
            );
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let url = format!(
                "http://{}/api/embeddings/compute-text",
                listener.local_addr().unwrap()
            );
            tokio::spawn(async move {
                let _ = axum::serve(listener, app).await;
            });
            let (base, web) = spawn_tenant_web(
                TenantWeb::default()
                    .queue(
                        &TENANT_A,
                        vec![vec![embed_job("a1", &["poison"]), embed_job("a2", &["x"])]],
                    )
                    .queue(&TENANT_B, vec![vec![embed_job("b1", &["y"])]])
                    .queue(&TENANT_C, vec![vec![embed_job("c1", &["poison"])]]),
            )
            .await;
            let p = bound_poller(&[TENANT_A, TENANT_B, TENANT_C], ok_synth())
                .await
                .with_embedder(EmbeddingClient::with_url(&url));
            let report = p.poll_once(&reqwest::Client::new(), &base).await;

            assert_eq!(*outcome_of(&report, TENANT_A), PollOutcome::Processed(1));
            assert_eq!(*outcome_of(&report, TENANT_B), PollOutcome::Processed(1));
            assert_eq!(
                *outcome_of(&report, TENANT_C),
                PollOutcome::Disabled(DISABLED_NO_EMBEDDER),
                "its only job was left behind: that is not idle"
            );
            assert_eq!(
                web.lock().await.posted(),
                [(jwt(&TENANT_A), "a2"), (jwt(&TENANT_B), "b1")]
            );
        }

        /// The short preflight text embeds and real jobs do not, as when the batch
        /// route fails on its own. Two of them end the tick, so a machine in that
        /// state does not lease every tenant's queue.
        #[tokio::test(flavor = "multi_thread")]
        async fn real_jobs_that_keep_failing_end_the_tick_though_the_preflight_works() {
            let app: Router = Router::new()
                .route(
                    "/api/embeddings/compute-text",
                    post(|| async { Json(json!({ "embedding": vec![0.5f32; 384] })) }),
                )
                .route(
                    "/api/embeddings/compute-batch",
                    post(|| async { Json(json!({ "embeddings": [], "success": false })) }),
                );
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let url = format!(
                "http://{}/api/embeddings/compute-text",
                listener.local_addr().unwrap()
            );
            tokio::spawn(async move {
                let _ = axum::serve(listener, app).await;
            });
            // The synthesis embeds through the route that works.
            let (base, web) = spawn_tenant_web(TenantWeb::default().queue(
                &TENANT_A,
                vec![
                    vec![embed_job("a1", &["x"]), synth_job("a2", &["x"])],
                    vec![embed_job("a3", &["x"])],
                    vec![embed_job("a4", &["x"])],
                ],
            ))
            .await;
            let p = bound_poller(&[TENANT_A, TENANT_B], ok_synth())
                .await
                .with_embedder(EmbeddingClient::with_url(&url));
            let report = p.poll_once(&reqwest::Client::new(), &base).await;

            assert_eq!(report.outcome, PollOutcome::Disabled(DISABLED_NO_EMBEDDER));
            let web = web.lock().await;
            assert_eq!(web.claimed_by(&TENANT_A), 2, "a4 is never leased");
            assert_eq!(web.claimed_by(&TENANT_B), 1, "between the two failures");
            assert_eq!(web.posted(), [(jwt(&TENANT_A), "a2")]);
        }

        /// A poller working through a backlog shows it, instead of the state it was
        /// in before the tick.
        #[tokio::test(flavor = "multi_thread")]
        async fn a_long_drain_is_visible_in_health_while_it_runs() {
            let (base, _web) = spawn_tenant_web(TenantWeb::default().queue(
                &TENANT_A,
                vec![vec![synth_job("a1", &["x"])], vec![synth_job("a2", &["x"])]],
            ))
            .await;
            let state: Arc<std::sync::OnceLock<Arc<PollerState>>> = Arc::default();
            let seen: Arc<Mutex<Vec<JsonValue>>> = Arc::default();
            let (state_in, seen_in) = (Arc::clone(&state), Arc::clone(&seen));
            let p = bound_poller(
                &[TENANT_A],
                Arc::new(move |texts| {
                    let health = state_in.get().unwrap().render();
                    seen_in.lock().unwrap().push(health["lastOutcome"].clone());
                    ok_synth()(texts)
                }),
            )
            .await;
            state.set(Arc::clone(&p.health)).unwrap();
            p.poll_once(&reqwest::Client::new(), &base).await;

            assert_eq!(
                *seen.lock().unwrap(),
                [JsonValue::Null, json!("processed")],
                "nothing before the first round, its work after it"
            );
        }

        /// Only synthesis needs an LLM. A tenant's synthesis job on a machine
        /// without one must not cost anyone their embeddings.
        #[tokio::test(flavor = "multi_thread")]
        async fn missing_llm_credentials_do_not_stop_embedding_for_anyone() {
            let (base, web) = spawn_tenant_web(
                TenantWeb::default()
                    .queue(
                        &TENANT_A,
                        vec![vec![synth_job("a-synth", &["x"]), embed_job("a1", &["x"])]],
                    )
                    .queue(&TENANT_B, vec![vec![embed_job("b1", &["y"])]]),
            )
            .await;
            let p = bound_poller(&[TENANT_A, TENANT_B], Arc::new(|_| SynthOutcome::Disabled)).await;
            let client = reqwest::Client::new();
            let report = p.poll_once(&client, &base).await;

            assert_eq!(
                *outcome_of(&report, TENANT_A),
                PollOutcome::Disabled(DISABLED_NO_LLM)
            );
            assert_eq!(*outcome_of(&report, TENANT_B), PollOutcome::Processed(1));
            assert_eq!(
                web.lock().await.posted(),
                [(jwt(&TENANT_A), "a1"), (jwt(&TENANT_B), "b1")]
            );
            assert!(
                web.lock().await.claims[1..]
                    .iter()
                    .all(|(_, kinds)| *kinds == json!(["embedding"])),
                "no more synthesis is claimed this tick, for any tenant"
            );

            web.lock().await.claims.clear();
            p.poll_once(&client, &base).await;
            assert_eq!(
                web.lock().await.claims[0].1,
                json!(["synthesis", "embedding"]),
                "the next tick tries both kinds again"
            );
        }
    }
}
