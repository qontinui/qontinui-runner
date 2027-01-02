//! Coord-sync loop — drains the local outbox to coord, heartbeats every
//! active session, and replays on reconnect.
//!
//! Plan: `D:/qontinui-root/qontinui-dev-notes/plans/
//! 2026-05-22-coord-native-session-coordination.md` §Phase 3 (stacked on
//! top of Phase 2's substrate, PR #240).
//!
//! ## What runs
//!
//! Two long-lived tokio tasks materialized via [`CoordSync::start_drain_task`]
//! and [`CoordSync::start_heartbeat_task`] (the registry boots both at the
//! end of `main.rs`'s `.setup()` closure):
//!
//! 1. **Drain loop** — reads undelivered rows from the [`OutboxWriter`] in seq
//!    order, dispatches each to the right coord endpoint based on
//!    `event_kind`, and ACKs them back into the outbox's drain cursor.
//!    Records for one session go out serially (seq order is part of the
//!    contract); up to [`MAX_CONCURRENT_PUSH_CHAINS`] different sessions are
//!    pushed concurrently, in the order [`super::drain_order`] gives (dispatch
//!    reports first, the rest rotating from tick to tick).
//!    Tick: 1s when there are undelivered rows, 5s when
//!    caught up. Backs off to 60s ceiling on repeated transport errors so
//!    coord-down sessions don't burn the CPU.
//!
//! 2. **Heartbeat loop** — every `QONTINUI_SESSION_HEARTBEAT_SECS`
//!    (default 15s, plan §D13), iterates the [`SessionRegistry`] and emits
//!    a heartbeat outbox row per active session — all of them in ONE batched
//!    append covered by ONE fsync. The drain loop then PATCHes coord with
//!    `{heartbeat: true}` which refreshes `last_heartbeat_at = now()` on
//!    coord-side. Stale-detection at 45s, auto-close at 180s.
//!
//!    It also HOSTS the cadence of [`crate::coord_outside_observer`] — the
//!    outside observer of coord's own liveness (plan
//!    `2026-09-12-merge-train-alerts-page-a-reader-and-act-on-nothing`
//!    Phase 3b). Every N-th tick, N chosen so the probe lands at about one a
//!    minute, it spawns a detached `coord_query_workers` read. This loop is
//!    the host because it already runs on coord's own cadence; the probe is
//!    detached so it can never delay a heartbeat, and the observer never
//!    writes into a coord it could not read.
//!
//! ## Wire mapping
//!
//! - `event_kind = "started"`  → `POST   /sessions` with the full create
//!   body (id, tenant_id, device_id, session_kind, intent).
//! - `event_kind = "heartbeat"`→ `PATCH  /sessions/:id` with
//!   `{heartbeat: true}` (coord's UpdateSessionRequest.heartbeat refreshes
//!   `last_heartbeat_at = now()`).
//! - `event_kind = "state_change"` → `PATCH  /sessions/:id` with the
//!   subset of fields the payload carries (state, repo, branch).
//! - `event_kind = "closed"`   → `PATCH  /sessions/:id` with
//!   `{state: "closed"}` ([`closed_body`]). Not `DELETE`: coord mounts
//!   `DELETE /sessions/:id` on its operator-admin router, so a device JWT got
//!   401 and every close was ACK-dropped (census E2). The PATCH route is
//!   device-accepted and caller-scoped. As of the companion qontinui-coord
//!   change (plan
//!   `2026-09-23-remote-create-residuals-after-coord-registration-confirm`
//!   Phase 3), which this mapping DEPENDS on, a PATCH that moves a row INTO
//!   `closed` runs coord's `finalize_close` (claim release, scrollback flush,
//!   `closed` event) — the same finalizer the operator `DELETE` and coord's
//!   staleness watcher use. Against a coord without that change the PATCH
//!   only flips `state`/`closed_at` and the Session claim stays held until
//!   the staleness watcher reaps it.
//! - `event_kind = "claim_stolen"` → `POST   /sessions/:id/steal` with the
//!   typed reason payload (best-effort; the audit row is the substrate).
//! - `event_kind = "gate_registration"` → `POST /coord/work-units/:slug/
//!   register-gate` with the register-gate body rebuilt from the payload
//!   (the slug is a PATH segment carried in the payload). Best-effort; a
//!   404 `work_unit_not_found` triggers the lazy `work_unit_upsert`
//!   bootstrap — see [`gate_registration_outcome`].
//! - `event_kind = "finding_posted"` → `POST /coord/agent-findings` with the
//!   payload forwarded verbatim. Best-effort.
//! - `event_kind = "gate_continuation_outcome"` → `POST /coord/gates/:gate_id/
//!   continuation-consumed` with the OUTCOME-shape body
//!   ([`super::continuation_outcome_outbox`]). NOT best-effort and exempt from
//!   quarantine ([`is_quarantine_exempt_kind`]): retried until coord answers.
//! - `event_kind = "usage_totals"` → `POST /coord/sessions/{claude_code_session_id}/usage`
//!   with `{models:[…]}` ([`usage_totals_request`]) — CUMULATIVE token totals
//!   per model (plan `2026-10-09-kpi-telemetry-and-dashboards` Phase 1). The
//!   path key is the payload's Claude Code session id, not the outbox lane.
//!   Its own posture ([`is_usage_totals_kind`]): superseded rows are ACKed
//!   unsent, transient failures retry on a per-row backoff without blocking
//!   the session's chain, and a 4xx is ACK-dropped because the next row
//!   carries the same totals.
//!
//! ## Idempotency
//!
//! Coord's `coord.session_events` enforces `UNIQUE (session_id, seq)`.
//! A duplicate write (e.g. replay after partial failure) returns 200 with
//! the existing row, so this loop treats any 2xx **and** 409 as success
//! and ACKs the outbox row. The runner-side `seq` lives in the
//! [`OutboxWriter`] and is monotonic per `(machine_id, session_id)`.
//!
//! ## Disconnect tolerance
//!
//! Every HTTP failure (network, 5xx, timeout) leaves the row unacked — except
//! a `heartbeat`, which is dropped because the next one supersedes it (see
//! below). The next tick re-reads `pending()` in seq order so the catch-up
//! after a reconnect is automatic. The file is the queue.
//!
//! ## One session's failure is that session's problem
//!
//! A failing row stops ITS session's chain (seq order is per session) and
//! puts that session on its own exponential backoff; every other session keeps
//! draining. Until 2026-09-23 a single non-best-effort failure tripped a
//! batch-wide abort on every tick, so one row coord kept answering 5xx stalled
//! every session on the box indefinitely — merytshost registered nothing for
//! days behind one poisoned row. The outage bound the abort exists for is kept:
//! any failure trips it unless the session is already failing AND coord has
//! taken some other row since that session's previous failure, so a real coord
//! outage still costs at most [`MAX_CONCURRENT_PUSH_CHAINS`] requests a tick
//! (heartbeats answered with a 5xx aside). A dispatch report that coord ANSWERED
//! with a failure stops the other report lanes only: they start first, and
//! their route can fail while coord serves sessions. So a coord that answers
//! every route with an error gets at most that many reports, and as many other
//! rows. A tick in which every
//! pending session is sitting out its own backoff does not reset the loop's
//! outage backoff. A session whose head row keeps
//! failing while coord keeps taking OTHER rows is quarantined after
//! [`QUARANTINE_AFTER_SERVING_FAILURES`] such failures of that row; getting
//! past it starts a fresh count (a retried 429 never
//! counts — coord pacing this runner is not coord refusing the row). The kinds
//! that retry a 429 are `output_chunk` (any 429 whose body `error` is not
//! `warm_quota_exceeded` or `transcript_sync_disabled` — those two are standing
//! tenant answers and ACK-drop the chunk), the session LIFECYCLE kinds
//! `started` / `state_change` / `closed` / `finished` / `lifecycle_event`
//! ([`is_lifecycle_kind`]), whose loss would leave coord's row wrong for good,
//! and `session_run` (a run's start or end is the only record of that run);
//! every other kind treats a 429 as coord refusing the row and ACK-drops it:
//! its rows move to the `<outbox>.quarantine.jsonl` sidecar with a `warn!`,
//! and stop being retried. Only a row coord itself took counts as "taking" —
//! a locally ACK-dropped row (spent best-effort budget, a 4xx) does not — so
//! an outage can never quarantine anything.
//!
//! A `heartbeat` row never quarantines its session. Quarantine exists for a
//! POISONED row — one coord refuses forever — and a heartbeat cannot be one:
//! the next heartbeat supersedes it within an interval. So a heartbeat that
//! fails in transport (network, timeout, any 5xx — a gateway 502/504 says
//! nothing about the row) is ACK-dropped at the seam that still knows its kind
//! (`push_chain_until`) and never becomes the session's blocking head, so it is never
//! charged to `serving_failures`. Only a heartbeat failure with NO HTTP status
//! (connect error, timeout) trips the batch abort and counts as outage
//! evidence, so an unreachable coord stays bounded; a heartbeat answered with
//! a 5xx does not, because coord's edge answered and other sessions may be
//! served. And since a heartbeat is superseded by the next one, a pending
//! heartbeat whose session's NEXT pending row is also a heartbeat is
//! ACK-dropped before the chains are built — each run of consecutive
//! heartbeats collapses to its newest — so the backlog an outage leaves costs
//! one request per run, not one per missed interval. A heartbeat is never
//! superseded across a non-heartbeat row, so one queued before a `state_change`
//! still goes out even if that row then blocks. Before 2026-10-11 a run of
//! gateway 502/504s quarantined 12 sessions on merytshost, diverting their
//! heartbeats to the sidecar until coord's staleness watcher closed the rows.
//!
//! Nor does quarantine divert a session's heartbeats or LIFECYCLE rows once some
//! OTHER row put it there. Quarantine exists for a poisoned row, and a lifecycle
//! row is not disposable: losing a `started` leaves coord with no row, losing a
//! `finished` leaves it counting a finished session as work in flight (plan
//! `2026-10-29-session-outbox-drops-the-finish-of-a-session-coord-never-registered`
//! D3). So a quarantined session's `started` / `state_change` / `closed` /
//! `finished` rows stay in the outbox and retry at [`MAX_BACKOFF`], one request
//! a minute per quarantined session; only its other rows (progress, output
//! chunks, ...) go to the sidecar. Its heartbeats stay in the same per-session
//! chain, in seq order, so a heartbeat can never 404 ahead of its own `started`,
//! and they collapse like any other run of consecutive heartbeats. Otherwise the
//! session's coord row would lapse to `stale` and then `closed` while the
//! session is alive. When the sidecar reaches [`QUARANTINE_MAX_BYTES`] it
//! rotates to `<outbox>.quarantine.1.jsonl` (replacing any earlier generation)
//! and starts afresh rather than dropping rows; the outbox's own cap trim skips
//! lifecycle rows for the same reason (`local_store`).
//!
//! ## Conflict-on-acquire
//!
//! 409 from coord on `POST /sessions` (the row already exists for this
//! `(tenant, machine, session_id)` tuple — most often because a peer
//! stole the claim) marks the local session `PendingResolution` and
//! emits the Tauri event `agent-claim-conflict` so the existing
//! `ConflictModal` (Phase 6 will demote it to a toast) picks it up.
//! Wire payload matches the existing claim-conflict body shape so the
//! frontend doesn't need a schema update for Phase 3.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::io::Write as _;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock, Weak};
use std::time::{Duration, Instant};

use chrono::{DateTime, Utc};
use futures::stream::StreamExt;
use reqwest::StatusCode;
use serde::Serialize;
use serde_json::{json, Value as JsonValue};
use tokio::task::JoinHandle;
use uuid::Uuid;

use crate::auth::TenantScope;

use super::closeout_spool::{classify_coord_write_status, CoordWriteClass};
use super::drain_order::{
    dispatch_report_health, is_dispatch_report_kind, next_cursor, order_chains, Chain, ChainKey,
    ChainRun, DispatchReportHealth,
};
use super::local_store::{OutboxEvent, OutboxRecord, OutboxWriter};
use super::{SessionEventKind, SessionRegistry, SessionState};

// ---------------------------------------------------------------------------
// Env tunables
// ---------------------------------------------------------------------------

/// Default heartbeat cadence (plan §D13).
const DEFAULT_HEARTBEAT_SECS: u64 = 15;
/// Default stale threshold — 3 missed heartbeats.
const DEFAULT_STALE_SECS: u64 = 45;

/// Read a `u64` env var with a sane default.
fn env_u64(name: &str, default: u64) -> u64 {
    std::env::var(name)
        .ok()
        .and_then(|s| s.trim().parse::<u64>().ok())
        .unwrap_or(default)
}

// ---------------------------------------------------------------------------
// CoordSync facade
// ---------------------------------------------------------------------------

/// Coord-sync facade. Owns the outbox handle + HTTP client + tunable
/// settings. Materialized once per process at startup; cloning is cheap
/// (everything is `Arc`-wrapped).
///
/// The Phase 2 stub exposed just `outbox()` + a no-op `start_drain_task()`.
/// Phase 3 keeps that surface stable so callers don't change, and adds the
/// real drain/heartbeat loops via [`CoordSync::start_drain_task`] +
/// [`CoordSync::start_heartbeat_task`].
#[derive(Clone)]
pub struct CoordSync {
    inner: Arc<CoordSyncInner>,
}

struct CoordSyncInner {
    outbox: Arc<OutboxWriter>,
    coord_url: String,
    http: reqwest::Client,
    heartbeat: Duration,
    stale: Duration,
    /// Set the first time we successfully reach coord. Used to decide
    /// whether to log a noisy "reconnected" line on the next success.
    has_been_online: AtomicBool,
    /// Optional Tauri AppHandle for emitting conflict events. None in
    /// tests; Some in production after [`CoordSync::attach_app_handle`].
    app_handle: Mutex<Option<tauri::AppHandle>>,
    /// Weak back-pointer to the registry so the heartbeat loop can
    /// enumerate active sessions and the drain loop can flip session
    /// state on conflict. Wired by [`CoordSync::attach_registry`] after
    /// `SessionRegistry::new` returns — the `Arc<SessionRegistry>`
    /// itself owns the `CoordSync`, so a strong handle here would
    /// cycle.
    registry: Mutex<Option<Weak<SessionRegistry>>>,
    /// Invoked with the payload's `claude_session_id` and `finished_at` when coord ACKs a
    /// `finished` record — main.rs attaches `SessionLifecycleStore::
    /// mark_finish_synced` (plan
    /// `2026-09-01-session-finished-marker-and-unfinished-resume` §5.2, "Clear
    /// `finish_synced` on ACK"). Only a real `PushOutcome::Acked` counts; a
    /// permanent failure is ACK-dropped from the outbox but NOT synced.
    /// Unattached (tests, pre-wiring) → the flag is never stamped.
    finished_ack_observer: OnceLock<FinishedAckObserver>,
    /// Told `(claude_session_id, finished_at, coord row)` when the drain
    /// ACK-drops a `finished` row coord answered without its row reading
    /// `finished` (the unconfirmed bound) — so the row it was SENT to is kept
    /// on the mark, unstamped (review F3).
    finished_unconfirmed_observer: OnceLock<FinishedAckObserver>,
    /// The outside observer of coord's OWN liveness (plan
    /// `2026-09-12-merge-train-alerts-page-a-reader-and-act-on-nothing`
    /// Phase 3b). `Some` in production, `None` under
    /// [`CoordSync::new_for_test`] — so the fake-coord harness never issues a
    /// `tools/call` at the real upstream, and the observer's own predicates
    /// are tested where they live instead.
    ///
    /// Hosted HERE rather than in `health_monitor` because this loop already
    /// runs on coord's own cadence (15 s, backing off to 60 s on transport
    /// errors) while `health_monitor`'s 5 s self-probe thread is coord-blind
    /// and far too hot for a `POST /mcp` per runner.
    outside_observer: Option<Arc<crate::coord_outside_observer::CoordOutsideObserver>>,
    /// Sessions whose rows the drain loop must NOT push, because a caller is
    /// pushing that session's `started` row itself and awaiting coord's answer
    /// ([`CoordSync::confirm_started`]). Without the hold the drain could POST
    /// the same row concurrently and the loser's `409` would flip a healthy
    /// session to `PendingResolution`. Entries live only as long as a
    /// [`DrainHold`] guard.
    held: Mutex<HashSet<Uuid>>,
    /// coord's answers to harness-id re-keys (plan
    /// `2026-10-23-a-hookless-resume-in-a-runner-pane-leaves-the-session-with-no-active-coord-row`
    /// Phase 1a): the drain writes `landed` on a 2xx and `refused` on a
    /// `409 harness_session_already_bound`; the seam
    /// ([`super::coord_identity`]) reads it to restore a refused re-key. A
    /// shared read, never a callback from the drain into the registry.
    rekeys: Arc<super::coord_identity::RekeyLedger>,
    /// Whether this device can present a credential for a given tenant — the
    /// gate that decides whether a body may DECLARE its session's tenant.
    ///
    /// A field rather than a direct call so it is injectable: the production
    /// value reads the real credential store, and a test can pin it without a
    /// store on disk (plan `2026-09-03-runner-tests-read-ambient-machine-state`).
    binding_check: fn(&Uuid) -> bool,
    /// The operator touches this runner opened and has not yet closed (plan
    /// `2026-10-05-operator-touch-close-path` Phase 3), persisted beside the
    /// outbox so a restart does not orphan them. See
    /// [`crate::session::operator_touch_close`].
    open_touches: Arc<crate::session::operator_touch_close::OpenTouchStore>,
    /// [`TICK_BUDGET`], or a test's own.
    tick_budget: Duration,
}

/// Boxed `finished`-ACK callback (see `CoordSyncInner::finished_ack_observer`).
struct FinishedAckObserver(Box<dyn Fn(&str, Option<i64>, Uuid) + Send + Sync>);

impl std::fmt::Debug for CoordSync {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CoordSync")
            .field("coord_url", &self.inner.coord_url)
            .field("heartbeat", &self.inner.heartbeat)
            .field("stale", &self.inner.stale)
            .finish()
    }
}

impl CoordSync {
    /// Construct a CoordSync with all settings resolved from env. Used at
    /// app startup; tests prefer [`CoordSync::new_for_test`].
    pub fn new(outbox: Arc<OutboxWriter>) -> Self {
        let (coord_url, _coord_base_source) =
            qontinui_runner_lib::profiles::coord_base_with_source();
        let heartbeat = Duration::from_secs(env_u64(
            "QONTINUI_SESSION_HEARTBEAT_SECS",
            DEFAULT_HEARTBEAT_SECS,
        ));
        let stale = Duration::from_secs(env_u64("QONTINUI_SESSION_STALE_SECS", DEFAULT_STALE_SECS));

        let http = reqwest::Client::builder()
            // Per-request timeout — slow enough to ride out a hiccup,
            // fast enough that the drain loop doesn't stall on a hung
            // coord. 30s matches the `agent_claims` heartbeat client.
            .timeout(Duration::from_secs(30))
            // A dead route must fail the CONNECT fast rather than eat the whole
            // 30 s budget, and an idle pooled socket a NAT/proxy silently
            // dropped must be probed (keepalive) or retired (idle timeout)
            // before a push lands on it — the merytshost 2026-09-23 drain
            // failed every row with a bare "error sending request".
            .connect_timeout(Duration::from_secs(10))
            .tcp_keepalive(Duration::from_secs(30))
            .pool_idle_timeout(Duration::from_secs(60))
            .build()
            .unwrap_or_else(|e| {
                tracing::warn!(error = %e, "coord_sync: reqwest client build failed; using default");
                reqwest::Client::new()
            });

        let open_touches = Arc::new(
            crate::session::operator_touch_close::OpenTouchStore::open_beside(outbox.path()),
        );
        Self {
            inner: Arc::new(CoordSyncInner {
                outbox,
                coord_url,
                http,
                heartbeat,
                stale,
                has_been_online: AtomicBool::new(false),
                app_handle: Mutex::new(None),
                registry: Mutex::new(None),
                finished_ack_observer: OnceLock::new(),
                finished_unconfirmed_observer: OnceLock::new(),
                outside_observer: Some(Arc::new(
                    crate::coord_outside_observer::CoordOutsideObserver::new(),
                )),
                held: Mutex::new(HashSet::new()),
                rekeys: Arc::default(),
                // Cached: this is asked once per outbox RECORD.
                binding_check: crate::auth::device_holds_usable_binding_cached,
                open_touches,
                tick_budget: TICK_BUDGET,
            }),
        }
    }

    /// Test-only constructor. Pins the coord URL, runs heartbeats on the
    /// millisecond cadence the tests need without polluting global env vars,
    /// and answers the binding gate with "this device can present every
    /// tenant" — the right DEFAULT for a suite that asserts on tenant PLUMBING
    /// (which id reaches which body/slot), not on the gate. A test box has no
    /// credential store, so the real predicate would answer `false` for every
    /// synthetic id. Use [`CoordSync::new_for_test_with_binding_check`] to
    /// drive the gate.
    #[cfg(test)]
    pub fn new_for_test(
        outbox: Arc<OutboxWriter>,
        coord_url: String,
        heartbeat: Duration,
        stale: Duration,
    ) -> Self {
        Self::new_for_test_with_binding_check(outbox, coord_url, heartbeat, stale, |_| true)
    }

    /// [`CoordSync::new_for_test`] with the binding gate pinned explicitly —
    /// for the tests that are ABOUT the gate.
    #[cfg(test)]
    pub fn new_for_test_with_binding_check(
        outbox: Arc<OutboxWriter>,
        coord_url: String,
        heartbeat: Duration,
        stale: Duration,
        binding_check: fn(&Uuid) -> bool,
    ) -> Self {
        // Built by [`CoordSync::new`], so this names only the fields a test pins.
        let mut coord = Self::new(outbox);
        let inner = Arc::get_mut(&mut coord.inner).expect("a new CoordSync has one owner");
        inner.coord_url = coord_url;
        inner.http = reqwest::Client::builder()
            .timeout(Duration::from_secs(5))
            .build()
            .unwrap();
        inner.heartbeat = heartbeat;
        inner.stale = stale;
        // Inert by construction under test: the heartbeat harness drives this
        // loop on a millisecond cadence against a fake coord that serves no
        // `/mcp`, and an observer here would probe the REAL upstream from a
        // unit test.
        inner.outside_observer = None;
        inner.binding_check = binding_check;
        coord
    }

    /// coord's answers to harness-id re-keys — see `CoordSyncInner::rekeys`.
    pub fn rekeys(&self) -> &super::coord_identity::RekeyLedger {
        &self.inner.rekeys
    }

    /// Test-only: run ONE drain tick against the configured coord, exactly as
    /// the drain loop would, and return once it has finished.
    #[cfg(test)]
    pub(crate) async fn drain_once_for_test(&self) {
        let mut state = DrainState::default();
        let _ = drain_tick(&self.inner, &mut state).await;
    }

    /// Borrow the local outbox. Phase 2 surface — unchanged.
    pub fn outbox(&self) -> &OutboxWriter {
        &self.inner.outbox
    }

    /// The persisted set of operator touches this runner opened and has not
    /// closed (plan `2026-10-05-operator-touch-close-path` Phase 3).
    pub fn open_touches(&self) -> Arc<crate::session::operator_touch_close::OpenTouchStore> {
        self.inner.open_touches.clone()
    }

    /// Coord URL the loops POST/PATCH/DELETE against. Surfaced for tests
    /// and reused by the Phase 7 handoff trigger + receiver so they hit
    /// the same coord this runner already syncs to.
    pub fn coord_url(&self) -> &str {
        &self.inner.coord_url
    }

    /// The shared reqwest client (connection-pooled, 30s timeout). The
    /// Phase 7 handoff trigger + receiver reuse it rather than minting a
    /// fresh client per call.
    pub fn http_client(&self) -> reqwest::Client {
        self.inner.http.clone()
    }

    /// The tenant scope that owns `session_id`, for per-session credential
    /// selection by callers outside this module.
    ///
    /// Only for callers that KNOW the registry already holds the session —
    /// `SessionRegistry::attach_output_pipe`, which runs after the record is
    /// inserted. Callers on a pre-insert path must pass the intent's tenant
    /// down instead (see [`CoordSync::probe_resume`]); this returns
    /// [`TenantScope::Unresolved`] there, which is honest but degrades on a
    /// multi-bound device rather than resolving to the tenant the caller could
    /// have supplied.
    pub fn session_tenant(&self, session_id: Uuid) -> TenantScope {
        session_tenant_by_id(&self.inner, session_id)
    }

    /// Heartbeat interval. Surfaced for tests + tracing.
    #[allow(dead_code)]
    pub fn heartbeat_interval(&self) -> Duration {
        self.inner.heartbeat
    }

    /// Stale threshold (3 missed heartbeats).
    #[allow(dead_code)]
    pub fn stale_threshold(&self) -> Duration {
        self.inner.stale
    }

    /// Attach the Tauri AppHandle so the drain loop can emit
    /// `agent-claim-conflict` events. Called from `main.rs::setup` after
    /// the AppHandle is available.
    pub fn attach_app_handle(&self, handle: tauri::AppHandle) {
        let mut slot = self
            .inner
            .app_handle
            .lock()
            .expect("coord_sync app_handle slot poisoned");
        *slot = Some(handle);
    }

    /// Attach a weak back-pointer to the registry. Called from
    /// `SessionRegistry::new` after the Arc is built. Must run before
    /// either loop starts — neither loop guards against `None` so the
    /// heartbeat enumeration / conflict state-flip happens with full
    /// fidelity once the registry is wired.
    pub fn attach_registry(&self, registry: &Arc<SessionRegistry>) {
        let mut slot = self
            .inner
            .registry
            .lock()
            .expect("coord_sync registry slot poisoned");
        *slot = Some(Arc::downgrade(registry));
    }

    /// Attach the `finished`-ACK observer (once, at startup) — invoked with the
    /// `claude_session_id` from a `finished` record's payload each time coord
    /// ACKs one. See `CoordSyncInner::finished_ack_observer`.
    pub fn attach_finished_ack_observer(
        &self,
        f: impl Fn(&str, Option<i64>) + Send + Sync + 'static,
    ) {
        self.attach_finished_ack_observer_on(move |csid, at, _row| f(csid, at));
    }

    /// Attach the observer told about a `finished` row the drain ACK-drops
    /// UNSTAMPED after the unconfirmed bound: `(claude_session_id,
    /// finished_at, the coord row it was sent to)`. It records the sent row on
    /// the mark without stamping it (review F3).
    pub fn attach_finished_unconfirmed_observer(
        &self,
        f: impl Fn(&str, Option<i64>, Uuid) + Send + Sync + 'static,
    ) {
        if self
            .inner
            .finished_unconfirmed_observer
            .set(FinishedAckObserver(Box::new(f)))
            .is_err()
        {
            tracing::warn!("coord_sync: finished-unconfirmed observer already attached — ignoring");
        }
    }

    /// [`Self::attach_finished_ack_observer`], also handing the observer the
    /// coord row (`coord.sessions.id`) whose answer read `finished`, so the
    /// stamp can record it durably (plan
    /// `2026-11-05-finish-synced-is-stamped-on-a-2xx-that-did-not-move-session-status`,
    /// F2).
    pub fn attach_finished_ack_observer_on(
        &self,
        f: impl Fn(&str, Option<i64>, Uuid) + Send + Sync + 'static,
    ) {
        if self
            .inner
            .finished_ack_observer
            .set(FinishedAckObserver(Box::new(f)))
            .is_err()
        {
            tracing::warn!("coord_sync: finished-ACK observer already attached — ignoring");
        }
    }

    /// Start the drain task. Returns the [`JoinHandle`] so `main.rs` can
    /// keep it alive for the lifetime of the process.
    pub fn start_drain_task(&self) -> JoinHandle<()> {
        let inner = Arc::clone(&self.inner);
        tokio::spawn(run_drain_loop(inner))
    }

    /// Start the heartbeat task. Returns the [`JoinHandle`] so `main.rs`
    /// can keep it alive.
    pub fn start_heartbeat_task(&self) -> JoinHandle<()> {
        let inner = Arc::clone(&self.inner);
        tokio::spawn(run_heartbeat_loop(inner))
    }

    /// Keep the drain loop off `session_id`'s rows until the returned guard
    /// drops. Take it BEFORE the session's `started` row is written, so no
    /// drain tick can ever see that row un-held.
    pub fn hold_drain(&self, session_id: Uuid) -> DrainHold {
        self.inner
            .held
            .lock()
            .expect("coord_sync held-set poisoned")
            .insert(session_id);
        DrainHold {
            inner: Arc::clone(&self.inner),
            session_id,
        }
    }

    /// Push ONE session's `started` row to coord now and wait — at most
    /// `timeout` — for coord's answer, instead of leaving it to the drain loop.
    ///
    /// For a caller that is about to hand the session id to someone who will
    /// immediately ask coord about it (a remote create's source mints an attach
    /// grant BY session id). Reporting an id coord has never heard of is what
    /// made every such attach `404` while the row sat in a stalled outbox.
    ///
    /// `Ok(())` only on a coord 2xx, and the row is then ACKed in the outbox so
    /// the drain never re-POSTs it (a re-POST could answer `409` and flip the
    /// session to `PendingResolution`). Every other answer is an `Err` carrying
    /// the typed kind and, where coord answered at all, its status. The row is
    /// left in the outbox on `Err`; what to do with it is the caller's call.
    ///
    /// The caller must hold a [`DrainHold`] for the session for the duration.
    pub async fn confirm_started(
        &self,
        rec: &OutboxRecord,
        timeout: Duration,
    ) -> Result<(), CoordRegistrationFailure> {
        let failure = match tokio::time::timeout(timeout, push_record(&self.inner, rec)).await {
            // Only a `started` row comes here, so an `operator_input` answer
            // cannot; it would leave the queue as any accepted row does.
            Ok(PushOutcome::Acked | PushOutcome::AckedOperatorInput(_)) => {
                if let Err(e) = self.inner.outbox.ack(&[(rec.session_id, rec.seq)]) {
                    // Coord HAS the row, so the confirmation stands; the drain
                    // will replay it once the hold drops.
                    tracing::warn!(
                        session = %rec.session_id,
                        seq = rec.seq,
                        error = %e,
                        "coord_sync: started row confirmed by coord but the local ACK failed — \
                         the drain will replay it"
                    );
                }
                note_outbox_ack();
                return Ok(());
            }
            Ok(PushOutcome::Conflict { .. }) => CoordRegistrationFailure {
                kind: "conflict",
                status: Some(409),
                detail: "coord answered 409 to POST /sessions — a row with this id already \
                         exists and is not confirmed as this device's"
                    .to_string(),
            },
            Ok(PushOutcome::Transport(msg)) => {
                let (kind, status) = classify_push_failure(&msg, false);
                CoordRegistrationFailure {
                    kind,
                    status,
                    detail: snippet(&msg),
                }
            }
            Ok(PushOutcome::PermanentFailure(msg)) => {
                let (kind, status) = classify_push_failure(&msg, true);
                CoordRegistrationFailure {
                    kind,
                    status,
                    detail: snippet(&msg),
                }
            }
            // A `started` row is never a re-key, so coord cannot answer this
            // here; mapped for exhaustiveness as the conflict it would be.
            Ok(PushOutcome::Refused(msg)) => CoordRegistrationFailure {
                kind: "conflict",
                status: Some(409),
                detail: snippet(&msg),
            },
            Err(_elapsed) => CoordRegistrationFailure {
                kind: "timeout",
                status: None,
                detail: format!(
                    "coord did not answer POST /sessions within {:.1}s",
                    timeout.as_secs_f32()
                ),
            },
        };
        note_outbox_failure(failure.kind, failure.status);
        Err(failure)
    }

    /// R2 (session-lifecycle-cleanup) — probe coord to decide whether a
    /// persisted session id can be RESUMED (PATCH) or must be re-registered
    /// fresh (POST). Issues `PATCH /sessions/:id` with
    /// `{state:"active", heartbeat:true}` — the same body the drain loop's
    /// `state_change` push sends, so a successful probe also re-activates +
    /// heartbeats the row (the resume is effectively done coord-side on a
    /// 2xx). Coord already supports `state` + `heartbeat` on
    /// `UpdateSessionRequest`, so **no coord-side change is required**.
    ///
    /// Maps the response to a coarse [`ResumeProbe`]:
    /// - 2xx → [`ResumeProbe::Found`] (row exists, now re-activated), carrying
    ///   the `tenant_id` of coord's answer — see below
    /// - 404 / 410 → [`ResumeProbe::NotFound`] (GC'd or never existed)
    /// - 401 / 403 → [`ResumeProbe::Refused`] (coord answered and refused the
    ///   credential — not an outage; the caller still resumes, but must not
    ///   claim to have observed anything about the row)
    /// - everything else (network, timeout, 5xx, other 4xx) →
    ///   [`ResumeProbe::Unreachable`] (treat as transient; caller resumes
    ///   optimistically and the drain loop retries).
    ///
    /// Coord's non-close `PATCH /sessions/:id` matches by id alone
    /// (`update_session_with_close_outcome` scopes only a close or a
    /// harness-id bind to the caller's device + tenant), so the 2xx STATUS says
    /// nothing about the row's tenant. Its BODY does: coord answers with the
    /// updated row (`serde_json::to_value(SessionRow)`), whose `tenant_id` no
    /// PATCH ever sets — the tenant the row was created under. That is parsed
    /// into `Found(Some(t))`; a missing or unparseable field (or body) is
    /// `Found(None)` and never fails the resume.
    ///
    /// Called by [`SessionRegistry::resume_external`].
    ///
    /// `tenant` is the OWNING session's tenant and must be supplied by the
    /// caller — it cannot be resolved here. This probe runs *before*
    /// `insert_resumed_record`, so the registry provably does not hold
    /// `session_id` yet; a [`session_tenant_by_id`] lookup would answer
    /// [`TenantScope::Unresolved`] on every call, which on a multi-bound device
    /// degrades the probe to unauthenticated for a session whose tenant the
    /// caller was holding all along. The caller has the intent; it passes the
    /// tenant down.
    pub async fn probe_resume(&self, session_id: Uuid, tenant: Option<Uuid>) -> ResumeProbe {
        let base = self.inner.coord_url.trim_end_matches('/');
        let url = format!("{base}/sessions/{session_id}");
        let body = json!({ "state": SessionState::Active.as_str(), "heartbeat": true });
        // Per-session credential selection, same as every other write in this
        // module. This one was anonymous: it lands the identical body on the
        // identical route as the drain loop's `state_change` push, which has
        // presented the owning session's slot since Phase 8b. Nobody chose
        // that asymmetry — `probe_resume` was added later, for a different
        // reason, and the auth was attached per-function rather than by a
        // predicate over all of them.
        match crate::auth::attach_device_auth_for(
            self.inner.http.patch(&url).json(&body),
            TenantScope::for_session(tenant),
        )
        .send()
        .await
        {
            Ok(resp) => {
                let status = resp.status();
                if status.is_success() {
                    let body = resp.text().await.unwrap_or_default();
                    let tenant = resume_answer_tenant(&body, session_id);
                    if tenant.is_none() {
                        tracing::debug!(
                            session = %session_id,
                            "coord_sync: resume probe 2xx carried no parseable tenant_id — \
                             the row's tenant stays unobserved"
                        );
                    }
                    ResumeProbe::Found(tenant)
                } else if status == StatusCode::NOT_FOUND || status == StatusCode::GONE {
                    drain_body(resp).await;
                    ResumeProbe::NotFound
                } else if status == StatusCode::UNAUTHORIZED || status == StatusCode::FORBIDDEN {
                    drain_body(resp).await;
                    tracing::warn!(
                        session = %session_id,
                        %status,
                        "coord_sync: resume probe REFUSED by coord — the credential, not the transport"
                    );
                    ResumeProbe::Refused(status.as_u16())
                } else {
                    drain_body(resp).await;
                    tracing::debug!(
                        session = %session_id,
                        %status,
                        "coord_sync: resume probe got non-2xx/non-404 — treating as unreachable"
                    );
                    ResumeProbe::Unreachable
                }
            }
            Err(e) => {
                tracing::debug!(
                    session = %session_id,
                    error = %e,
                    "coord_sync: resume probe transport error — treating as unreachable"
                );
                ResumeProbe::Unreachable
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Confirmed registration (remote create)
// ---------------------------------------------------------------------------

/// RAII guard from [`CoordSync::hold_drain`]: while it lives the drain loop
/// skips every row of its session.
pub struct DrainHold {
    inner: Arc<CoordSyncInner>,
    session_id: Uuid,
}

impl Drop for DrainHold {
    fn drop(&mut self) {
        if let Ok(mut held) = self.inner.held.lock() {
            held.remove(&self.session_id);
        }
    }
}

/// Why coord did NOT confirm a session's `started` row
/// ([`CoordSync::confirm_started`]).
///
/// `kind` is one of `server_error` (5xx), `rate_limited` (429),
/// `unauthorized` (401/403 — coord refused the credential, or its absence),
/// `not_found` (404),
/// `rejected` (another 4xx), `http_error` (any other non-2xx), `network` (no HTTP answer),
/// `timeout` (no answer inside the bound), `conflict` (409), or `local` (the
/// runner failed before reaching coord). `status` is coord's HTTP status where
/// it answered one, `None` where it never answered.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CoordRegistrationFailure {
    pub kind: &'static str,
    pub status: Option<u16>,
    pub detail: String,
}

impl std::fmt::Display for CoordRegistrationFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self.status {
            Some(status) => write!(f, "{} (HTTP {status}): {}", self.kind, self.detail),
            None => write!(f, "{}: {}", self.kind, self.detail),
        }
    }
}

/// Type a failed push by its leading HTTP status, which every non-2xx arm
/// formats as `"{status}: {body}"` (reqwest's `StatusCode` display starts with
/// the three digits). A message with no leading status never got an HTTP
/// answer at all.
fn classify_push_failure(msg: &str, permanent: bool) -> (&'static str, Option<u16>) {
    let status = msg
        .split_whitespace()
        .next()
        .map(|t| t.trim_end_matches(':'))
        .and_then(|t| t.parse::<u16>().ok())
        .filter(|s| (100..=599).contains(s));
    if status.is_none() && msg.starts_with("[timeout]") {
        return ("timeout", None);
    }
    // coord ANSWERED a `finished` PATCH but its row did not read finished
    // (plan 2026-11-05-finish-synced-is-stamped-on-a-2xx-that-did-not-move-
    // session-status, Phase 4) — never a `network` or `http_error` fault.
    if super::coord_sync_finish_ack::is_unconfirmed_message(msg) {
        return (
            super::coord_sync_finish_ack::FINISHED_UNCONFIRMED_KIND,
            status,
        );
    }
    let kind = match status {
        Some(429) => "rate_limited",
        Some(s) if s >= 500 => "server_error",
        Some(409) => "conflict",
        // Before the generic 4xx arm: a 404 on a heartbeat PATCH is coord
        // serving no row for the session to this caller, a different fault from
        // a malformed row (400/422), and one a heartbeat repeats forever. Every
        // caller of this classifier (`confirm_started` included) gets the label.
        Some(404) => "not_found",
        Some(401 | 403) => "unauthorized",
        Some(s) if (400..500).contains(&s) => "rejected",
        Some(_) => "http_error",
        None if permanent => "rejected",
        None => "network",
    };
    (kind, status)
}

/// Bound a coord response body for a log line or a typed error.
fn snippet(msg: &str) -> String {
    const CAP: usize = 600;
    if msg.chars().count() <= CAP {
        msg.to_string()
    } else {
        let mut out: String = msg.chars().take(CAP).collect();
        out.push('…');
        out
    }
}

// ---------------------------------------------------------------------------
// Session outbox health (`GET /health` `sessionOutbox`)
// ---------------------------------------------------------------------------

/// The last push failure the drain (or a confirmed registration) saw.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct OutboxFailure {
    pub kind: &'static str,
    pub status: Option<u16>,
    pub at: DateTime<Utc>,
}

/// What `GET /health` `sessionOutbox` reports. Written by the drain loop at the
/// end of every tick, so `pending` / `oldestUnackedAt` are as of `observed_at`;
/// `None` there means no tick has run in this process — UNKNOWN, not empty.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct SessionOutboxHealth {
    pub observed_at: Option<DateTime<Utc>>,
    pub pending: u64,
    pub oldest_unacked_at: Option<DateTime<Utc>>,
    pub last_ack_at: Option<DateTime<Utc>>,
    pub last_failure: Option<OutboxFailure>,
    pub retrying_sessions: u64,
    pub quarantined_sessions: u64,
    /// [`HEARTBEATS_SUPERSEDED`] as of this snapshot.
    pub heartbeats_superseded: u64,
    /// [`HEARTBEATS_DROPPED_ON_FAILURE`] as of this snapshot.
    pub heartbeats_dropped_on_failure: u64,
    /// [`HEARTBEATS_DROPPED_ON_FAILURE_BY_KIND`] as of this snapshot: only the
    /// kinds with a non-zero total, so its values sum to
    /// `heartbeats_dropped_on_failure`.
    pub heartbeats_dropped_on_failure_by_kind: BTreeMap<&'static str, u64>,
    /// [`QUARANTINE_ROTATIONS`] as of this snapshot.
    pub quarantine_rotations: u64,
    /// [`super::coord_sync_finish_ack::FINISHED_UNCONFIRMED_DROPPED`] as of
    /// this snapshot.
    pub finished_unconfirmed: u64,
    /// `usage_totals` rows ACK-dropped on a 4xx since this process started
    /// ([`USAGE_TOTALS_DROPPED_4XX`]). Such a drop is ACKed inside the usage
    /// arm, so it never reaches `last_failure`; without this field it would be
    /// visible only in the log.
    pub usage_totals_dropped_4xx: u64,
    /// Pending rows that tell coord what became of a dispatch
    /// ([`is_dispatch_report_kind`]).
    pub dispatch_reports_pending: u64,
    /// `recorded_at` of the oldest of them.
    pub oldest_dispatch_report_at: Option<DateTime<Utc>>,
    /// The oldest whose lane this process has not tried since that lane was
    /// last empty. Starvation, an outage and a restart all age it: read it
    /// beside `last_ack_at` and `last_failure`
    /// ([`DispatchReportHealth::oldest_unattempted_at`]).
    pub oldest_unattempted_at: Option<DateTime<Utc>>,
    /// Chains stopped by [`TICK_BUDGET`] with rows still to push, process
    /// lifetime.
    pub tick_budget_stops: u64,
}

/// Copy the heartbeat-drop totals and the sidecar rotation count into a health snapshot. Both snapshot
/// writes in `drain_tick` go through this, so the block never reports one
/// counter fresh and another stale.
fn snapshot_heartbeat_drops(h: &mut SessionOutboxHealth) {
    h.heartbeats_superseded = HEARTBEATS_SUPERSEDED.load(Ordering::Relaxed);
    h.heartbeats_dropped_on_failure = HEARTBEATS_DROPPED_ON_FAILURE.load(Ordering::Relaxed);
    h.heartbeats_dropped_on_failure_by_kind = heartbeats_dropped_on_failure_by_kind();
    h.quarantine_rotations = QUARANTINE_ROTATIONS.load(Ordering::Relaxed);
}

/// Copy a tick's dispatch-report summary into a health snapshot. Both snapshot
/// writes in `drain_tick` go through this.
fn snapshot_dispatch_reports(h: &mut SessionOutboxHealth, reports: DispatchReportHealth) {
    h.dispatch_reports_pending = reports.pending;
    h.oldest_dispatch_report_at = reports.oldest_at;
    h.oldest_unattempted_at = reports.oldest_unattempted_at;
}

fn session_outbox_health_cell() -> &'static Mutex<SessionOutboxHealth> {
    static CELL: OnceLock<Mutex<SessionOutboxHealth>> = OnceLock::new();
    CELL.get_or_init(|| Mutex::new(SessionOutboxHealth::default()))
}

fn with_outbox_health(f: impl FnOnce(&mut SessionOutboxHealth)) {
    if let Ok(mut h) = session_outbox_health_cell().lock() {
        f(&mut h);
    }
}

fn note_outbox_ack() {
    with_outbox_health(|h| h.last_ack_at = Some(Utc::now()));
}

fn note_outbox_failure(kind: &'static str, status: Option<u16>) {
    with_outbox_health(|h| {
        h.last_failure = Some(OutboxFailure {
            kind,
            status,
            at: Utc::now(),
        })
    });
}

/// `GET /health` `sessionOutbox`, rendered from the live process state.
pub(crate) fn session_outbox_health_json() -> JsonValue {
    let snapshot = session_outbox_health_cell()
        .lock()
        .map(|h| h.clone())
        .unwrap_or_default();
    let snapshot = SessionOutboxHealth {
        usage_totals_dropped_4xx: USAGE_TOTALS_DROPPED_4XX.load(Ordering::Relaxed),
        ..snapshot
    };
    let mut block = render_session_outbox_health(&snapshot);
    // The gate-continuation outcome rows' own count and ceiling, read live
    // from the store: they are exempt from the cap trim, so nothing else
    // bounds them (plan
    // 2026-10-29-a-gate-continuation-spawned-through-a-claim-error-never-records-its-consume).
    if let Some(obj) = block.as_object_mut() {
        obj.insert(
            "lifecycleEventsDropped".into(),
            json!(LIFECYCLE_EVENTS_DROPPED.load(Ordering::Relaxed)),
        );
        let store = super::continuation_outcome_outbox::global();
        obj.insert(
            "continuationOutcomes".into(),
            super::continuation_outcome_outbox::health_json(store.as_deref()),
        );
    }
    block
}

/// Render one `sessionOutbox` block from an explicit snapshot (so a test can
/// pin the shape without the process-global state).
pub(crate) fn render_session_outbox_health(h: &SessionOutboxHealth) -> JsonValue {
    let observed = h.observed_at.is_some();
    let counted = |n: u64| if observed { json!(n) } else { JsonValue::Null };
    json!({
        // `null` until the first drain tick: an unobserved queue is UNKNOWN.
        "pending": counted(h.pending),
        "oldestUnackedAt": h.oldest_unacked_at,
        "lastAckAt": h.last_ack_at,
        "lastFailure": h.last_failure.as_ref().map(|f| json!({
            "kind": f.kind,
            "status": f.status,
            "at": f.at,
        })),
        "retryingSessions": counted(h.retrying_sessions),
        "quarantinedSessions": counted(h.quarantined_sessions),
        // Heartbeat rows the drain ACK-dropped without coord taking them, one
        // counter per cause, all process lifetime: superseded by a newer
        // pending heartbeat of the same session; and dropped after a push that
        // failed (no answer, a 5xx, a 4xx other than 409, or another non-2xx
        // answer), broken down by failure kind.
        "heartbeatsSuperseded": counted(h.heartbeats_superseded),
        "heartbeatsDroppedOnFailure": counted(h.heartbeats_dropped_on_failure),
        "heartbeatsDroppedOnFailureByKind": if observed {
            json!(h.heartbeats_dropped_on_failure_by_kind)
        } else {
            JsonValue::Null
        },
        // Times the quarantine sidecar hit its cap and rotated to `.1`
        // (process lifetime). Rotation discards the previous `.1` generation.
        "quarantineRotations": counted(h.quarantine_rotations),
        // `finished` rows coord answered 2xx without its row reading
        // `finished`, retried to the bound and then ACK-dropped UNSTAMPED
        // (process lifetime). The marks stay `finishSynced: false`.
        "finishedUnconfirmed": counted(h.finished_unconfirmed),
        // A process counter, not a drain observation: 0 is a real zero.
        "usageTotalsDropped4xx": h.usage_totals_dropped_4xx,
        // Rows that tell coord what became of a dispatch it made. The two
        // timestamps are `null` both before the first tick and with no such
        // row; `dispatchReportsPending` says which.
        "dispatchReportsPending": counted(h.dispatch_reports_pending),
        "oldestDispatchReportAt": h.oldest_dispatch_report_at,
        "oldestUnattemptedAt": h.oldest_unattempted_at,
        // Chains a tick left for the next one because its time budget ran out
        // (process lifetime). Rises while coord is slow.
        "tickBudgetStops": counted(h.tick_budget_stops),
        "observedAt": h.observed_at,
    })
}

// ---------------------------------------------------------------------------
// Resume probe outcome (R2)
// ---------------------------------------------------------------------------

/// The `tenant_id` of coord's 2xx answer to the resume probe (the updated
/// `SessionRow`). `None` for an empty / non-JSON body, an absent field, a
/// value that is not a UUID, or an answer whose `id` is not the probed row —
/// coord's self-registration arm answers with a server-minted row carrying
/// the CALLER's tenant, which is not this row's. Never an error. Pure.
fn resume_answer_tenant(body: &str, session_id: Uuid) -> Option<Uuid> {
    let v: serde_json::Value = serde_json::from_str(body).ok()?;
    let answered = Uuid::parse_str(v.get("id")?.as_str()?.trim()).ok()?;
    if answered != session_id {
        return None;
    }
    Uuid::parse_str(v.get("tenant_id")?.as_str()?.trim()).ok()
}

/// Coarse outcome of [`CoordSync::probe_resume`], driving
/// [`super::SessionRegistry::resume_external`]'s PATCH-vs-fresh-POST
/// decision.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ResumeProbe {
    /// The coord row exists and was re-activated by the probe PATCH. Carries
    /// the `tenant_id` coord's answer (the row) named — `None` when the body
    /// carried no parseable one.
    Found(Option<Uuid>),
    /// Coord returned 404/410 — the row was GC'd or never existed. The
    /// caller registers a fresh session.
    NotFound,
    /// Coord was unreachable / returned a transient error. The caller
    /// resumes optimistically under the persisted id; the drain loop
    /// retries.
    Unreachable,
    /// Coord ANSWERED 401 / 403 (the status carried): it refused the probe's
    /// credential. Distinct from [`Self::Unreachable`] so a refusal is never
    /// reported as an outage; the caller's resume behaviour is the same.
    Refused(u16),
}

// ---------------------------------------------------------------------------
// Conflict payload shape (matches existing `agent-claim-conflict` event)
// ---------------------------------------------------------------------------

/// Frontend payload for the `agent-claim-conflict` Tauri event. Mirrors
/// the existing `ConflictModal` listener wire shape so Phase 3 doesn't
/// require a frontend schema bump.
#[derive(Debug, Clone, Serialize)]
struct AgentClaimConflict {
    kind: String,
    resource_key: String,
    current_holder: Option<Uuid>,
    intent: Option<String>,
    /// Phase 3 add — the session id that hit the conflict. Existing
    /// listener ignores unknown fields.
    session_id: Uuid,
}

// ---------------------------------------------------------------------------
// Drain loop
// ---------------------------------------------------------------------------

/// Tick cadence when there's work to drain.
const TICK_BUSY: Duration = Duration::from_secs(1);
/// Tick cadence when the outbox is empty.
const TICK_IDLE: Duration = Duration::from_secs(5);
/// Max backoff after repeated transport errors.
const MAX_BACKOFF: Duration = Duration::from_secs(60);
/// How long one drain tick may start new rows. A row queued during a tick waits
/// for that tick to end, so without this a slow coord holds a new dispatch
/// report behind every pending session (plan
/// `2026-12-29-a-queued-continuation-outcome-is-starved-by-heartbeat-timeouts-and-loses-to-the-stranded-reroute`,
/// Phase 2). A request already in flight is never cut short, so a tick can end
/// one push after its budget.
const TICK_BUDGET: Duration = Duration::from_secs(30);

/// Failed attempts of ONE head row — counted only when coord took some OTHER row
/// since the session's previous failure — after which a session's queue is
/// quarantined to the sidecar rather than retried forever. With the per-session backoff (1 s doubling to
/// [`MAX_BACKOFF`]) this is roughly three minutes of a row coord keeps refusing
/// while it accepts everything else.
const QUARANTINE_AFTER_SERVING_FAILURES: u32 = 8;

/// An ACK this recent means coord is serving, so a failure in the same window
/// is about the ROW, not about coord.
const SERVING_WINDOW: Duration = Duration::from_secs(120);

/// A session whose chain is failing: when it may be retried, and how many of
/// its failures happened while coord was serving other rows.
#[derive(Debug, Clone)]
struct SessionRetry {
    /// Failed attempts in a row, whichever row failed: what the backoff grows
    /// on.
    failures: u32,
    /// Failures of the row now at the head while coord was serving others: what
    /// quarantine counts. Zeroed when that row leaves the queue
    /// ([`ChainOutcome::progressed`]).
    serving_failures: u32,
    next_attempt_at: Instant,
    /// [`DrainState::ack_ticks`] as of the START of the tick this session last
    /// failed in. Coord has taken some other row since that failure iff
    /// `ack_ticks` has moved past it — a strictly increasing counter, so two
    /// events in one tick can never compare ambiguously the way two `Instant`s
    /// can.
    failed_at_ack_tick: u64,
    /// The `finished` row this session is blocked on because coord answered
    /// it without its row reading `finished`, and how many such answers that
    /// row has had. Per ROW, so an earlier row's failures can never spend a
    /// finish's budget; bounded by
    /// [`super::coord_sync_finish_ack::FINISHED_UNCONFIRMED_MAX_ATTEMPTS`]
    /// AND [`super::coord_sync_finish_ack::FINISHED_UNCONFIRMED_MIN_AGE`].
    unconfirmed_finish: Option<UnconfirmedFinish>,
}

/// One `finished` row coord keeps answering without its row reading
/// `finished`: which row, how many such answers, and when the first came.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct UnconfirmedFinish {
    row: (Uuid, i64),
    attempts: u32,
    first_at: Instant,
}

impl SessionRetry {
    /// 1 s, 2 s, 4 s … capped at [`MAX_BACKOFF`].
    fn backoff(failures: u32) -> Duration {
        let secs = 1u64 << failures.saturating_sub(1).min(6);
        std::cmp::min(Duration::from_secs(secs), MAX_BACKOFF)
    }
}

/// `<outbox>.quarantine.jsonl` — where a quarantined session's rows go.
fn quarantine_path(outbox: &OutboxWriter) -> std::path::PathBuf {
    let p = outbox.path();
    let name = p
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "session-outbox.jsonl".to_string());
    p.with_file_name(format!("{name}.quarantine.jsonl"))
}

/// `<outbox>.quarantine.jsonl` -> `<outbox>.quarantine.1.jsonl`.
fn quarantine_rotated_path(sidecar: &std::path::Path) -> std::path::PathBuf {
    let name = sidecar
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    let rotated = match name.strip_suffix(".jsonl") {
        Some(stem) => format!("{stem}.1.jsonl"),
        None => format!("{name}.1"),
    };
    sidecar.with_file_name(rotated)
}

/// Append rows to the quarantine sidecar. Only an `Ok` lets the caller ACK
/// them out of the outbox — a row is never dropped without landing somewhere.
fn append_quarantine(outbox: &OutboxWriter, rows: &[OutboxRecord]) -> std::io::Result<()> {
    if rows.is_empty() {
        return Ok(());
    }
    let mut buf = String::new();
    for r in rows {
        buf.push_str(&serde_json::to_string(r).map_err(std::io::Error::other)?);
        buf.push('\n');
    }
    let mut f = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(quarantine_path(outbox))?;
    f.write_all(buf.as_bytes())?;
    f.sync_data()
}

/// Bounded retry budget for a BEST-EFFORT record (see
/// [`is_best_effort_kind`]). These kinds must never head-of-line-block session
/// lifecycle events queued behind them, so a failing record is skipped (not
/// batch-breaking) and Ack-dropped once its budget is spent.
const BEST_EFFORT_MAX_ATTEMPTS: u32 = 3;

/// First retry delay of a `usage_totals` row after a transient failure;
/// doubles per failure up to [`USAGE_TOTALS_RETRY_CAP`].
const USAGE_TOTALS_RETRY_BASE: Duration = Duration::from_secs(15);

/// Ceiling of the `usage_totals` per-row backoff. A coord answering 503
/// because its usage table is not migrated yet is asked about once per this
/// interval per pending row — never tight-looped, never given up on.
const USAGE_TOTALS_RETRY_CAP: Duration = Duration::from_secs(10 * 60);

/// `usage_totals` rows ACK-dropped on a 4xx — counted so the per-session
/// warn line carries the running total.
pub(crate) static USAGE_TOTALS_DROPPED_4XX: AtomicU64 = AtomicU64::new(0);

/// Claude Code session ids a `usage_totals` drop has already been warned for:
/// one `warn!` per session, not one per row. Capped; past the cap a drop is
/// warned only every 1000th time, still carrying the running total.
static USAGE_TOTALS_WARNED: Mutex<Option<HashSet<String>>> = Mutex::new(None);
const USAGE_TOTALS_WARNED_CAP: usize = 4096;

/// Whether this drop is the first for `csid` (or, past the cap, a sampled one).
fn usage_drop_warn_due(csid: &str, dropped_total: u64) -> bool {
    let mut g = USAGE_TOTALS_WARNED
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let set = g.get_or_insert_with(HashSet::new);
    if set.contains(csid) {
        return false;
    }
    if set.len() >= USAGE_TOTALS_WARNED_CAP {
        return dropped_total.is_multiple_of(1000);
    }
    set.insert(csid.to_string());
    true
}

/// Claude Code session ids whose `usage_totals` row coord answered 404 — it
/// does not know that session (yet: its row may still be on its way). The
/// transcript tailer drains this on its next flush and re-sends any session it
/// still holds, on the ledger's own capped backoff
/// ([`crate::session::usage_totals::UsageLedger::request_resend`]). Every other
/// 4xx is coord refusing the content and is never re-sent. Drained every flush
/// interval.
static USAGE_TOTALS_RESEND: Mutex<Vec<String>> = Mutex::new(Vec::new());

/// Take (and clear) the sessions whose last `usage_totals` row was dropped.
pub(crate) fn take_usage_resend_requests() -> Vec<String> {
    std::mem::take(
        &mut *USAGE_TOTALS_RESEND
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner),
    )
}

/// Record that `rec`'s session should be re-sent (its row was dropped).
fn request_usage_resend(rec: &OutboxRecord) {
    let Some(csid) = rec
        .payload
        .get("claude_code_session_id")
        .and_then(|v| v.as_str())
    else {
        return;
    };
    let mut q = USAGE_TOTALS_RESEND
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if !q.iter().any(|s| s == csid) {
        q.push(csid.to_string());
    }
}

/// The `usage_totals` kind (plan `2026-10-09-kpi-telemetry-and-dashboards`
/// Phase 1), which has its OWN delivery posture rather than the lifecycle or
/// best-effort one:
///
/// - **Superseded, not queued.** Its payload is the session's CUMULATIVE
///   totals, so a newer pending row of the same session carries everything an
///   older one does: [`drain_tick`] ACKs the older rows unsent.
/// - **A transient failure never blocks the chain and never drops the row.**
///   A 5xx (coord answers 503 until its usage table is migrated), a timeout or
///   a 429 leaves the row pending on its own per-row backoff
///   ([`usage_totals_backoff`]) while the session's other rows keep draining.
///   Blocking the chain instead would hold transcript chunks and `closed`
///   hostage to a table migration, and eventually quarantine the session.
/// - **A 4xx is ACK-dropped** (404/405 quietly — a coord without the route);
///   the next row re-sends the same totals, so nothing is lost by it.
fn is_usage_totals_kind(kind: &str) -> bool {
    kind == SessionEventKind::UsageTotals.as_str()
}

/// Backoff after a `usage_totals` row's `failures`-th transient failure:
/// 15 s, 30 s, 60 s … capped at [`USAGE_TOTALS_RETRY_CAP`].
fn usage_totals_backoff(failures: u32) -> Duration {
    let factor = 1u32 << failures.saturating_sub(1).min(10);
    std::cmp::min(USAGE_TOTALS_RETRY_BASE * factor, USAGE_TOTALS_RETRY_CAP)
}

/// The `usage_totals` row's request: `(claude_code_session_id, body)`, or the
/// reason the row cannot be addressed. The path key must be a UUID (coord
/// keys Claude Code session ids as UUIDs); the body is `{models}` only — the
/// payload's `tenant_id` stamp selects the credential slot and never reaches
/// coord.
fn usage_totals_request(payload: &JsonValue) -> Result<(Uuid, JsonValue), String> {
    let csid = payload
        .get("claude_code_session_id")
        .and_then(|v| v.as_str())
        .ok_or_else(|| "usage_totals row carries no claude_code_session_id".to_string())?;
    let csid = Uuid::parse_str(csid)
        .map_err(|_| format!("usage_totals claude_code_session_id {csid:?} is not a uuid"))?;
    let models = payload
        .get("models")
        .filter(|m| m.is_array())
        .cloned()
        .ok_or_else(|| "usage_totals row carries no models array".to_string())?;
    Ok((csid, json!({ "models": models })))
}

/// Map a non-2xx coord write response onto a [`PushOutcome`], through the ONE
/// classifier both halves of plan
/// `2026-08-28-closeout-has-no-durable-store-when-the-runner-is-offline` read
/// ([`classify_coord_write_status`]): a 4xx is coord refusing the CONTENT and
/// is Ack-dropped, anything else non-2xx is the retryable class.
///
/// Extracted in Phase 3 from the arms that each spelled `status.is_client_error()`
/// inline. Phase 3 added a SECOND consumer of exactly this rule — the loopback
/// coord-write forwarders, which must spool a transport failure but must NOT
/// spool a 4xx (that would replay a guaranteed failure once and drop it
/// silently on that first refusal; the one exception is a register-gate 404
/// `work_unit_not_found` with a recorded bootstrap, which
/// `gate_registration_outcome` upserts and registers again). Two copies of one retry policy is the pair that drifts,
/// so both call this.
fn write_failure_outcome(status: StatusCode, message: String) -> PushOutcome {
    match classify_coord_write_status(status.as_u16()) {
        CoordWriteClass::Permanent => PushOutcome::PermanentFailure(message),
        CoordWriteClass::Spoolable => PushOutcome::Transport(message),
    }
}

/// `coord-transport-rung` rows the drain Ack-DROPPED on a 404 (coord does not
/// know the lane's session id) since this process booted. Module-level, not
/// function-local, so `GET /health` `transportRung.drainDropped` can read it
/// (plan 2026-09-18-runner-transport-rung-rows-never-reach-coord-despite-a-
/// serving-emitter, Phase 1): a drop that leaves no counter is
/// indistinguishable from a fleet where nobody calls coord.
pub(crate) static TRANSPORT_RUNG_DROPPED_404: AtomicU64 = AtomicU64::new(0);
/// The 405 twin: rows dropped because the serving coord has no session-events
/// ingest route. The push arm's throttled `warn!` reads this same counter, so
/// hoisting it out of the function changed nothing about the log cadence.
pub(crate) static TRANSPORT_RUNG_DROPPED_405: AtomicU64 = AtomicU64::new(0);

/// `lifecycle_event` rows dropped because coord refused them for good (it does
/// not know the session, or a field) since this process started: closes and holds
/// that are missing there. `GET /health` serves it as
/// `sessionOutbox.lifecycleEventsDropped`.
pub(crate) static LIFECYCLE_EVENTS_DROPPED: AtomicU64 = AtomicU64::new(0);

/// `session_run` rows ACK-dropped because the serving coord answered 404/405
/// for `POST /coord/session-runs` (a build predating the route) since this
/// process booted. Read by `GET /health` `sessionRuns.drainDropped`, so the
/// under-count is visible without a log grep.
pub(crate) static SESSION_RUN_DROPPED_NO_ROUTE: AtomicU64 = AtomicU64::new(0);

/// `session_run` ends coord did not keep since this process booted: it already
/// holds another end for that run, and says so with `end_conflict: true` in its
/// `200`. The row is ACKed, but counted and logged, so an end that coord ignored
/// is never silent. `GET /health` `sessionRuns.drainDropped.conflict`.
pub(crate) static SESSION_RUN_CONFLICTS: AtomicU64 = AtomicU64::new(0);

/// `session_run` rows ACK-dropped on a 401 sent with NO bearer because the
/// owning tenant is unresolved on a multi-bound device — the one no-bearer
/// cause that cannot change. `GET /health` `sessionRuns.drainDropped.noCredential`.
pub(crate) static SESSION_RUN_DROPPED_NO_CREDENTIAL: AtomicU64 = AtomicU64::new(0);

/// `session_run` rows ACK-dropped after a 401 credential wait outlived
/// [`SESSION_RUN_CREDENTIAL_WAIT_MAX_MS`]. `GET /health`
/// `sessionRuns.drainDropped.credentialWaitExpired`.
pub(crate) static SESSION_RUN_DROPPED_CREDENTIAL_WAIT: AtomicU64 = AtomicU64::new(0);

/// `session_run` rows ACK-dropped on a 4xx no arm above names (the shared
/// classifier maps every other 4xx to `PermanentFailure`; 429 is retried, 401 waits).
/// The drain logs each one at `error!`; this is the total `GET /health`
/// `sessionRuns.drainDropped.other4xx` reads, so no drop of a run row is uncounted.
pub(crate) static SESSION_RUN_DROPPED_OTHER_4XX: AtomicU64 = AtomicU64::new(0);

/// Whether a `session_run` row's missing bearer is PERMANENT: the drain's
/// resolver refused an unresolved owning tenant on a multi-bound device, which
/// no credential refresh can change. Re-asks the same cause-carrying resolver
/// the request path used (`auth::presented_tenant`); called only on a 401 sent
/// with no bearer, so its slot reads are off the hot path.
fn session_run_credential_can_never_resolve(scope: crate::auth::TenantScope) -> bool {
    matches!(
        crate::auth::presented_tenant(scope),
        crate::auth::PresentedTenant::Anonymous(
            crate::auth::NoCredential::UnresolvedOnMultiBound { .. }
        )
    )
}

/// The longest a `session_run` row waits on a 401 credential before it is
/// dropped (its age, from the outbox's `recorded_at`).
const SESSION_RUN_CREDENTIAL_WAIT_MAX_MS: i64 = 24 * 3600 * 1000;

/// Marks a retried failure that waits on this device's CREDENTIAL (a 401 on a
/// `session_run` row) — kept and retried on the lane's backoff, and never
/// counted toward quarantine. A label for the logs and `/health`'s last failure
/// only: the drain decides a credential wait from the row's kind and status
/// ([`is_credential_wait`]), never by searching an error that carries coord's body.
const CREDENTIAL_WAIT_MARK: &str = "[credential-wait]";

/// Rows Ack-dropped on any OTHER 4xx — a status the shared classifier
/// ([`write_failure_outcome`]) maps to `PermanentFailure`, including a 429,
/// which this kind does not special-case the way `output_chunk` does. The
/// drain logs each one at `error!`; this is the total `GET /health`
/// `transportRung.drainDropped.other4xx` reads, so the block no longer has an
/// uncounted 4xx arm.
pub(crate) static TRANSPORT_RUNG_DROPPED_OTHER_4XX: AtomicU64 = AtomicU64::new(0);

/// The drain's Ack-drop totals for `coord-transport-rung` rows, one per arm,
/// for `GET /health` `transportRung.drainDropped`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct TransportRungDrainDropped {
    pub not_found: u64,
    pub method_not_allowed: u64,
    pub other_client_error: u64,
}

pub(crate) fn transport_rung_drain_dropped() -> TransportRungDrainDropped {
    TransportRungDrainDropped {
        not_found: TRANSPORT_RUNG_DROPPED_404.load(Ordering::Relaxed),
        method_not_allowed: TRANSPORT_RUNG_DROPPED_405.load(Ordering::Relaxed),
        other_client_error: TRANSPORT_RUNG_DROPPED_OTHER_4XX.load(Ordering::Relaxed),
    }
}

/// Pending heartbeat rows the drain ACK-dropped unsent because a newer pending
/// heartbeat of the same session replaces them: the next pending row is also a
/// heartbeat, or the session is quarantined and has a newer pending heartbeat.
/// Process-lifetime total, bumped only once the ACK has landed;
/// `GET /health` `sessionOutbox.heartbeatsSuperseded`.
pub(crate) static HEARTBEATS_SUPERSEDED: AtomicU64 = AtomicU64::new(0);

/// Heartbeat rows the drain ACK-dropped after a push that did not deliver
/// them: a transport failure (no HTTP answer, a 5xx, or another non-2xx
/// answer) or a 4xx other than 409 (a 429, a 403, a 404 when coord serves no
/// row for the session to this caller, ...). A heartbeat is never retried,
/// so before this counter such a drop left no trace beyond `lastFailure`,
/// which the next failure of any kind overwrites. Same lifetime and
/// ACK-landed rule as [`HEARTBEATS_SUPERSEDED`]; equals the sum of
/// [`HEARTBEATS_DROPPED_ON_FAILURE_BY_KIND`] as of each drain snapshot (the
/// per-kind slots are bumped first);
/// `GET /health` `sessionOutbox.heartbeatsDroppedOnFailure`.
pub(crate) static HEARTBEATS_DROPPED_ON_FAILURE: AtomicU64 = AtomicU64::new(0);

/// The failure kinds [`classify_push_failure`] can return, in the order
/// [`HEARTBEATS_DROPPED_ON_FAILURE_BY_KIND`] is indexed. The whole vocabulary,
/// so every heartbeat drop lands on its own kind (`conflict` stays 0 in
/// practice: a 409 on a heartbeat PATCH is `Acked`, not a drop).
const HEARTBEAT_DROP_KINDS: [&str; 9] = [
    "network",
    "timeout",
    "server_error",
    "rate_limited",
    "conflict",
    "unauthorized",
    "rejected",
    "not_found",
    "http_error",
];

/// [`HEARTBEATS_DROPPED_ON_FAILURE`] split by [`classify_push_failure`] kind,
/// indexed like [`HEARTBEAT_DROP_KINDS`];
/// `GET /health` `sessionOutbox.heartbeatsDroppedOnFailureByKind`.
pub(crate) static HEARTBEATS_DROPPED_ON_FAILURE_BY_KIND: [AtomicU64; HEARTBEAT_DROP_KINDS.len()] =
    [const { AtomicU64::new(0) }; HEARTBEAT_DROP_KINDS.len()];

/// The per-kind slot for a failure kind. `classify_push_failure` only returns
/// members of [`HEARTBEAT_DROP_KINDS`]; a kind added there without this list
/// is logged at error level and lands on `http_error` (the "some other HTTP
/// answer" kind) rather than going uncounted. It never panics: this runs in
/// the drain loop, after the ACK landed.
fn heartbeat_drop_kind_slot(kind: &str) -> usize {
    match HEARTBEAT_DROP_KINDS.iter().position(|k| *k == kind) {
        Some(slot) => slot,
        None => {
            tracing::error!(
                kind,
                "coord_sync: failure kind missing from HEARTBEAT_DROP_KINDS; counted as http_error"
            );
            HEARTBEAT_DROP_KINDS.len() - 1
        }
    }
}

/// The non-zero per-kind heartbeat failure-drop totals.
fn heartbeats_dropped_on_failure_by_kind() -> BTreeMap<&'static str, u64> {
    HEARTBEAT_DROP_KINDS
        .iter()
        .zip(HEARTBEATS_DROPPED_ON_FAILURE_BY_KIND.iter())
        .map(|(k, n)| (*k, n.load(Ordering::Relaxed)))
        .filter(|(_, n)| *n > 0)
        .collect()
}

/// Times the quarantine sidecar reached [`QUARANTINE_MAX_BYTES`] and was
/// rotated to `.quarantine.1.jsonl`. Process-lifetime total;
/// `GET /health` `sessionOutbox.quarantineRotations`.
pub(crate) static QUARANTINE_ROTATIONS: AtomicU64 = AtomicU64::new(0);

/// Session LIFECYCLE kinds — the rows that define coord's session row itself:
/// its creation (`started` → `POST /sessions`), its state (`state_change` →
/// `PATCH`), its end (`closed` → `PATCH {state:"closed"}`) and its work axis
/// (`finished` → `PATCH {progress:{session_status:"finished"}}`, coord's
/// work axis — read by coord's prompting gate and, through
/// `GET /coord/sessions/work-status`, by this runner's restart-readiness
/// verdict and drained-runner wind-down; resume offers do NOT read it, they
/// come from the local lifecycle store). With them goes `lifecycle_event`, what
/// the closer decided about a finished session: coord counts the sessions left
/// open from it, and a session whose last event was lost is counted wrong until
/// its tab is gone. A 429 on one of these is retried
/// rather than ACK-dropped (see `push_record`), because each is a one-shot
/// fact no later row repeats. `heartbeat` is deliberately NOT
/// here: the next heartbeat supersedes a dropped one within a tick, and
/// retrying it would only hold the session's chain behind a stale stamp.
pub(crate) fn is_lifecycle_kind(kind: &str) -> bool {
    kind == SessionEventKind::Started.as_str()
        || kind == SessionEventKind::StateChange.as_str()
        || kind == SessionEventKind::Closed.as_str()
        || kind == SessionEventKind::Finished.as_str()
        || kind == SessionEventKind::LifecycleEvent.as_str()
}

/// The `error` reasons coord answers an `output_chunk` 429 with that are
/// STANDING tenant answers rather than pacing: `warm_quota_exceeded` (the
/// tenant's warm transcript quota is spent) and `transcript_sync_disabled`
/// (the tenant has transcript sync turned off). Retrying either cannot succeed
/// until the tenant's state changes, and because a session's rows push in
/// order it would hold that session's later lifecycle rows behind the chunk
/// indefinitely — so both ACK-drop the chunk. Any other 429 (an edge or proxy
/// rate limit, or a body that is not coord's JSON) stays retryable.
///
/// coord's ingest-side egress refusal also arrives as `transcript_sync_disabled`,
/// with `"reason": "egress_off"` (qontinui-coord `crates/coord/src/sessions.rs`
/// `session_output_refusal`: the wire `error` stays `transcript_sync_disabled`
/// for both streams so a parsing runner ACK-drops it).
/// [`output_chunk_429_is_egress_off`] takes that body first, to name it; a
/// `transcript_sync_disabled` with any other `reason`, or none (an older coord),
/// ACK-drops here. Any other key coord sends — `column_missing` included, which
/// coord's egress refusal always sends `false` — is not read.
const OUTPUT_CHUNK_TERMINAL_429_REASONS: [&str; 2] =
    ["warm_quota_exceeded", "transcript_sync_disabled"];

/// coord's JSON answer to a 429 on `POST /sessions/:id/output`, parsed from
/// its `error` and `reason` fields (never a substring of the raw body).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct OutputChunk429 {
    /// coord's `error` code, verbatim.
    pub error: String,
    /// coord's `reason`, when it sends one as a string: `egress_off` names the
    /// tenant switch that refused (see [`output_chunk_429_is_egress_off`]).
    pub reason: Option<String>,
}

impl OutputChunk429 {
    /// The reason this refusal ACK-drops the chunk, or `None` when it is
    /// retryable (see [`OUTPUT_CHUNK_TERMINAL_429_REASONS`]).
    fn terminal_reason(&self) -> Option<&'static str> {
        OUTPUT_CHUNK_TERMINAL_429_REASONS
            .iter()
            .copied()
            .find(|r| *r == self.error)
    }

    /// Human-readable reason for a log line: the `error` code, with coord's
    /// `reason` beside it when it sent one (`transcript_sync_disabled
    /// (egress_off)`).
    fn label(&self) -> String {
        match &self.reason {
            Some(reason) => format!("{} ({reason})", self.error),
            None => self.error.clone(),
        }
    }
}

/// Parse an `output_chunk` 429 response body into coord's `error` code and
/// its `reason`. `None` when the body is not JSON or carries no string
/// `error` — an intermediary's page, or a bare edge rate limit.
pub(crate) fn parse_output_chunk_429(body: &str) -> Option<OutputChunk429> {
    let parsed: JsonValue = serde_json::from_str(body).ok()?;
    let error = parsed.get("error")?.as_str()?.to_string();
    let reason = parsed
        .get("reason")
        .and_then(JsonValue::as_str)
        .map(str::to_string);
    Some(OutputChunk429 { error, reason })
}

/// coord's ingest-side egress refusal of a transcript-stream `output_chunk`,
/// verbatim in shape (qontinui-coord `crates/coord/src/sessions.rs`
/// `session_output_refusal`): the contract fixture the 429 tests read, here
/// and in `output_pipe`. coord's pty-stream body differs only in `stream`,
/// `domain` and `detail`, none of which the parser reads.
#[cfg(test)]
pub(crate) const COORD_EGRESS_REFUSAL_429: &str = r#"{"error":"transcript_sync_disabled","reason":"egress_off","stream":"transcript","domain":"egress_transcript_sync","column_missing":false,"resolved_scope":"tenant","default_source":null,"detail":"this tenant's egress_transcript_sync switch is off"}"#;

/// Return the parsed `error` field of an `output_chunk` 429 body when it is
/// a terminal refusal (see [`OUTPUT_CHUNK_TERMINAL_429_REASONS`]). Reads the
/// parsed field, not a substring, so a `detail` string or an intermediary's
/// page that merely mentions a reason does not turn a retryable 429 into a
/// drop.
fn output_chunk_terminal_429_reason(body: &str) -> Option<&'static str> {
    parse_output_chunk_429(body)?.terminal_reason()
}

/// Whether an `output_chunk` 429 is coord's ingest-side egress refusal:
/// `transcript_sync_disabled` with `reason: "egress_off"`, the shape coord's
/// `session_output_refusal` sends for both streams. Reads parsed fields, never
/// a substring: a proxy page, or a `rate_limited` body whose `reason` or
/// `detail` merely mentions egress_off, stays retryable rather than losing
/// the chunk.
fn output_chunk_429_is_egress_off(body: &str) -> bool {
    parse_output_chunk_429(body).is_some_and(|p| {
        p.error == "transcript_sync_disabled" && p.reason.as_deref() == Some("egress_off")
    })
}

/// The reason to NAME in a log line for an `output_chunk` 429: coord's parsed
/// `error` code (with its `reason` when coord sent one), or a generic "rate
/// limited" when the body carries none.
pub(crate) fn output_chunk_429_log_reason(body: &str) -> String {
    parse_output_chunk_429(body)
        .map(|p| p.label())
        .unwrap_or_else(|| "rate limited".to_string())
}

/// The ONE scope a `commit_report` push both presents and names in its
/// `X-Qontinui-Tenant-Id` header: the session's scope, except that an
/// `Unresolved` session is backfilled from the machine pin through
/// [`crate::auth::TenantScope::or_device_default`]'s rule — only on a
/// single-bound device, and only when this device can present the pin's
/// credential. Returning the scope (not just the header tenant) is what keeps
/// the BACKFILLED header and the bearer from disagreeing: a backfilled
/// `Owned(pin)` presents pin's own slot, the one `device_is_bound_to` checked.
///
/// A session's OWN `Owned(t)` arrives here already gated: the scope comes from
/// [`record_session_tenant`], which builds it with
/// [`crate::auth::TenantScope::for_bound_session`], so a session whose slot is
/// dead is `Unbacked` (declares nothing, presents nothing) before it reaches
/// this function.
///
/// Every input injected so the rule is testable without touching
/// `machine.json`, `paired_user.json` or the credential store; the pin and
/// the binding count are read only on the `Unresolved` arm.
fn commit_report_scope(
    scope: crate::auth::TenantScope,
    machine_pin: impl FnOnce() -> Option<Uuid>,
    binding_count: impl FnOnce() -> usize,
    device_is_bound_to: &dyn Fn(&Uuid) -> bool,
) -> crate::auth::TenantScope {
    match scope {
        crate::auth::TenantScope::Unresolved => {
            scope.or_device_default_with_count(machine_pin(), binding_count(), device_is_bound_to)
        }
        other => other,
    }
}

/// Kinds drained under the BEST-EFFORT posture: a transport failure skips the
/// record instead of breaking the batch, and the record is Ack-dropped once
/// [`BEST_EFFORT_MAX_ATTEMPTS`] is spent.
///
/// All these are coord writes that are NOT session lifecycle events — a
/// helper task, the two closeout kinds from plan
/// `2026-08-28-closeout-has-no-durable-store-when-the-runner-is-offline`, an
/// agent-notification, an operator touch (plan
/// `2026-08-27-operator-touch-observation-runner-emitter` §2c: "Emit is
/// best-effort and must never block or slow a session"), and an operator
/// input (watching the keyboard must never cost it). Stalling a
/// session's `started`/`closed` behind any of them would be worse than
/// losing one of them, which is exactly the trade the posture encodes.
fn is_best_effort_kind(kind: &str) -> bool {
    kind == SessionEventKind::HelperTaskCreated.as_str()
        || kind == SessionEventKind::GateRegistration.as_str()
        || kind == SessionEventKind::FindingPosted.as_str()
        || kind == SessionEventKind::AgentNotification.as_str()
        || kind == SessionEventKind::OperatorTouch.as_str()
        || kind == SessionEventKind::OperatorInput.as_str()
        || kind == SessionEventKind::OperatorTouchClose.as_str()
}

/// Can a failure of this kind stop its session's chain (and so be what the
/// session's [`SessionRetry`] counts)? The others are skipped or dropped.
fn blocks_its_chain(kind: &str) -> bool {
    !is_best_effort_kind(kind)
        && !is_usage_totals_kind(kind)
        && kind != SessionEventKind::Heartbeat.as_str()
}

/// The fate of a dropped `operator_input` row, for `/health`
/// `operatorInput.delivery` (`None` for every other kind): the emitter's own
/// `emitted` stops at the outbox, so a drop here is otherwise invisible.
/// `drain_tick` counts it once the ACK lands.
fn operator_input_fate(
    rec: &OutboxRecord,
    fate: crate::terminal::operator_input::Delivery,
) -> Option<crate::terminal::operator_input::Delivery> {
    (rec.event_kind == SessionEventKind::OperatorInput.as_str()).then_some(fate)
}

/// Kinds whose failures never count toward
/// [`QUARANTINE_AFTER_SERVING_FAILURES`]: their lane backs off and retries for
/// as long as coord keeps failing it, however many OTHER rows coord takes
/// meanwhile.
///
/// Only `gate_continuation_outcome` (plan
/// `2026-10-29-a-gate-continuation-spawned-through-a-claim-error-never-records-its-consume`,
/// Phase 2). A partial brownout — 500 on the consume route while coord serves
/// session rows — is exactly the 2026-10-22 shape, and quarantining the lane
/// there would turn a durable consume record back into a fire-few one. Each
/// lane is ONE gate, so a lane that keeps failing blocks only that gate.
///
/// Only a confirmed 2xx or a content refusal (400/404/409/422) ends such a
/// row. A request-level 4xx (401, 403, 408, any other 4xx but 429) is retried
/// and logged at ERROR, bounded only by the lane's 60 s backoff ceiling — so a
/// broken credential keeps such a row retrying until someone fixes it, by
/// design, rather than dropping the only record of a consume.
fn is_quarantine_exempt_kind(kind: &str) -> bool {
    kind == SessionEventKind::GateContinuationOutcome.as_str()
}

/// A retried request-level 4xx (anything 4xx but 429) on an
/// [`is_quarantine_exempt_kind`] row, or a [`is_credential_wait`] 401. Its retry
/// is about the request — the device credential, a proxy — not about whether
/// coord is serving, so it must not trip the tick-wide abort that puts the
/// whole drain on outage backoff.
fn is_exempt_request_refusal(kind: &str, status: Option<u16>) -> bool {
    (is_quarantine_exempt_kind(kind) && status.is_some_and(|s| (400..500).contains(&s) && s != 429))
        || is_credential_wait(kind, status)
}

/// A `session_run` row retried on a 401: it WAITS on this device's credential
/// (an expired or not-yet-minted device JWT) and is bounded by
/// [`SESSION_RUN_CREDENTIAL_WAIT_MAX_MS`], after which it is dropped and
/// counted instead of retried. It is decided from the row's kind and the
/// failure's own status, never from the error text, which embeds coord's
/// response body. It counts toward neither quarantine nor the tick-wide abort:
/// a credential state says nothing about whether coord is serving, and one
/// lane's first 401 must not stop every other lane's chain for the tick.
fn is_credential_wait(kind: &str, status: Option<u16>) -> bool {
    kind == SessionEventKind::SessionRun.as_str() && status == Some(401)
}

/// How many per-session push chains run at once (plan
/// `2026-07-28-runner-many-sessions-performance` §7a/B6).
///
/// Records for one session MUST go out in seq order, so a session's records
/// stay a serial chain; different sessions are independent and run
/// concurrently. The bound is what keeps a coord outage from becoming N
/// parallel retries: the first transport error trips a shared abort flag that
/// every chain checks before its next push, so at most this many requests are
/// ever in flight when the outage is noticed.
const MAX_CONCURRENT_PUSH_CHAINS: usize = 8;

/// The flags by which one chain's failure stops chains of the same tick.
#[derive(Default)]
struct TickStop {
    /// Coord may be down: no chain pushes another row.
    all: AtomicBool,
    /// A dispatch report's route answered with a failure: no report lane pushes
    /// another row. Apart from `all`, because that route can fail while coord
    /// serves sessions, and the report lanes start first.
    reports: AtomicBool,
}

impl TickStop {
    /// Whether a row of `kind` must wait for a later tick.
    fn stops(&self, kind: &str) -> bool {
        self.all.load(Ordering::Relaxed)
            || (is_dispatch_report_kind(kind) && self.reports.load(Ordering::Relaxed))
    }

    /// Stop the chains that the failure of a `kind` row, answered with
    /// `status`, speaks for.
    fn trip(&self, kind: &str, status: Option<u16>) {
        let flag = if is_dispatch_report_kind(kind) && status.is_some() {
            &self.reports
        } else {
            &self.all
        };
        flag.store(true, Ordering::Relaxed);
    }
}

/// What one per-session chain reports back to the drain tick.
struct ChainOutcome {
    session_id: Uuid,
    /// Rows to ACK out of the outbox — delivered OR deliberately dropped.
    succeeded: Vec<(Uuid, i64)>,
    /// Coord itself TOOK at least one row — it left the queue as delivered,
    /// a create's 409, or coord's typed re-key refusal. The drain's "coord is
    /// serving rows" evidence: it moves `last_ack` / `ack_ticks` (which decide
    /// whether another session's failure counts toward quarantine) and
    /// `/health` `lastAckAt`. `succeeded` also holds rows ACK-dropped after a
    /// spent best-effort budget or a 4xx, and those say nothing about whether
    /// coord is up. An unconfirmed `finished` answer does NOT set this, nor
    /// does an `operator_input` answer that stored nothing: coord answered
    /// without applying the write, so it took nothing.
    acked_by_coord: bool,
    /// Coord ANSWERED at least one request of this chain — every case that sets
    /// [`Self::acked_by_coord`], plus those two answers. Moves only the
    /// reachability signals: no outage verdict for the tick, and
    /// `has_been_online`.
    answered_by_coord: bool,
    /// Updated best-effort attempt counters for this session's records.
    attempts: HashMap<(Uuid, i64), u32>,
    /// Keys whose best-effort budget should be forgotten (delivered/dropped).
    cleared: Vec<(Uuid, i64)>,
    had_transport_error: bool,
    /// `Some(error)` when a NON-best-effort row failed and stopped this chain:
    /// the session is blocked on its head row and goes on its own backoff.
    blocked_on: Option<String>,
    /// The row `blocked_on` is about.
    blocked_row: Option<OutboxRecord>,
    /// A row that can block a chain ([`blocks_its_chain`]) left the queue. Rows
    /// go in seq order, so the first such row is the one an earlier tick was
    /// blocked on: the session is past it, and the quarantine count starts
    /// afresh however this chain ended.
    progressed: bool,
    /// The chain stopped because ANOTHER chain tripped the abort flag, not
    /// because of anything about this session — which keeps its retry state
    /// unless the chain [`Self::progressed`].
    aborted: bool,
    /// The chain stopped because the TICK ran out of time ([`TICK_BUDGET`]),
    /// with rows still to push. Says nothing about this session or coord: the
    /// tick is no outage, and the session keeps its retry state unless the
    /// chain [`Self::progressed`].
    budget_stopped: bool,
    /// The chain handed at least one row to [`push_record`]. False only when it
    /// stopped before its first row.
    attempted: bool,
    /// The chain's index in the tick's order, and whether it was in the front
    /// share (both set by the caller) — see [`next_cursor`].
    position: usize,
    front: bool,
    /// The [`classify_push_failure`] kind of every heartbeat this chain
    /// ACK-dropped after a failed push (one entry per row, also in
    /// `succeeded`). Counted by the tick once the ACK lands.
    heartbeat_failure_drops: Vec<&'static str>,
    /// What became of each `operator_input` row this chain ACKs: coord's 2xx
    /// answer, a 4xx refusal, or a spent best-effort budget. Counted by the
    /// tick once the ACK lands, like `heartbeat_failure_drops`.
    operator_input_fates: Vec<crate::terminal::operator_input::Delivery>,
    /// A quarantined session's keep-alive heartbeat chain: it never touches the
    /// session's retry/quarantine state (set by the caller).
    keepalive: bool,
    /// `usage_totals` rows that failed transiently: left pending, skipped
    /// (never blocking the chain), and put on their own backoff by the tick.
    usage_failed: Vec<((Uuid, i64), String)>,
}

/// Push one session's records in seq order.
///
/// A non-best-effort failure stops THIS chain (seq order within a session is
/// the contract). It trips the shared [`TickStop`] only when `trip_abort` is
/// set — the caller clears it for a session that is already known to be
/// failing WHILE coord is serving other rows, because that session's retry is
/// evidence about its own row only, and letting it trip the flag on every
/// retry is how one poisoned row used to stall every session on the box. Any
/// other failure still trips it (an answered dispatch report's for the report
/// lanes alone), so an outage stays bounded to
/// [`MAX_CONCURRENT_PUSH_CHAINS`] requests a tick, of each of the two groups
/// when coord answers with errors.
///
/// No row starts at or past `deadline` (`None` = no budget); the rest of the
/// chain waits for a later tick.
async fn push_chain_until(
    inner: Arc<CoordSyncInner>,
    records: Vec<OutboxRecord>,
    mut attempts: HashMap<(Uuid, i64), u32>,
    abort: Arc<TickStop>,
    trip_abort: bool,
    deadline: Option<Instant>,
) -> ChainOutcome {
    let mut out = ChainOutcome {
        session_id: records.first().map(|r| r.session_id).unwrap_or_default(),
        succeeded: Vec::with_capacity(records.len()),
        acked_by_coord: false,
        answered_by_coord: false,
        attempts: HashMap::new(),
        cleared: Vec::new(),
        had_transport_error: false,
        blocked_on: None,
        blocked_row: None,
        progressed: false,
        aborted: false,
        budget_stopped: false,
        attempted: false,
        position: 0,
        front: false,
        heartbeat_failure_drops: Vec::new(),
        operator_input_fates: Vec::new(),
        keepalive: false,
        usage_failed: Vec::new(),
    };

    for rec in records {
        if abort.stops(&rec.event_kind) {
            // Another chain hit a transport failure while coord may be down —
            // do not add to the pile.
            out.aborted = true;
            break;
        }
        if deadline.is_some_and(|d| Instant::now() >= d) {
            out.budget_stopped = true;
            break;
        }
        out.attempted = true;
        match push_record(&inner, &rec).await {
            PushOutcome::Acked => {
                out.acked_by_coord = true;
                out.succeeded.push((rec.session_id, rec.seq));
                out.cleared.push((rec.session_id, rec.seq));
                notify_finished_ack(&inner, &rec);
            }
            PushOutcome::AckedOperatorInput(fate) => {
                // Coord answered. Only a row it took is serving evidence; a
                // `recorded: false` answer is coord unable to write.
                out.answered_by_coord = true;
                out.acked_by_coord |= fate.coord_took_it();
                let key = (rec.session_id, rec.seq);
                if fate.retry_may_store() {
                    // A database blip can clear: the best-effort budget a 5xx
                    // gets, without its outage verdict. Three attempts, one
                    // busy tick apart, cover about two seconds; a longer
                    // outage drops the row, counted as lost.
                    let tries = attempts.entry(key).or_insert(0);
                    *tries += 1;
                    if *tries < BEST_EFFORT_MAX_ATTEMPTS {
                        tracing::warn!(
                            session = %rec.session_id,
                            seq = rec.seq,
                            attempt = *tries,
                            "coord_sync: coord could not reach its database for an \
                             operator-input row — will retry"
                        );
                        continue;
                    }
                    attempts.remove(&key);
                }
                out.succeeded.push(key);
                out.cleared.push(key);
                out.operator_input_fates.push(fate);
            }
            PushOutcome::Conflict { row } => {
                out.acked_by_coord = true;
                out.succeeded.push((rec.session_id, rec.seq));
                handle_conflict(&inner, &rec, row).await;
            }
            PushOutcome::Refused(reason) => {
                // Coord answered (so it is serving), and the row leaves the
                // queue — but as a refusal, never a delivery: no finished-ACK
                // notification, and the re-key ledger already counted it.
                out.acked_by_coord = true;
                out.succeeded.push((rec.session_id, rec.seq));
                out.cleared.push((rec.session_id, rec.seq));
                tracing::warn!(
                    session = %rec.session_id,
                    seq = rec.seq,
                    body = %reason,
                    "coord_sync: coord REFUSED the harness-id re-key (another active row holds \
                     the id) — ACK-dropping it as refused; the seam restores and re-queues"
                );
            }
            PushOutcome::Transport(e) => {
                let (fail_kind, fail_status) = classify_push_failure(&e, false);
                note_outbox_failure(fail_kind, fail_status);
                // `usage_totals`: neither block the chain nor drop the row —
                // its own backoff retries it (see `is_usage_totals_kind`). It
                // does not trip the abort flag either: a usage-table 503 is
                // coord declining THIS kind, not coord being down.
                if is_usage_totals_kind(&rec.event_kind) {
                    out.usage_failed.push(((rec.session_id, rec.seq), e));
                    out.had_transport_error = true;
                    continue;
                }
                // A best-effort kind (helper tasks + the two closeout kinds)
                // must never break the batch (session lifecycle events queued
                // behind it would stall indefinitely). Skip it WITHOUT acking
                // — `OutboxWriter::ack` marks exact (session_id, seq) pairs,
                // so acking later records leaves this one pending — and
                // keep draining. Retried on subsequent ticks up to
                // BEST_EFFORT_MAX_ATTEMPTS, then Ack-dropped with a warn.
                if is_best_effort_kind(&rec.event_kind) {
                    let key = (rec.session_id, rec.seq);
                    let entry = attempts.entry(key).or_insert(0);
                    *entry += 1;
                    if *entry >= BEST_EFFORT_MAX_ATTEMPTS {
                        tracing::warn!(
                            session = %rec.session_id,
                            seq = rec.seq,
                            kind = %rec.event_kind,
                            error = %e,
                            "coord_sync: best-effort push failed {BEST_EFFORT_MAX_ATTEMPTS} \
                             time(s) — dropping"
                        );
                        out.operator_input_fates.extend(operator_input_fate(
                            &rec,
                            crate::terminal::operator_input::Delivery::DroppedAfterRetries,
                        ));
                        out.succeeded.push(key);
                        out.cleared.push(key);
                        attempts.remove(&key);
                    } else {
                        tracing::warn!(
                            session = %rec.session_id,
                            seq = rec.seq,
                            kind = %rec.event_kind,
                            attempt = *entry,
                            error = %e,
                            "coord_sync: best-effort push failed — will retry \
                             (does not block the batch)"
                        );
                    }
                    out.had_transport_error = true;
                    continue;
                }
                // A heartbeat that failed in transport (network, timeout, or a
                // 5xx — a gateway 502/504 says nothing about the row) is
                // ACK-dropped, never retried: the next heartbeat supersedes it
                // within one interval. Crucially it never sets `blocked_on`, so
                // `drain_tick` cannot charge it to `serving_failures` and a
                // gateway's bad hour can never quarantine the session (which
                // would divert every later row — its heartbeats, its
                // `state_change`, its `closed` — to the sidecar for the rest of
                // the process). (A 4xx heartbeat is already ACK-dropped by the
                // `PermanentFailure` arm, and a 409 is `Acked`.)
                //
                // Whether it counts as OUTAGE evidence depends on whether coord's
                // edge answered at all. A failure with NO HTTP status (connect
                // error, timeout, send error) is the outage signal: it sets
                // `had_transport_error` and trips the abort when `trip_abort`
                // holds, so a coord that is unreachable still costs at most
                // MAX_CONCURRENT_PUSH_CHAINS requests a tick. A heartbeat that
                // got an HTTP 5xx RESPONSE does neither — a heartbeat-only
                // session never enters `state.retry`, so its `trip_abort` is
                // always true, and letting a per-session 502 trip the abort
                // would stop other sessions' chains and push the loop into the
                // outage backoff while coord is serving them. Being dropped, a
                // 5xx heartbeat is never retried, so it cannot amplify load.
                if rec.event_kind == SessionEventKind::Heartbeat.as_str() {
                    let unreachable = fail_status.is_none();
                    tracing::warn!(
                        session = %rec.session_id,
                        seq = rec.seq,
                        status = ?fail_status,
                        unreachable,
                        error = %snippet(&e),
                        "coord_sync: heartbeat push failed — dropping it (the next \
                         heartbeat supersedes it; never counts toward quarantine)"
                    );
                    out.succeeded.push((rec.session_id, rec.seq));
                    out.cleared.push((rec.session_id, rec.seq));
                    out.heartbeat_failure_drops.push(fail_kind);
                    if unreachable {
                        out.had_transport_error = true;
                        if trip_abort {
                            abort.trip(&rec.event_kind, fail_status);
                        }
                    }
                    continue;
                }
                if fail_kind == super::coord_sync_finish_ack::FINISHED_UNCONFIRMED_KIND {
                    // coord ANSWERED (2xx) but its row does not read
                    // `finished`. Coord is serving, so this is evidence about
                    // the row only: it neither counts as a transport error nor
                    // trips the abort that would stall every other session.
                    // The row stays queued and blocks THIS session's chain
                    // (seq order); `drain_tick` bounds its retries.
                    //
                    // It IS a coord answer, so it moves the reachability
                    // signals (no outage verdict for this tick,
                    // `has_been_online`). It is NOT a row coord took: `last_ack`
                    // / `ack_ticks` / `lastAckAt` stay put, because coord
                    // answering while its writes are not applying (the
                    // swallowed-write case) is no evidence that ANOTHER
                    // session's 5xx is about that session's row — counting it
                    // would push healthy sessions toward quarantine.
                    out.answered_by_coord = true;
                    tracing::warn!(
                        session = %rec.session_id,
                        seq = rec.seq,
                        error = %snippet(&e),
                        "coord_sync: coord answered the finished row without its row \
                         reading finished — not stamping finish_synced; retrying on \
                         this session's backoff"
                    );
                    out.blocked_on = Some(e);
                    out.blocked_row = Some(rec.clone());
                    break;
                }
                tracing::warn!(
                    session = %rec.session_id,
                    seq = rec.seq,
                    kind = %rec.event_kind,
                    status = ?fail_status,
                    error = %snippet(&e),
                    "coord_sync: push failed; this session backs off and retries \
                     (other sessions keep draining)"
                );
                out.had_transport_error = true;
                out.blocked_on = Some(e);
                out.blocked_row = Some(rec.clone());
                // Stop THIS chain — preserves (session, seq) order on retry.
                // The unACKed tail stays in the file for a later tick.
                //
                // A request-level 4xx (401/403/408/…) on a quarantine-exempt
                // row is retried, but it is about the credential, not about
                // coord being up — so it never trips the tick-wide abort, and
                // never puts the whole drain on the outage backoff.
                if trip_abort && !is_exempt_request_refusal(&rec.event_kind, fail_status) {
                    abort.trip(&rec.event_kind, fail_status);
                }
                break;
            }
            PushOutcome::PermanentFailure(reason) => {
                // We treat 4xx (other than 409) as "the runner sent
                // a bad record that coord refuses". ACK it locally
                // so the queue moves forward — the dashboard will
                // miss this event but the session itself isn't
                // hostage to a corrupt row. Logged with the status and a
                // bounded body (a 401 names its cause — "operator context
                // missing" — which is the whole diagnosis), because a dropped
                // `started` row is a session coord will never know about.
                let (fail_kind, fail_status) = classify_push_failure(&reason, true);
                note_outbox_failure(fail_kind, fail_status);
                tracing::error!(
                    session = %rec.session_id,
                    seq = rec.seq,
                    kind = %rec.event_kind,
                    status = ?fail_status,
                    body = %snippet(&reason),
                    "coord_sync: coord refused the row (4xx) — ACK-dropping it locally"
                );
                out.operator_input_fates.extend(operator_input_fate(
                    &rec,
                    crate::terminal::operator_input::Delivery::Refused,
                ));
                out.succeeded.push((rec.session_id, rec.seq));
                out.cleared.push((rec.session_id, rec.seq));
                if rec.event_kind == SessionEventKind::Heartbeat.as_str() {
                    out.heartbeat_failure_drops.push(fail_kind);
                }
            }
        }
        // Every arm that leaves the row queued has continued or broken out.
        out.progressed |= blocks_its_chain(&rec.event_kind);
    }

    out.attempts = attempts;
    out
}

/// Past this size the quarantine sidecar rotates to `.quarantine.1.jsonl`
/// (replacing any earlier generation) and starts afresh, so it never fills the
/// disk and never discards the newest rows.
const QUARANTINE_MAX_BYTES: u64 = 16 * 1024 * 1024;

/// Per-session drain state carried across ticks by [`run_drain_loop`].
#[derive(Default)]
struct DrainState {
    /// Best-effort retry budget for the `is_best_effort_kind` records, keyed by
    /// (session_id, seq). In-memory by design: a restart resets the budget,
    /// which only re-grants retries — never duplicates (coord POST is the side
    /// effect, and an unacked record retries anyway).
    best_effort_attempts: HashMap<(Uuid, i64), u32>,
    /// Sessions whose chain is failing, with their own backoff. Pruned every
    /// tick to the sessions that still have pending rows.
    retry: HashMap<Uuid, SessionRetry>,
    /// Sessions whose rows go to the quarantine sidecar instead of coord.
    /// In-memory: a restart gives a quarantined session one fresh budget.
    /// Kept (not pruned) so a quarantined session's LATER rows follow its
    /// earlier ones instead of re-earning a retry budget; bounded by the
    /// number of poisoned sessions this process has seen.
    quarantined: HashSet<Uuid>,
    /// Quarantined rows already written to the sidecar whose outbox ACK has
    /// not landed yet — so a failed ACK never appends the same row twice.
    in_sidecar: HashSet<(Uuid, i64)>,
    /// When coord last took a row from this drain.
    last_ack: Option<Instant>,
    /// Ticks in which coord took at least one row. Strictly increasing.
    ack_ticks: u64,
    /// Per-row backoff of `usage_totals` rows that failed transiently, keyed
    /// by (session_id, seq). Pruned every tick to the rows still pending.
    usage_retry: HashMap<(Uuid, i64), UsageRetry>,
    /// The chain the next tick's rotation resumes after ([`next_cursor`]).
    cursor: Option<ChainKey>,
    /// Dispatch-report lanes this drain has tried, for `/health`
    /// `oldestUnattemptedAt`. Pruned every tick to the lanes with rows still
    /// pending, so a lane that emptied and was written to again reads untried.
    attempted_reports: HashSet<Uuid>,
    /// Chains [`TICK_BUDGET`] has stopped since this drain started.
    budget_stops: u64,
}

/// One `usage_totals` row's retry state ([`usage_totals_backoff`]).
#[derive(Debug, Clone, Copy)]
struct UsageRetry {
    failures: u32,
    next_attempt_at: Instant,
}

/// What one drain tick did, for the loop's sleep decision.
struct TickResult {
    /// A push failed and coord took NOTHING — the outage posture.
    outage: bool,
    /// Nothing was pending (or the outbox could not be read) — idle cadence.
    idle: bool,
    /// At least one chain issued a push. A tick where every pending session
    /// sat out its own backoff did nothing, and must not reset the loop's
    /// outage backoff.
    ran_any: bool,
    /// Heartbeat rows this tick ACK-dropped unsent because a newer heartbeat
    /// replaces them, counted only once the ACK landed — this tick's share of
    /// [`HEARTBEATS_SUPERSEDED`].
    heartbeats_superseded: u64,
    /// This tick's share of [`HEARTBEATS_DROPPED_ON_FAILURE`], same rule.
    heartbeats_dropped_on_failure: u64,
    /// `heartbeats_dropped_on_failure` split by failure kind (non-zero kinds
    /// only) — this tick's share of [`HEARTBEATS_DROPPED_ON_FAILURE_BY_KIND`].
    heartbeats_dropped_on_failure_by_kind: BTreeMap<&'static str, u64>,
    /// `finished` rows this tick dropped UNSTAMPED at the unconfirmed-answer
    /// bound, counted only once the ACK landed — this tick's share of
    /// [`super::coord_sync_finish_ack::FINISHED_UNCONFIRMED_DROPPED`]. Per
    /// call, so a test can assert its own drops without racing a sibling
    /// test that bumps the same process-global counter.
    finished_unconfirmed_dropped: u64,
    /// The dispatch reports still pending after this tick, as `/health` got
    /// them. Per call, so a test need not read the process-global snapshot.
    dispatch_reports: DispatchReportHealth,
    /// Chains this tick stopped on its budget — its share of
    /// [`DrainState::budget_stops`].
    budget_stops: u64,
}

impl TickResult {
    fn idle() -> Self {
        Self {
            outage: false,
            idle: true,
            ran_any: false,
            heartbeats_superseded: 0,
            heartbeats_dropped_on_failure: 0,
            heartbeats_dropped_on_failure_by_kind: BTreeMap::new(),
            finished_unconfirmed_dropped: 0,
            dispatch_reports: DispatchReportHealth::default(),
            budget_stops: 0,
        }
    }
}

/// Move `rows` to the quarantine sidecar. Returns the keys that may now be
/// ACKed out of the outbox (written now, written by an earlier tick, or
/// dropped because the sidecar is at its cap).
fn quarantine_rows(
    inner: &CoordSyncInner,
    state: &mut DrainState,
    rows: Vec<OutboxRecord>,
) -> Vec<(Uuid, i64)> {
    let mut done: Vec<(Uuid, i64)> = Vec::new();
    let fresh: Vec<OutboxRecord> = rows
        .into_iter()
        .filter(|r| {
            let key = (r.session_id, r.seq);
            if state.in_sidecar.contains(&key) {
                done.push(key);
                false
            } else {
                true
            }
        })
        .collect();
    if fresh.is_empty() {
        return done;
    }
    let path = quarantine_path(&inner.outbox);
    let size = std::fs::metadata(&path).map(|m| m.len()).unwrap_or(0);
    if size >= QUARANTINE_MAX_BYTES {
        // Rotate instead of dropping the newest rows: the oldest generation is
        // what is discarded. A failed rename leaves the sidecar as it is and
        // the rows in the outbox (retried next tick) — never ACKed unwritten.
        let rotated = quarantine_rotated_path(&path);
        if let Err(e) = std::fs::rename(&path, &rotated) {
            tracing::warn!(
                error = %e,
                path = %path.display(),
                "coord_sync: quarantine sidecar is at its cap and could not be rotated — rows stay in the outbox"
            );
            return done;
        }
        let total = QUARANTINE_ROTATIONS.fetch_add(1, Ordering::Relaxed) + 1;
        tracing::warn!(
            path = %path.display(),
            rotated = %rotated.display(),
            total,
            "coord_sync: quarantine sidecar reached its cap — rotated (the previous rotated generation was replaced)"
        );
    }
    match append_quarantine(&inner.outbox, &fresh) {
        Ok(()) => {
            for r in &fresh {
                state.in_sidecar.insert((r.session_id, r.seq));
                done.push((r.session_id, r.seq));
            }
        }
        Err(e) => tracing::warn!(
            error = %e,
            path = %path.display(),
            "coord_sync: quarantine sidecar write failed — rows stay in the outbox"
        ),
    }
    done
}

/// One drain pass over the outbox. Split out of [`run_drain_loop`] so a test
/// can drive ticks deterministically.
async fn drain_tick(inner: &Arc<CoordSyncInner>, state: &mut DrainState) -> TickResult {
    // Read the pending rows and the held set as ONE snapshot, under the held
    // lock (order: held -> the outbox's write lock). Reading them separately
    // let a confirmation finish in between: the row was pending, the hold was
    // already gone, and the drain re-POSTed a row coord had just confirmed —
    // whose 409 flipped a healthy session to PendingResolution.
    let (pending, held) = {
        let held = match inner.held.lock() {
            Ok(h) => h,
            Err(_) => return TickResult::idle(),
        };
        match inner.outbox.pending() {
            Ok(p) => (p, held.clone()),
            Err(e) => {
                tracing::warn!(error = %e, "coord_sync: outbox pending() failed");
                return TickResult::idle();
            }
        }
    };
    let pending_sessions: HashSet<Uuid> = pending.iter().map(|r| r.session_id).collect();
    state.retry.retain(|sid, _| pending_sessions.contains(sid));
    if pending.is_empty() {
        let quarantined = state.quarantined.len() as u64;
        let budget_stops = state.budget_stops;
        state.attempted_reports.clear();
        with_outbox_health(|h| {
            h.observed_at = Some(Utc::now());
            h.pending = 0;
            h.oldest_unacked_at = None;
            h.retrying_sessions = 0;
            h.quarantined_sessions = quarantined;
            snapshot_heartbeat_drops(h);
            snapshot_dispatch_reports(h, DispatchReportHealth::default());
            h.tick_budget_stops = budget_stops;
            h.finished_unconfirmed =
                super::coord_sync_finish_ack::FINISHED_UNCONFIRMED_DROPPED.load(Ordering::Relaxed);
        });
        return TickResult::idle();
    }
    let now = Instant::now();
    // Coord took a row since a session's failure iff `ack_ticks` has moved past
    // the value that failure recorded — the evidence that the session is
    // failing on its own row, not because coord is down. An outage moves no
    // counter, so it can never quarantine anything.
    let ack_ticks_at_start = state.ack_ticks;

    // (key, recorded_at, is a dispatch report) of every pending row, for the
    // health snapshot.
    let pending_meta: Vec<((Uuid, i64), DateTime<Utc>, bool)> = pending
        .iter()
        .map(|r| {
            (
                (r.session_id, r.seq),
                r.recorded_at,
                is_dispatch_report_kind(&r.event_kind),
            )
        })
        .collect();

    // A heartbeat is superseded by the next one: a pending heartbeat whose
    // session's NEXT pending row (by seq) is also a heartbeat is ACK-dropped by
    // its exact (session, seq) key below, so each run of consecutive heartbeats
    // collapses to its newest. Without this, the backlog an unreachable-coord
    // outage leaves (one row per heartbeat interval per session) would all go
    // out in one tick once coord answers again. Never across a non-heartbeat
    // row: a heartbeat queued before a `state_change` still goes out even if
    // that row then fails and blocks the chain. Dropping a heartbeat reorders
    // nothing: the remaining rows keep their seq order.
    let heartbeat_kind = SessionEventKind::Heartbeat.as_str();
    let superseded_keys: HashSet<(Uuid, i64)> = pending
        .windows(2)
        .filter(|w| {
            w[0].session_id == w[1].session_id
                && w[0].event_kind == heartbeat_kind
                && w[1].event_kind == heartbeat_kind
        })
        .map(|w| (w[0].session_id, w[0].seq))
        .collect();
    let mut superseded: Vec<(Uuid, i64)> = Vec::new();

    // A quarantined session's lifecycle rows stay in its chain (below), so its
    // heartbeats need a placement:
    //  * a `started` or `closed` row is pending — the heartbeat must keep its
    //    seq place: before the `started` it would 404 on a row coord never
    //    created, after a `closed` coord never saw it would revive a reaped row;
    //  * otherwise the newest pending heartbeat is moved to the FRONT of the
    //    session's chain and the older ones are superseded. A heartbeat PATCH
    //    carries no state, so sending it ahead of a stuck `state_change`
    //    reorders nothing coord reads — and the live session's coord row keeps
    //    its keep-alive while that row is retried.
    let started_kind = SessionEventKind::Started.as_str();
    let closed_kind = SessionEventKind::Closed.as_str();
    //
    // The same keep-alive applies to a session whose chain is blocked on an
    // UNCONFIRMED `finished` row: that row is held for at least
    // `FINISHED_UNCONFIRMED_MIN_AGE` (600 s), which is coord's Active→Stale
    // threshold, so heartbeats queued behind it would let coord report a live
    // session as Stale.
    let front_eligible = |state: &DrainState, sid: &Uuid| {
        state.quarantined.contains(sid)
            || state
                .retry
                .get(sid)
                .is_some_and(|r| r.unconfirmed_finish.is_some())
    };
    let seq_ordered_heartbeats: HashSet<Uuid> = pending
        .iter()
        .filter(|r| {
            front_eligible(state, &r.session_id)
                && (r.event_kind == started_kind || r.event_kind == closed_kind)
        })
        .map(|r| r.session_id)
        .collect();
    let mut front_heartbeat: HashMap<Uuid, OutboxRecord> = HashMap::new();
    let is_front_candidate = |state: &DrainState, r: &OutboxRecord| {
        r.event_kind == heartbeat_kind
            && front_eligible(state, &r.session_id)
            && !seq_ordered_heartbeats.contains(&r.session_id)
    };
    for rec in &pending {
        if !is_front_candidate(state, rec) || held.contains(&rec.session_id) {
            continue;
        }
        // `pending` is in seq order, so the last one seen is the newest.
        if let Some(older) = front_heartbeat.insert(rec.session_id, rec.clone()) {
            superseded.push((older.session_id, older.seq));
        }
    }

    // `usage_totals`: the newest pending row of each (lane, Claude Code
    // session) supersedes the older ones, which are ACKed unsent; a row inside
    // its own backoff sits this tick out.
    let pending_keys: HashSet<(Uuid, i64)> =
        pending.iter().map(|r| (r.session_id, r.seq)).collect();
    state.usage_retry.retain(|k, _| pending_keys.contains(k));
    let mut newest_usage: HashMap<(Uuid, String), i64> = HashMap::new();
    for r in pending
        .iter()
        .filter(|r| is_usage_totals_kind(&r.event_kind))
    {
        let csid = r
            .payload
            .get("claude_code_session_id")
            .and_then(|v| v.as_str())
            .unwrap_or_default()
            .to_string();
        let e = newest_usage.entry((r.session_id, csid)).or_insert(r.seq);
        *e = (*e).max(r.seq);
    }
    // Kept apart from `superseded` (heartbeats), whose count feeds the
    // heartbeat-supersession health counter.
    let mut usage_superseded: Vec<(Uuid, i64)> = Vec::new();

    // Group into per-session chains. `pending()` returns records sorted by
    // (session_id, seq), so each chain is already in seq order.
    let mut chains: Vec<Vec<OutboxRecord>> = Vec::new();
    let mut to_quarantine: Vec<OutboxRecord> = Vec::new();
    for rec in pending {
        if is_usage_totals_kind(&rec.event_kind) {
            let csid = rec
                .payload
                .get("claude_code_session_id")
                .and_then(|v| v.as_str())
                .unwrap_or_default()
                .to_string();
            let newest = newest_usage
                .get(&(rec.session_id, csid))
                .copied()
                .unwrap_or(rec.seq);
            if newest > rec.seq {
                // The superseded row's backoff carries over to the row that
                // replaces it, so a fresh flush row during a long 503 does
                // not buy an immediate retry: the outage is the route's, not
                // the row's.
                if let Some(r) = state.usage_retry.remove(&(rec.session_id, rec.seq)) {
                    let heir = state
                        .usage_retry
                        .entry((rec.session_id, newest))
                        .or_insert(r);
                    heir.failures = heir.failures.max(r.failures);
                    heir.next_attempt_at = heir.next_attempt_at.max(r.next_attempt_at);
                }
                usage_superseded.push((rec.session_id, rec.seq));
                continue;
            }
            if state
                .usage_retry
                .get(&(rec.session_id, rec.seq))
                .is_some_and(|r| r.next_attempt_at > now)
            {
                continue;
            }
        }
        if held.contains(&rec.session_id) {
            continue;
        }
        // A gate continuation's consume outcome being posted DIRECTLY right
        // now (plan 2026-10-29-a-gate-continuation-spawned-through-a-claim-error-never-records-its-consume,
        // Phase 2): its lane sits this tick out, so the same row is never on
        // the wire twice. Checked after the snapshot; the hold is taken before
        // the row is appended, so a row in the snapshot is still held or done.
        if super::continuation_outcome_outbox::lane_held_by_direct_post(rec.session_id) {
            continue;
        }
        // A front-eligible session's heartbeats are placed above.
        if is_front_candidate(state, &rec) {
            continue; // in `front_heartbeat` (newest) or superseded
        }
        // A quarantined session's lifecycle rows stay in its chain (a
        // lifecycle row is never disposable); only its other rows go to the
        // sidecar.
        if state.quarantined.contains(&rec.session_id) {
            if rec.event_kind != heartbeat_kind && !is_lifecycle_kind(&rec.event_kind) {
                to_quarantine.push(rec);
                continue;
            }
        }
        if superseded_keys.contains(&(rec.session_id, rec.seq)) {
            superseded.push((rec.session_id, rec.seq));
            continue;
        }
        match chains.last_mut() {
            Some(chain) if chain[0].session_id == rec.session_id => chain.push(rec),
            _ => chains.push(vec![rec]),
        }
    }

    // Quarantined sessions' rows land in the sidecar, then leave the outbox.
    let mut succeeded: Vec<(Uuid, i64)> = quarantine_rows(inner, state, to_quarantine);
    // Counted only once the ACK lands (below): a failed ACK counts nothing, so
    // no row is counted twice. (`ack` marks the keys before its scan and
    // compaction, so a failure in either can still drop rows uncounted.)
    let superseded_count = superseded.len() as u64;
    succeeded.extend(superseded);
    succeeded.extend(usage_superseded);

    // A session still inside its own backoff sits this tick out.
    chains.retain(|chain| {
        state
            .retry
            .get(&chain[0].session_id)
            .is_none_or(|r| r.next_attempt_at <= now)
    });
    // A quarantined (or unconfirmed-finish-blocked) session's keep-alive
    // heartbeat is its OWN one-row chain, outside the session backoff above:
    // that backoff holds the chain for minutes, and coord's stale threshold
    // is not longer, so gating the
    // heartbeat behind it would let the live session's coord row lapse.
    let ran_any = !chains.is_empty() || !front_heartbeat.is_empty();
    // Order decides who is attempted: an abort stops every chain that has not
    // started yet.
    let chains = order_chains(
        chains
            .into_iter()
            .map(|c| Chain::new(false, c))
            .chain(
                front_heartbeat
                    .into_values()
                    .map(|hb| Chain::new(true, vec![hb])),
            )
            .collect(),
        |sid| state.retry.get(&sid).map_or(0, |r| r.failures),
        state.cursor,
    );

    let abort = Arc::new(TickStop::default());
    let deadline = now + inner.tick_budget;
    let outcomes: Vec<ChainOutcome> =
        futures::stream::iter(chains.into_iter().enumerate().map(|(position, chain)| {
            let ChainKey {
                keepalive,
                session_id: sid,
            } = chain.key();
            let session_attempts: HashMap<(Uuid, i64), u32> = state
                .best_effort_attempts
                .iter()
                .filter(|((s, _), _)| *s == sid)
                .map(|(k, v)| (*k, *v))
                .collect();
            let trip_abort = !state
                .retry
                .get(&sid)
                .is_some_and(|r| state.ack_ticks > r.failed_at_ack_tick);
            let inner = inner.clone();
            let abort = abort.clone();
            async move {
                let mut out = push_chain_until(
                    inner,
                    chain.records,
                    session_attempts,
                    abort,
                    trip_abort,
                    Some(deadline),
                )
                .await;
                out.keepalive = keepalive;
                out.position = position;
                out.front = chain.front;
                out
            }
        }))
        .buffer_unordered(MAX_CONCURRENT_PUSH_CHAINS)
        .collect()
        .await;

    state.cursor = next_cursor(
        state.cursor,
        outcomes.iter().map(|o| ChainRun {
            key: ChainKey {
                keepalive: o.keepalive,
                session_id: o.session_id,
            },
            position: o.position,
            front: o.front,
            attempted: o.attempted,
        }),
    );
    // Every attempted lane; the prune at the snapshot below keeps only the
    // dispatch reports still pending.
    state.attempted_reports.extend(
        outcomes
            .iter()
            .filter(|o| o.attempted)
            .map(|o| o.session_id),
    );

    let mut had_transport_error = false;
    // `delivered`: coord took a row of some session's BACKLOG — the serving
    // evidence (`last_ack`, `ack_ticks`). `took_any` also counts keep-alive
    // heartbeats, for `/health` `lastAckAt` only.
    let mut delivered = false;
    let mut took_any = false;
    let mut answered = false;
    let mut budget_stops: u64 = 0;
    let mut blocked: Vec<(Uuid, String, Option<OutboxRecord>)> = Vec::new();
    let mut heartbeat_failure_drops: Vec<&'static str> = Vec::new();
    let mut operator_input_fates: Vec<crate::terminal::operator_input::Delivery> = Vec::new();
    for outcome in outcomes {
        // A keep-alive heartbeat is never serving evidence. `ack_ticks` is ONE
        // counter across sessions, so a held session's own keep-alive would
        // otherwise read as "coord took another row" at its next failure (on
        // this tick or any later one) and walk a run of 5xx on its own head
        // row into quarantine. Excluding keep-alives for everyone is the
        // conservative choice: they are held sessions' out-of-order probes,
        // and any healthy session's ordinary rows still count.
        if !outcome.keepalive {
            delivered |= outcome.acked_by_coord;
        }
        took_any |= outcome.acked_by_coord;
        answered |= outcome.acked_by_coord || outcome.answered_by_coord;
        heartbeat_failure_drops.extend(outcome.heartbeat_failure_drops);
        operator_input_fates.extend(outcome.operator_input_fates);
        succeeded.extend(outcome.succeeded);
        had_transport_error |= outcome.had_transport_error;
        budget_stops += u64::from(outcome.budget_stopped);
        for (key, attempts) in outcome.attempts {
            state.best_effort_attempts.insert(key, attempts);
        }
        // Cleared wins over the carried counters: a record that delivered
        // (or spent its budget) forgets its retry count, as before.
        for key in outcome.cleared {
            state.best_effort_attempts.remove(&key);
        }
        for (key, err) in outcome.usage_failed {
            let entry = state.usage_retry.entry(key).or_insert(UsageRetry {
                failures: 0,
                next_attempt_at: now,
            });
            entry.failures += 1;
            let wait = usage_totals_backoff(entry.failures);
            entry.next_attempt_at = now + wait;
            // First failure loud, repeats quiet: a coord whose usage table is
            // not migrated answers 503 for as long as that lasts.
            if entry.failures == 1 {
                tracing::warn!(
                    session = %key.0,
                    seq = key.1,
                    error = %snippet(&err),
                    retry_in_secs = wait.as_secs(),
                    "coord_sync: usage_totals push failed transiently — kept pending on its \
                     own backoff (does not block the session's other rows)"
                );
            } else {
                tracing::debug!(
                    session = %key.0,
                    seq = key.1,
                    failures = entry.failures,
                    error = %snippet(&err),
                    retry_in_secs = wait.as_secs(),
                    "coord_sync: usage_totals push failed again — retrying on backoff"
                );
            }
        }
        if outcome.keepalive {
            // The keep-alive chain says nothing about the session's lifecycle
            // rows: their backoff and quarantine bookkeeping stay as they are.
            continue;
        }
        match outcome.blocked_on {
            Some(err) => {
                if outcome.progressed {
                    // A later row failed. Added to the old row's count,
                    // unrelated blips with progress between them would
                    // quarantine a healthy session. The backoff
                    // (`SessionRetry::failures`) does carry over.
                    if let Some(retry) = state.retry.get_mut(&outcome.session_id) {
                        retry.serving_failures = 0;
                    }
                }
                blocked.push((outcome.session_id, err, outcome.blocked_row));
            }
            None if outcome.progressed || !(outcome.aborted || outcome.budget_stopped) => {
                // Past the row that blocked it before, or run to the end.
                state.retry.remove(&outcome.session_id);
            }
            None => {}
        }
    }

    state.budget_stops += budget_stops;

    if delivered {
        state.last_ack = Some(now);
        state.ack_ticks += 1;
    }
    let last_ack = state.last_ack;
    // Unconfirmed `finished` rows that spent their bound this tick: ACK-dropped
    // unstamped, counted once the ACK lands.
    let mut finished_unconfirmed_dropped: u64 = 0;
    for (sid, err, blocked_row) in blocked {
        // First failure: coord counts as serving if it took a row within the
        // window. Later failures: only if it took one since THIS session's
        // previous failure (this tick's rows included).
        let serving = match state.retry.get(&sid) {
            Some(r) => state.ack_ticks > r.failed_at_ack_tick,
            None => last_ack.is_some_and(|t| now.saturating_duration_since(t) <= SERVING_WINDOW),
        };
        let entry = state.retry.entry(sid).or_insert(SessionRetry {
            failures: 0,
            serving_failures: 0,
            next_attempt_at: now,
            failed_at_ack_tick: ack_ticks_at_start,
            unconfirmed_finish: None,
        });
        entry.failures += 1;
        entry.failed_at_ack_tick = ack_ticks_at_start;
        // The recorded unconfirmed finish is no longer what blocks this
        // session (it left the queue, or an earlier row now fails first):
        // forget it, so it neither keeps the keep-alive on nor carries a
        // stale count/age into a later finish.
        let blocked_key = blocked_row.as_ref().map(|r| (r.session_id, r.seq));
        if entry
            .unconfirmed_finish
            .is_some_and(|u| Some(u.row) != blocked_key)
        {
            entry.unconfirmed_finish = None;
        }
        // A 429 on a kind that retries it (`output_chunk`, `session_run`, and
        // the lifecycle kinds of `is_lifecycle_kind`) is coord pacing this
        // runner, not refusing the row — it never counts toward quarantine.
        let (fail_kind, fail_status) = classify_push_failure(&err, false);
        let rate_limited = fail_kind == "rate_limited";
        // An unconfirmed finish has its own bound (below): it never counts
        // toward the whole-session quarantine either.
        let unconfirmed = fail_kind == super::coord_sync_finish_ack::FINISHED_UNCONFIRMED_KIND;
        // An `is_quarantine_exempt_kind` row (a gate continuation's consume
        // outcome) keeps its backoff but never earns quarantine: it is the only
        // record of a consume, so it retries for as long as coord fails it.
        let quarantine_exempt = blocked_row
            .as_ref()
            .is_some_and(|r| is_quarantine_exempt_kind(&r.event_kind));
        // Nor does a run row waiting on a credential (a 401 `session_run`
        // keeps its row): that is this device's JWT state, not coord refusing
        // the row, and quarantining it would stop the retry it exists for.
        let credential_wait = blocked_row
            .as_ref()
            .is_some_and(|r| is_credential_wait(&r.event_kind, fail_status));
        if serving && !rate_limited && !unconfirmed && !quarantine_exempt && !credential_wait {
            entry.serving_failures += 1;
        }
        entry.next_attempt_at = now + SessionRetry::backoff(entry.failures);
        if let (true, Some(blocked_rec)) = (unconfirmed, blocked_row) {
            let row = (blocked_rec.session_id, blocked_rec.seq);
            let (attempts, first_at) = match entry.unconfirmed_finish {
                Some(u) if u.row == row => (u.attempts + 1, u.first_at),
                _ => (1, now),
            };
            entry.unconfirmed_finish = Some(UnconfirmedFinish {
                row,
                attempts,
                first_at,
            });
            // BOTH bounds: a count alone is spent in ~30 s on the 1-2-4-8-16 s
            // backoff, which a coord deploy or a transient swallow outlasts.
            let unconfirmed_for = now.saturating_duration_since(first_at);
            if attempts >= super::coord_sync_finish_ack::FINISHED_UNCONFIRMED_MAX_ATTEMPTS
                && unconfirmed_for >= super::coord_sync_finish_ack::FINISHED_UNCONFIRMED_MIN_AGE
            {
                tracing::warn!(
                    session = %sid,
                    seq = row.1,
                    attempts,
                    unconfirmed_secs = unconfirmed_for.as_secs(),
                    last_error = %snippet(&err),
                    "coord_sync: coord answered this finished row {attempts} time(s) without \
                     its row reading finished — ACK-dropping it UNSTAMPED (finish_synced stays \
                     false; re-offered by a reason-less finish read-back, by the session's next \
                     coord registration or terminal bind, and by the next runner start's heal \
                     sweep only if coord's own row then reads session_status NULL)"
                );
                succeeded.push(row);
                finished_unconfirmed_dropped += 1;
                // Keep the row the finish was SENT to on the mark (unstamped),
                // so the next runner start's heal sweep can re-offer it there.
                notify_finished_unconfirmed(inner, &blocked_rec);
                state.retry.remove(&sid);
                continue;
            }
        }
        if state.quarantined.contains(&sid) {
            // Already quarantined: this is one of its lifecycle rows (the only
            // rows left in its chain). It retries once a minute, forever, and
            // never re-quarantines.
            entry.next_attempt_at = now + MAX_BACKOFF;
            continue;
        }
        if entry.serving_failures >= QUARANTINE_AFTER_SERVING_FAILURES {
            tracing::warn!(
                session = %sid,
                failures = entry.failures,
                last_error = %snippet(&err),
                sidecar = %quarantine_path(&inner.outbox).display(),
                "coord_sync: session QUARANTINED — its head row kept failing while coord \
                 accepted other sessions' rows; its rows move to the sidecar and are no \
                 longer retried (a runner restart retries it once more)"
            );
            state.retry.remove(&sid);
            state.quarantined.insert(sid);
        }
    }

    let mut heartbeats_superseded = 0;
    let mut heartbeats_dropped_on_failure = 0;
    let mut heartbeats_dropped_on_failure_by_kind: BTreeMap<&'static str, u64> = BTreeMap::new();
    let mut finished_unconfirmed_dropped_acked = 0;
    if !succeeded.is_empty() {
        match inner.outbox.ack(&succeeded) {
            Ok(()) => {
                for key in &succeeded {
                    state.in_sidecar.remove(key);
                    state.usage_retry.remove(key);
                }
                heartbeats_superseded = superseded_count;
                finished_unconfirmed_dropped_acked = finished_unconfirmed_dropped;
                if finished_unconfirmed_dropped > 0 {
                    super::coord_sync_finish_ack::FINISHED_UNCONFIRMED_DROPPED
                        .fetch_add(finished_unconfirmed_dropped, Ordering::Relaxed);
                }
                if superseded_count > 0 {
                    let total = HEARTBEATS_SUPERSEDED
                        .fetch_add(superseded_count, Ordering::Relaxed)
                        + superseded_count;
                    tracing::debug!(
                        rows = superseded_count,
                        total,
                        "coord_sync: dropped heartbeat rows unsent (superseded by a newer one)"
                    );
                }
                heartbeats_dropped_on_failure = heartbeat_failure_drops.len() as u64;
                for kind in &heartbeat_failure_drops {
                    let slot = heartbeat_drop_kind_slot(kind);
                    HEARTBEATS_DROPPED_ON_FAILURE_BY_KIND[slot].fetch_add(1, Ordering::Relaxed);
                    *heartbeats_dropped_on_failure_by_kind
                        .entry(HEARTBEAT_DROP_KINDS[slot])
                        .or_insert(0) += 1;
                }
                if heartbeats_dropped_on_failure > 0 {
                    let total = HEARTBEATS_DROPPED_ON_FAILURE
                        .fetch_add(heartbeats_dropped_on_failure, Ordering::Relaxed)
                        + heartbeats_dropped_on_failure;
                    tracing::debug!(
                        rows = heartbeats_dropped_on_failure,
                        total,
                        by_kind = ?heartbeats_dropped_on_failure_by_kind,
                        "coord_sync: dropped heartbeat rows after a failed push"
                    );
                }
                for fate in operator_input_fates {
                    crate::terminal::operator_input::note_delivery(fate);
                }
            }
            Err(e) => tracing::warn!(error = %e, "coord_sync: ack write failed"),
        }
    }
    if answered {
        inner.has_been_online.store(true, Ordering::Relaxed);
    }
    if took_any {
        // `lastAckAt` is "a row coord accepted", never a bare answer.
        note_outbox_ack();
    }

    // Health snapshot: what is still undelivered after this tick.
    let acked: HashSet<(Uuid, i64)> = succeeded.iter().copied().collect();
    let remaining: Vec<&DateTime<Utc>> = pending_meta
        .iter()
        .filter(|(k, _, _)| !acked.contains(k))
        .map(|(_, at, _)| at)
        .collect();
    let reports: Vec<(Uuid, DateTime<Utc>)> = pending_meta
        .iter()
        .filter(|(k, _, is_report)| *is_report && !acked.contains(k))
        .map(|((lane, _), at, _)| (*lane, *at))
        .collect();
    let report_lanes: HashSet<Uuid> = reports.iter().map(|(lane, _)| *lane).collect();
    state
        .attempted_reports
        .retain(|lane| report_lanes.contains(lane));
    let dispatch_reports = dispatch_report_health(reports, &state.attempted_reports);
    let retrying = state.retry.len() as u64;
    let quarantined = state.quarantined.len() as u64;
    let total_budget_stops = state.budget_stops;
    with_outbox_health(|h| {
        h.observed_at = Some(Utc::now());
        h.pending = remaining.len() as u64;
        h.oldest_unacked_at = remaining.iter().min().map(|at| **at);
        h.retrying_sessions = retrying;
        h.quarantined_sessions = quarantined;
        snapshot_heartbeat_drops(h);
        snapshot_dispatch_reports(h, dispatch_reports);
        h.tick_budget_stops = total_budget_stops;
        h.finished_unconfirmed =
            super::coord_sync_finish_ack::FINISHED_UNCONFIRMED_DROPPED.load(Ordering::Relaxed);
    });

    TickResult {
        // An outage is a failure that TRIPPED the abort (a fresh failure, or
        // one with no coord-taken row since the last) while coord took
        // nothing. A lone session failing on its own row does not trip it, so
        // it can no longer push the whole loop into the 60 s backoff and
        // delay every healthy row behind it.
        outage: (abort.all.load(Ordering::Relaxed) || abort.reports.load(Ordering::Relaxed))
            && !answered
            && had_transport_error,
        idle: false,
        ran_any,
        heartbeats_superseded,
        heartbeats_dropped_on_failure,
        heartbeats_dropped_on_failure_by_kind,
        finished_unconfirmed_dropped: finished_unconfirmed_dropped_acked,
        dispatch_reports,
        budget_stops,
    }
}

async fn run_drain_loop(inner: Arc<CoordSyncInner>) {
    tracing::info!(
        coord_url = %inner.coord_url,
        "coord_sync: drain loop starting"
    );
    let mut backoff = TICK_BUSY;
    let mut state = DrainState::default();
    loop {
        let tick = drain_tick(&inner, &mut state).await;
        if tick.idle {
            backoff = TICK_BUSY;
            tokio::time::sleep(TICK_IDLE).await;
        } else if tick.outage {
            tokio::time::sleep(backoff).await;
            backoff = std::cmp::min(backoff * 2, MAX_BACKOFF);
        } else if !tick.ran_any {
            // Every pending session is sitting out its own backoff: nothing
            // happened, so nothing is learned — keep the outage backoff where
            // it is rather than resetting it to the busy cadence.
            tokio::time::sleep(std::cmp::max(backoff, TICK_BUSY)).await;
        } else {
            backoff = TICK_BUSY;
            tokio::time::sleep(TICK_BUSY).await;
        }
    }
}

/// Stamp `finish_synced` back onto the local record once coord has ACKed a
/// `finished` row. A record whose payload carries no `claude_session_id` (none
/// is written without one) is skipped rather than guessed at.
fn notify_finished_ack(inner: &CoordSyncInner, rec: &OutboxRecord) {
    if rec.event_kind != SessionEventKind::Finished.as_str() {
        return;
    }
    let Some(obs) = inner.finished_ack_observer.get() else {
        return;
    };
    match rec
        .payload
        .get("claude_session_id")
        .and_then(|v| v.as_str())
    {
        Some(csid) => (obs.0)(
            csid,
            rec.payload.get("finished_at").and_then(|v| v.as_i64()),
            rec.session_id,
        ),
        None => tracing::warn!(
            session = %rec.session_id,
            seq = rec.seq,
            "coord_sync: finished record ACKed without a claude_session_id — cannot mark synced"
        ),
    }
}

/// Hand a `finished` row the drain ACK-drops unstamped (the unconfirmed
/// bound) to the finished-unconfirmed observer, with the coord row it was sent
/// to.
fn notify_finished_unconfirmed(inner: &CoordSyncInner, rec: &OutboxRecord) {
    let Some(obs) = inner.finished_unconfirmed_observer.get() else {
        return;
    };
    if let Some(csid) = rec
        .payload
        .get("claude_session_id")
        .and_then(|v| v.as_str())
    {
        (obs.0)(
            csid,
            rec.payload.get("finished_at").and_then(|v| v.as_i64()),
            rec.session_id,
        );
    }
}

#[derive(Debug)]
enum PushOutcome {
    /// Coord accepted the row (2xx).
    Acked,
    /// Coord answered an `operator_input` row with a 2xx, and its body said
    /// this about the row. Counted by `drain_tick` once the outbox ACK lands,
    /// so a row re-pushed after a failed ACK is never counted twice.
    AckedOperatorInput(crate::terminal::operator_input::Delivery),
    /// Coord returned 409 on `POST /sessions` — a peer holds the row.
    /// The runner flips the session to `PendingResolution` and surfaces
    /// the conflict to the frontend.
    Conflict { row: Option<JsonValue> },
    /// Network / 5xx / timeout — or a 429 on a kind that retries one
    /// (`output_chunk`, the lifecycle kinds). Re-try on the session's backoff.
    Transport(String),
    /// 4xx (other than 409) — coord refuses this payload permanently.
    /// ACK locally so the queue moves forward.
    PermanentFailure(String),
    /// coord answered `409 harness_session_already_bound` to a re-key
    /// `state_change` — another ACTIVE row on the device holds the id. The row
    /// is ACK-dropped (left queued it would block the session forever) but it
    /// is NOT a success: the refusal is recorded in the re-key ledger, from
    /// which the seam restores the local record and a later tick re-queues.
    Refused(String),
}

/// The credential scope one outbox row is pushed under: the record's own
/// resolved tenant ([`record_session_tenant`]) for every kind, EXCEPT a
/// `spawn_failed_report`, which always presents [`TenantScope::Device`].
///
/// Why that kind differs (plan
/// `2026-11-14-coord-spawn-admission-uses-the-runners-own-launch-ceiling`
/// Phase 6): it rides a synthetic per-agent lane that no session registry
/// knows, so its record scope is [`TenantScope::Unresolved`] — which sends NO
/// bearer on a multi-bound device. coord's `post_spawn_failed` never 401s; it
/// classes a report without a paired device token as UNVERIFIED, abandons
/// only an allocation still `allocated`, and does NOT retire the
/// `deferred_load` dispatch marker — while still answering 200, so the drain
/// would Ack a report that did half its job. The live POST
/// (`agent_runtime::post_spawn_failed`) presents `attach_device_auth`, i.e.
/// `TenantScope::Device`, and the route keys the row by the path `agent_id`
/// and persists no tenant — exactly the shape `Device` names. The replay must
/// present the same credential.
///
/// A `launch_consumed_ack` (plan
/// `2026-11-30-an-escalate-review-dispatch-that-never-starts-leaves-an-author-finished-pr-unlanded`
/// Phase 1.3) rides the same kind of synthetic per-agent lane and its live POST
/// presents the same `attach_device_auth`; coord checks the bearer's DEVICE
/// against the ledger row's target device, so it too must replay as `Device`.
fn push_credential_scope(kind: &str, record_scope: TenantScope) -> TenantScope {
    if kind == SessionEventKind::SpawnFailedReport.as_str()
        || kind == SessionEventKind::LaunchConsumedAck.as_str()
    {
        TenantScope::Device
    } else {
        record_scope
    }
}

/// coord's `SessionError` code for a PATCH re-key onto a harness id another
/// ACTIVE row on the device and tenant holds (qontinui-coord `sessions.rs`).
const HARNESS_SESSION_ALREADY_BOUND: &str = "harness_session_already_bound";

/// The harness id a re-key `state_change` carries, if this row is one.
fn rekey_id(rec: &OutboxRecord) -> Option<&str> {
    if rec.event_kind != SessionEventKind::StateChange.as_str() {
        return None;
    }
    rec.payload
        .get("claude_code_session_id")
        .and_then(JsonValue::as_str)
}

/// Report a re-key coord declined to the ledger, which the seam reads to restore
/// the local record.
fn note_rekey_declined(
    inner: &CoordSyncInner,
    rec: &OutboxRecord,
    id: &str,
    kind: super::coord_identity::DeclineKind,
) {
    use super::coord_identity::{DeclineKind, RekeySource};
    let Some(source) = RekeySource::from_payload(&rec.payload) else {
        return;
    };
    let previous = rec
        .payload
        .get("rekey_previous")
        .and_then(JsonValue::as_str)
        .map(str::to_string);
    match kind {
        DeclineKind::AlreadyBound => {
            inner
                .rekeys
                .note_refused(rec.session_id, id, previous, source)
        }
        DeclineKind::Rejected => inner
            .rekeys
            .note_rejected(rec.session_id, id, previous, source),
    }
}

/// coord's `{error, detail}` refusal body → its `error` code.
fn refusal_error_code(body: &str) -> Option<String> {
    serde_json::from_str::<JsonValue>(body)
        .ok()?
        .get("error")?
        .as_str()
        .map(str::to_string)
}

async fn push_record(inner: &Arc<CoordSyncInner>, rec: &OutboxRecord) -> PushOutcome {
    let base = inner.coord_url.trim_end_matches('/');
    let kind = rec.event_kind.as_str();

    // Phase 8b (plan 2026-07-02-session-scoped-multi-tenant-device-binding
    // §D4) — per-session credential selection: every push presents the
    // OWNING SESSION's device-JWT slot.
    //
    // Phase 5 of `2026-08-29-runner-work-scoped-writes-default-tenant-credential`
    // typed the unknown arm. Every outbox record belongs to a session, so an
    // unknown tenant here (pre-8b rows, registry gone after a restart, a
    // session stamped before any default existed) is a resolution FAILURE, not
    // "this route has no tenant" — `TenantScope::Unresolved`. That keeps the
    // default slot on a single-bound device, byte-identical to the old
    // behaviour, and degrades to unauthenticated on a multi-bound one instead
    // of filing another tenant's session row.
    let scope = push_credential_scope(kind, record_session_tenant(inner, rec));

    // The last line of the per-tenant egress switches for BOTH session-output
    // streams (plan 2026-10-10-spec-front-end-phase-9-generic-boundary,
    // Phase 7): a chunk queued before a flip to `off` is ACKed and DROPPED —
    // counted, never held — so the backlog does not leave afterwards and a
    // later flip to `on` does not release it either. Evaluated in the OWNING
    // session's tenant scope, the same tenant whose credential the push uses.
    if kind == "output_chunk" {
        if let Some(flow) = output_chunk_egress_refusal(&rec.payload, scope.into()) {
            OUTPUT_CHUNKS_DROPPED_EGRESS_OFF.fetch_add(1, Ordering::Relaxed);
            tracing::debug!(
                session = %rec.session_id,
                seq = rec.seq,
                flow = flow.key(),
                "coord_sync: output chunk refused by the egress switch — ACK-and-drop"
            );
            return PushOutcome::Acked;
        }
    }

    // Whether the `session_run` arm's request carried a bearer — a 401 is a
    // credential WAIT only when one was presented (W1).
    let mut session_run_authed = false;
    let result = match kind {
        "started" => {
            // POST /sessions with the full create body. The runner
            // already stamped the row's id + intent into the payload at
            // session start; we just forward it.
            //
            // The body's declared tenant is GATED by the same scope that
            // selects the bearer (`gate_create_body_tenant`), so a body never
            // names a tenant this request cannot authenticate as. It does NOT
            // fail closed: deferring `started` sets the shared abort flag for
            // every other session's chain and never clears on a runner holding
            // no binding for the tenant, so an unpresentable tenant is sent as
            // coord's nil resolve-server-side signal instead.
            let mut body = rebuild_create_body(rec);
            // ONE effective scope for both halves: the bearer is attached with
            // the very scope the declaration was judged against.
            let effective = gate_create_body_tenant(
                &mut body,
                scope,
                &inner.binding_check,
                crate::auth::device_binding_count(),
            );
            let url = format!("{base}/sessions");
            crate::auth::attach_device_auth_for(inner.http.post(&url).json(&body), effective)
                .send()
                .await
        }
        "heartbeat" => {
            let url = format!("{base}/sessions/{}", rec.session_id);
            let body = json!({ "heartbeat": true });
            crate::auth::attach_device_auth_for(inner.http.patch(&url).json(&body), scope)
                .send()
                .await
        }
        "state_change" => {
            let url = format!("{base}/sessions/{}", rec.session_id);
            // The payload carries whatever fields the runner changed —
            // forward the subset coord understands.
            let body = state_change_body(&rec.payload);
            crate::auth::attach_device_auth_for(inner.http.patch(&url).json(&body), scope)
                .send()
                .await
        }
        "closed" => {
            // PATCH, not DELETE — see the module's wire mapping: coord's
            // `DELETE /sessions/:id` is operator-admin only and 401s a device
            // JWT, while a PATCH into `closed` runs coord's `finalize_close`
            // once the companion qontinui-coord change (same plan, Phase 3)
            // is deployed.
            let url = format!("{base}/sessions/{}", rec.session_id);
            let body = closed_body();
            crate::auth::attach_device_auth_for(inner.http.patch(&url).json(&body), scope)
                .send()
                .await
        }
        "claim_stolen" => {
            let url = format!("{base}/sessions/{}/steal", rec.session_id);
            let body = steal_body(rec);
            crate::auth::attach_device_auth_for(inner.http.post(&url).json(&body), scope)
                .send()
                .await
        }
        "progress" => {
            // Work-progress report (plan
            // 2026-06-25-session-progress-reporting-and-agent-session-linkage.md).
            // PATCH /sessions/:id {progress:{…}} advances
            // coord.sessions.last_progress_at on a work-activity boundary —
            // orthogonal to the {heartbeat:true} liveness PATCH above. Coord
            // stamps last_progress_at=now() when the body omits it.
            let url = format!("{base}/sessions/{}", rec.session_id);
            let body = progress_body(&rec.payload);
            crate::auth::attach_device_auth_for(inner.http.patch(&url).json(&body), scope)
                .send()
                .await
        }
        "finished" => {
            // Session FINISHED marker (plan
            // 2026-09-01-session-finished-marker-and-unfinished-resume, Phase 2).
            // Rides the SAME PATCH /sessions/:id door as "progress" above, and
            // that choice is load-bearing: the target session is the URL PATH,
            // so this rung cannot hit the trap that makes an omitted
            // `claude_code_session_id` on `coord_report_status` land the write
            // on whichever of this DEVICE's sessions started most recently —
            // i.e. usually a peer's, on a box running many sessions.
            //
            // `session_status = "finished"` gates prompting on coord's work axis.
            // On a row that has started, one door moves it off: `run_progress_advance`,
            // for an attributable report (a revival, or `/finish-session --undo`).
            //
            // The body also carries the mark's own time as `last_progress_at`
            // (see `finished_body`), so coord stamps the finish at the instant
            // the runner DECLARED it, not whenever this outbox row drained.
            let url = format!("{base}/sessions/{}", rec.session_id);
            let body = finished_body(&rec.payload);
            crate::auth::attach_device_auth_for(inner.http.patch(&url).json(&body), scope)
                .send()
                .await
        }
        "helper_task_created" => {
            // Helper Task Queue (plan 2026-06-29-helper-task-queue, Phase 1.3).
            // The payload is the full CreateHelperTaskRequest body recorded by
            // HelperTaskRegistrar — forward it verbatim. Phase 8b: this is a
            // SESSION-scoped data-plane push (the helper task is created by an
            // owning session), so it presents that session's device-JWT slot
            // via `attach_device_auth_for(scope)` like every other
            // per-session arm above — an `Unresolved` scope keeps the default
            // slot on a single-bound device, byte-identical to the pre-8b bare
            // `attach_device_auth`.
            // Responses take the dedicated best-effort path in
            // `helper_task_outcome` (201 provenance capture, the
            // `helper_task_queue_unavailable` 503 drop, bounded retry for
            // everything else).
            let url = format!("{base}/coord/helper-tasks");
            crate::auth::attach_device_auth_for(inner.http.post(&url).json(&rec.payload), scope)
                .send()
                .await
        }
        "gate_registration" => {
            // Closeout gate registration (plan
            // 2026-08-28-closeout-has-no-durable-store-when-the-runner-is-offline,
            // Phase 2). POST /coord/work-units/:slug/register-gate with the
            // register-gate body rebuilt from the payload; the slug rides IN
            // the payload because it is a PATH segment, not a body field.
            // A payload with no usable slug can never succeed — fail it
            // permanently here rather than burning the retry budget on a URL
            // that cannot be built.
            let slug = match gate_registration_slug(&rec.payload) {
                Some(s) => s,
                None => {
                    return PushOutcome::PermanentFailure(
                        "gate_registration payload carries no usable `work_unit_slug` \
                         (absent, empty, or containing a path separator) — the \
                         register-gate URL cannot be built"
                            .to_string(),
                    )
                }
            };
            let url = format!("{base}/coord/work-units/{slug}/register-gate");
            let body = gate_registration_body(&rec.payload);
            let mut rb =
                crate::auth::attach_device_auth_for(inner.http.post(&url).json(&body), scope);
            // The author the live forward would have sent, recorded by the
            // write forwarder when it spooled the row. coord's
            // `register_unit_gate` stamps it only if `session_on_device` binds
            // it to this device — closed or not, deliberately, so a session
            // reaped while still running keeps its provenance — and otherwise
            // records NULL. It never refuses the gate over this header, so a
            // replay cannot be lost to it.
            rb = with_gate_caller_session(rb, &rec.payload);
            rb.send().await
        }
        "finding_posted" => {
            // Closeout finding (same plan/phase). POST /coord/agent-findings
            // with the payload forwarded VERBATIM — coord's `PostFindingBody`
            // is `deny_unknown_fields` and rejects the three identity fields
            // BY NAME, so there is nothing here to reshape: either the
            // producer recorded a valid body or coord answers 400, which the
            // generic arm below turns into an Ack-drop (a retry could never
            // fix a body the queue cannot edit).
            let url = format!("{base}/coord/agent-findings");
            crate::auth::attach_device_auth_for(inner.http.post(&url).json(&rec.payload), scope)
                .send()
                .await
        }
        "operator_touch" => {
            // Operator-touch observation (plan
            // 2026-08-27-operator-touch-observation-runner-emitter, Phase B2,
            // targeting the coord write route Phase B1 shipped as
            // qontinui-coord#2288). POST /coord/sessions/operator-touch with
            // the payload forwarded VERBATIM — built by
            // crate::session::operator_touch, which already derived the
            // idempotency key coord's write boundary requires. coord ignores
            // any `tenant_id` in the body (it comes from the device JWT), so
            // there is nothing here to reshape.
            //
            // ⚠️ THIS ARM IS LOAD-BEARING, same hazard as
            // "coord-transport-rung" above: without it the kind falls to the
            // `other` catch-all below, which ACKs and DROPS at debug level —
            // written durably, drained, silently discarded, acked as
            // delivered — and the plan's whole premise (a fleet-wide count of
            // how often an agent stops short) would read a clean, wrong zero.
            // See `every_session_outbox_kind_has_a_dispatch_arm` and
            // `operator_touch_posts_to_the_dedicated_route`.
            let url = format!("{base}/coord/sessions/operator-touch");
            crate::auth::attach_device_auth_for(inner.http.post(&url).json(&rec.payload), scope)
                .send()
                .await
        }
        "operator_touch_close" => {
            // Operator-touch CLOSE (plan 2026-10-05-operator-touch-close-path,
            // Phase 3). POST /coord/sessions/operator-touch/close with
            // `{touch, resolution, close_actor_class?, observed_wait_ms?}`.
            // The body is built HERE, not by the producer, because
            // `observed_wait_ms` is this row's own `recorded_at` minus the
            // open's (plan D3) — only the drained row knows the former. The
            // close carries its full open (plan D1), so coord inserts the
            // open and the close in one transaction; a `touch_not_found` 200
            // is acked like any 2xx and never retried. Same device-JWT auth
            // as the open's arm above.
            //
            // ⚠️ LOAD-BEARING, same hazard as "operator_touch": without this
            // arm the kind falls to the `other` catch-all and every close is
            // ACKed and DROPPED. See
            // `every_session_outbox_kind_has_a_dispatch_arm` and
            // `drain_pushes_operator_touch_close_to_the_dedicated_route`.
            let Some(body) =
                crate::session::operator_touch_close::close_body(&rec.payload, rec.recorded_at)
            else {
                return PushOutcome::PermanentFailure(
                    "operator_touch_close payload carries no open `touch` of a kind the \
                     runner closes, or no `resolution` — the close body cannot be built"
                        .to_string(),
                );
            };
            let url = format!("{base}/coord/sessions/operator-touch/close");
            crate::auth::attach_device_auth_for(inner.http.post(&url).json(&body), scope)
                .send()
                .await
        }
        "spawn_failed_report" => {
            // A `spawn-failed` report the live POST could not deliver (plan
            // 2026-11-14-coord-spawn-admission-uses-the-runners-own-launch-ceiling,
            // Phase 6). POST /agents/:agent_id/spawn-failed with the body the
            // live POST would have sent. `scope` here is `TenantScope::Device`
            // (see `push_credential_scope`): the lane is synthetic, so the
            // record's own resolution would be `Unresolved`, which sends NO
            // bearer on a multi-bound device — and coord then treats the
            // report as unverified and never retires the deferred_load marker,
            // while still answering 200. The generic arms below settle it: 2xx
            // Ack, 4xx PermanentFailure (Ack-drop), transport / 5xx retry on
            // this lane's backoff.
            let Some((agent_id, body)) = super::spawn_report_spool::replay_target(&rec.payload)
            else {
                return PushOutcome::PermanentFailure(
                    "spawn_failed_report payload carries no parseable `agent_id` — the \
                     spawn-failed URL cannot be built"
                        .to_string(),
                );
            };
            let url = format!("{base}/agents/{agent_id}/spawn-failed");
            crate::auth::attach_device_auth_for(inner.http.post(&url).json(&body), scope)
                .send()
                .await
        }
        "launch_consumed_ack" => {
            // A launch-ledger `consumed` ack the live POST could not deliver
            // (plan 2026-11-30-an-escalate-review-dispatch-that-never-starts-leaves-an-author-finished-pr-unlanded
            // Phase 1.3). POST /coord/agents/launches/:agent_id/consumed with
            // `{}` under the device credential (see `push_credential_scope`).
            // Classed by `classify_consumed_response`, the same rule the live
            // POST uses, and settled HERE rather than by the generic ladder
            // below: 2xx Ack (a 2xx `already_refused` is a supersession, also
            // acked); 404/409/422 and a 403 naming `not_target_device` are
            // coord's verdict (Ack-drop: an older coord's 404 has no row to
            // close); any other 401/403, 408, 429, 5xx and transport failures
            // retry on this lane's backoff.
            let Some(agent_id) = super::launch_consumed_spool::replay_agent(&rec.payload) else {
                return PushOutcome::PermanentFailure(
                    "launch_consumed_ack payload carries no parseable `agent_id`".to_string(),
                );
            };
            let url = format!("{base}/coord/agents/launches/{agent_id}/consumed");
            let sent = crate::auth::attach_device_auth_for(
                inner.http.post(&url).json(&serde_json::json!({})),
                scope,
            )
            .send()
            .await;
            return match sent {
                Ok(resp) => {
                    let status = resp.status();
                    let body = resp.text().await.unwrap_or_default();
                    use super::launch_consumed_spool::{classify_consumed_response, ConsumedClass};
                    match classify_consumed_response(Some(status.as_u16()), &body) {
                        ConsumedClass::Delivered => PushOutcome::Acked,
                        // coord superseded the launch before this replayed ack
                        // reached it. Nothing to retry. If THIS process still
                        // holds a live registration for the agent, the hook
                        // stops it; an agent started by an earlier process, or
                        // whose run already ended, has nothing here to stop.
                        ConsumedClass::Superseded => {
                            let stopped = crate::agent_runtime::on_spooled_ack_superseded(agent_id);
                            tracing::warn!(
                                %agent_id,
                                stopped,
                                "coord_sync: replayed launch consumed ack answered already_refused (coord superseded the launch)"
                            );
                            PushOutcome::Acked
                        }
                        ConsumedClass::Verdict => {
                            PushOutcome::PermanentFailure(format!("{status}: consumed refused"))
                        }
                        ConsumedClass::Retry => PushOutcome::Transport(format!("{status}")),
                    }
                }
                Err(e) => PushOutcome::Transport(transport_error(&e)),
            };
        }
        "gate_continuation_outcome" => {
            // A gate continuation's consume OUTCOME (plan
            // 2026-10-29-a-gate-continuation-spawned-through-a-claim-error-never-records-its-consume,
            // Phase 2). The row is written AHEAD of every durable outcome post
            // and ACKed by that post's direct answer or, failing that, here. POST /coord/gates/{gate_id}/continuation-consumed with
            // the OUTCOME-shape body, under the DEVICE credential (the lane is
            // synthetic, so `scope` above is `Unresolved` and is not used).
            //
            // ⚠️ THIS ARM IS LOAD-BEARING. On the SpawnDespiteClaimError path
            // the queued `spawned` is the ONLY record of the consume; without
            // the arm the `other` catch-all would ACK and drop it and coord
            // would later expire live work as never-run. Not best-effort, and
            // exempt from the serving-failure quarantine
            // (`is_quarantine_exempt_kind`).
            return match super::continuation_outcome_outbox::push(&inner.http, base, rec).await {
                super::continuation_outcome_outbox::ReplayVerdict::Acked => PushOutcome::Acked,
                super::continuation_outcome_outbox::ReplayVerdict::Retry(e) => {
                    PushOutcome::Transport(e)
                }
                super::continuation_outcome_outbox::ReplayVerdict::Drop(e) => {
                    PushOutcome::PermanentFailure(e)
                }
            };
        }
        "operator_input" => {
            // The payload `crate::terminal::operator_input` built, sent
            // VERBATIM: it carries the idempotency key and the harness session
            // id coord attributes the row by; coord takes tenant and device
            // from the JWT. Best-effort: a 422 is ACK-dropped, never blocking
            // lifecycle rows. coord fails OPEN, so the 2xx ladder reads its
            // `recorded` answer.
            //
            // ⚠️ LOAD-BEARING, as "operator_touch" above: without this arm the
            // kind falls to the catch-all and is ACK-dropped, and every
            // operator-hour reads a clean, wrong zero
            // (`every_session_outbox_kind_has_a_dispatch_arm`).
            let url = format!("{base}/coord/sessions/operator-input");
            crate::auth::attach_device_auth_for(inner.http.post(&url).json(&rec.payload), scope)
                .send()
                .await
        }
        "agent_notification" => {
            // Sensitive-action notification (plan
            // 2026-09-18-notifications-are-agent-actions-and-alerts-are-agent-work,
            // Phase 9). POST /coord/agent-notifications with the payload
            // forwarded verbatim — it IS the body. Its own function because a
            // 400 naming the `undo` field earns exactly one retry without it.
            return agent_notification_push(inner, rec, scope, base).await;
        }
        "commit_report" => {
            // Commit ↔ session lineage push-report (plan
            // 2026-06-07-coord-commit-session-lineage.md, Population path 2).
            // Body is the payload verbatim ({repo, branch, shas}); coord
            // resolves the session server-side from (repo, branch). Tenant
            // comes from the X-Qontinui-Tenant-Id header (post_device_register
            // posture) — Phase 8b: the OWNING SESSION's binding wins; the
            // machine.json default only backfills an `Unresolved` session, and
            // only through `or_device_default`: on a single-bound device, and
            // only when this device can present the default's credential. The
            // raw pin used to backfill here, which on a multi-bound device (no
            // bearer is sent for `Unresolved`) or for an unbacked pin sent an
            // UNAUTHENTICATED report naming a tenant in its header —
            // `/coord/commits/report` is on coord's anonymous-mutating census.
            let url = format!("{base}/coord/commits/report");
            let scope = commit_report_scope(
                scope,
                || crate::session::tenant_pin::resolve_tenant_pin().pinned(),
                crate::auth::device_binding_count,
                &crate::auth::device_holds_usable_binding,
            );
            let mut rb = crate::auth::attach_device_auth_for(
                inner.http.post(&url).json(&rec.payload),
                scope,
            );
            if let Some(tid) = scope.declared_tenant() {
                rb = rb.header("X-Qontinui-Tenant-Id", tid.to_string());
            }
            rb.send().await
        }
        "output_chunk" => {
            // Transcript/output chunk (plan
            // 2026-07-09-runner-session-history-cloud-sync §3.2). POST
            // /sessions/:id/output {chunk_offset, payload_b64, stream}.
            // Unlike the lossy live PTY pipe (`output_pipe.rs`, direct POST,
            // drops on 429/5xx), these chunks ride the outbox for
            // at-least-once delivery — coord's warm tier is idempotent on
            // (session_id, stream, chunk_offset), so a replay is a no-op.
            let url = format!("{base}/sessions/{}/output", rec.session_id);
            let body = output_chunk_body(&rec.payload);
            crate::auth::attach_device_auth_for(inner.http.post(&url).json(&body), scope)
                .send()
                .await
        }
        "restore-record" => {
            // Restore-registry mirror (plan
            // 2026-07-09-runner-session-history-cloud-sync §3.4, Phase 4).
            // POST /sessions/:id/events {seq, event_kind, payload} — coord's
            // session-events ingest stores event_kind verbatim in
            // coord.session_events, idempotent on (session_id, seq), so the
            // outbox can replay freely. The payload is the binding
            // {provider, authoritative_session_id, cwd, launch_command,
            // restore_tier, machine_id} contract the web UI reads.
            let url = format!("{base}/sessions/{}/events", rec.session_id);
            let body = json!({
                "seq": rec.seq,
                "event_kind": rec.event_kind,
                "payload": rec.payload,
            });
            crate::auth::attach_device_auth_for(inner.http.post(&url).json(&body), scope)
                .send()
                .await
        }
        "coord-transport-rung" => {
            // WHICH transport rung carried one coord call (plan
            // 2026-09-07-no-per-session-record-of-which-transport-rung-carried-
            // a-coord-read, Phase 1). Same ingest and same body shape as
            // "restore-record" above: POST /sessions/:id/events
            // {seq, event_kind, payload}, which stores event_kind verbatim in
            // coord.session_events and is idempotent on (session_id, seq), so
            // the outbox may replay freely.
            //
            // ⚠️ THIS ARM IS LOAD-BEARING. Without it the kind falls to the
            // `other` catch-all below, which ACKs and DROPS at debug level:
            // the row would be written durably, drained, silently discarded
            // and acked as delivered, and
            // success_metric/coord-mcp-first-rung-reachability would read a
            // clean zero with nothing erroring anywhere. That is the exact
            // failure the phase exists to prevent — see
            // `drain_pushes_coord_transport_rung_to_events_endpoint`, which
            // fails if this arm is removed.
            let url = format!("{base}/sessions/{}/events", rec.session_id);
            let body = json!({
                "seq": rec.seq,
                "event_kind": rec.event_kind,
                "payload": rec.payload,
            });
            crate::auth::attach_device_auth_for(inner.http.post(&url).json(&body), scope)
                .send()
                .await
        }
        "session_run" => {
            // Session RUN ledger (plan
            // 2026-10-23-session-duration-by-work-type-and-per-device-session-load,
            // Phase 4). POST /coord/session-runs with `payload.body` forwarded
            // verbatim — NOT the session-events ingest. Coord upserts on
            // (tenant, claude_code_session_id, run_seq), so the outbox may
            // replay freely. `payload.tenant_id` selected `scope` above and is
            // not part of the body.
            //
            // ⚠️ THIS ARM IS LOAD-BEARING, same hazard as
            // "coord-transport-rung": without it the kind falls to the `other`
            // catch-all below, which ACKs and DROPS at debug level, and the
            // run ledger would read a clean, wrong zero. See
            // `every_session_outbox_kind_has_a_dispatch_arm` and
            // `session_run_posts_its_body_to_the_session_runs_route`.
            let url = format!(
                "{base}{}",
                crate::session::run_record_emitter::SESSION_RUNS_ROUTE
            );
            let body = rec.payload.get("body").cloned().unwrap_or(JsonValue::Null);
            match crate::auth::attach_device_auth_for(inner.http.post(&url).json(&body), scope)
                .build()
            {
                Ok(req) => {
                    session_run_authed = req.headers().contains_key(reqwest::header::AUTHORIZATION);
                    inner.http.execute(req).await
                }
                Err(e) => Err(e),
            }
        }
        "usage_totals" => {
            // CUMULATIVE token totals per model (plan
            // 2026-10-09-kpi-telemetry-and-dashboards, Phase 1). POST
            // /coord/sessions/{claude_code_session_id}/usage {models:[…]} —
            // an idempotent upsert per (session, model), so a replay is a
            // no-op. The path key is the Claude Code session id the payload
            // carries, NOT `rec.session_id` (the coord `sessions.id` lane).
            //
            // ⚠️ THIS ARM IS LOAD-BEARING: without it the kind falls to the
            // catch-all below, which ACKs and drops silently, and the usage
            // KPI would read a clean zero. See
            // `every_session_outbox_kind_has_a_dispatch_arm`.
            let (csid, body) = match usage_totals_request(&rec.payload) {
                Ok(req) => req,
                Err(reason) => {
                    tracing::warn!(
                        session = %rec.session_id,
                        seq = rec.seq,
                        %reason,
                        "coord_sync: usage_totals row cannot be addressed — dropping"
                    );
                    return PushOutcome::Acked;
                }
            };
            let url = format!("{base}/coord/sessions/{csid}/usage");
            crate::auth::attach_device_auth_for(inner.http.post(&url).json(&body), scope)
                .send()
                .await
        }
        "lifecycle_event" => {
            // What the closer decided about a finished session (plan
            // 2026-12-23-finished-sessions-close-themselves, Phase 4). POST
            // /sessions/:id/lifecycle-events with the recorded `event`
            // VERBATIM: coord refuses any field it does not know, so the
            // credential's `tenant_id` stands beside the event, never in it.
            //
            // ⚠️ LOAD-BEARING: without this arm the kind falls to the
            // catch-all below, which ACKs and drops, and coord could not tell
            // a computer that closes nothing from one that says nothing. See
            // `every_session_outbox_kind_has_a_dispatch_arm`.
            let Some(event) = rec.payload.get("event").filter(|e| e.is_object()) else {
                return PushOutcome::PermanentFailure(
                    "lifecycle_event payload carries no `event` object".to_string(),
                );
            };
            let url = format!("{base}/sessions/{}/lifecycle-events", rec.session_id);
            crate::auth::attach_device_auth_for(inner.http.post(&url).json(event), scope)
                .send()
                .await
        }
        other => {
            // HandoffRequest is Phase 7 — defined now for wire shape, not
            // pushed yet. Quietly ACK so the file doesn't grow.
            tracing::debug!(
                kind = %other,
                "coord_sync: event kind not yet pushed to coord — ACKing"
            );
            return PushOutcome::Acked;
        }
    };

    match result {
        Ok(resp) => {
            if kind == "helper_task_created" {
                return helper_task_outcome(rec, resp).await;
            }
            if kind == "gate_registration" {
                return gate_registration_outcome(inner, rec, resp, scope).await;
            }
            if kind == "finding_posted" {
                return finding_outcome(rec, resp).await;
            }
            if kind == "operator_touch_close" {
                return operator_touch_close_outcome(rec, resp).await;
            }
            let status = resp.status();
            if kind == "output_chunk" && status == StatusCode::TOO_MANY_REQUESTS {
                let detail = resp.text().await.unwrap_or_default();
                if output_chunk_429_is_egress_off(&detail) {
                    // Coord's ingest-side second line of the egress switch
                    // refused it. The runner's own gate above should have
                    // caught it first (a flip coord saw before our next
                    // poll); retrying can never succeed while the switch is
                    // off, so ACK-drop like the quota arm.
                    OUTPUT_CHUNKS_DROPPED_EGRESS_OFF.fetch_add(1, Ordering::Relaxed);
                    tracing::info!(
                        session = %rec.session_id,
                        seq = rec.seq,
                        "coord_sync: output chunk refused by coord's egress switch (429) — dropping"
                    );
                    return PushOutcome::Acked;
                }
                if let Some(reason) = output_chunk_terminal_429_reason(&detail) {
                    // A standing tenant answer (warm quota spent, or
                    // transcript sync turned off), enforced coord-side.
                    // Retrying can't help until the tenant's state changes,
                    // and stalling the batch would head-of-line-block this
                    // session's lifecycle events — ACK-drop with an info
                    // line instead of the error-level PermanentFailure path.
                    // No suppression latch: on a multi-bound device one
                    // tenant's refusal must not silence another's transcript.
                    tracing::info!(
                        session = %rec.session_id,
                        seq = rec.seq,
                        reason,
                        "coord_sync: output chunk refused by coord (429 {reason}) — dropping"
                    );
                    return PushOutcome::Acked;
                }
                // Any other 429 (a proxy or edge rate limit, or a body that
                // is not coord's JSON) is transient — keep the row and
                // retry, same as a 5xx.
                return PushOutcome::Transport(format!("{status}: {detail}"));
            }
            if status.is_success() {
                if kind == "finished" {
                    // A 2xx is not the finish: coord's answer is the row
                    // re-hydrated after the write, and only a row reading
                    // `finished` may stamp `finish_synced` (plan
                    // 2026-11-05-finish-synced-is-stamped-on-a-2xx-that-did-not-
                    // move-session-status, Phase 4). Read here, inside the 2xx
                    // arm, so every non-2xx keeps the ladder below.
                    use super::coord_sync_finish_ack::{
                        finished_ack_verdict, unconfirmed_message, FinishedAck,
                    };
                    let body = resp.text().await.unwrap_or_default();
                    return match finished_ack_verdict(status.as_u16(), &body) {
                        FinishedAck::Observed => PushOutcome::Acked,
                        FinishedAck::Unconfirmed(reason) => {
                            PushOutcome::Transport(unconfirmed_message(status.as_u16(), &reason))
                        }
                        // Unreachable for a 2xx; never a delivery either way.
                        FinishedAck::Refused => {
                            PushOutcome::PermanentFailure(format!("{status}: {}", snippet(&body)))
                        }
                    };
                }
                if kind == "operator_input" {
                    // A 2xx is not a stored row: coord answers 200 with
                    // `recorded: false` for every database outcome it fails
                    // open on. `push_chain_until` decides what each answer costs.
                    let answer = resp.json::<JsonValue>().await.unwrap_or(JsonValue::Null);
                    return PushOutcome::AckedOperatorInput(
                        crate::terminal::operator_input::delivery_of_answer(&answer),
                    );
                }
                if kind == "session_run" {
                    // Coord records a run's end once. A later end that differs
                    // is ignored, and only the answer says so.
                    let answer = resp.json::<JsonValue>().await.unwrap_or(JsonValue::Null);
                    if answer["end_conflict"].as_bool() == Some(true) {
                        SESSION_RUN_CONFLICTS.fetch_add(1, Ordering::Relaxed);
                        tracing::warn!(
                            session = %rec.session_id,
                            seq = rec.seq,
                            "coord_sync: coord already holds another end for this session run and kept it — counted"
                        );
                    }
                    return PushOutcome::Acked;
                }
                drain_body(resp).await;
                // `landed` moves ONLY here — coord accepted the id.
                if let Some(id) = rekey_id(rec) {
                    if let Some(source) =
                        super::coord_identity::RekeySource::from_payload(&rec.payload)
                    {
                        inner.rekeys.note_landed(rec.session_id, id, source);
                    }
                }
                return PushOutcome::Acked;
            }
            if is_usage_totals_kind(kind) {
                return usage_totals_failure_outcome(rec, status, resp).await;
            }
            if kind == "lifecycle_event"
                && status.is_client_error()
                && status != StatusCode::CONFLICT
            {
                let detail = resp.text().await.unwrap_or_default();
                // About this runner's credential or its pace, not about the row:
                // the next try may pass. As for `launch_consumed_ack`.
                if matches!(status.as_u16(), 401 | 403 | 408 | 429) {
                    return PushOutcome::Transport(format!("{status}: {detail}"));
                }
                // Coord does not know the session for this computer and
                // organization, has no such route, or refuses the message. Its
                // count of closed tabs is then short by this one, so it is
                // counted and said.
                let n = LIFECYCLE_EVENTS_DROPPED.fetch_add(1, Ordering::Relaxed) + 1;
                tracing::warn!(
                    session = %rec.session_id,
                    seq = rec.seq,
                    dropped_total = n,
                    phase = rec.payload["event"]["phase"].as_str().unwrap_or("?"),
                    %status,
                    answer = %snippet(&detail),
                    "coord_sync: coord refused what the closer decided about this session, so \
                     it is not recorded there"
                );
                return PushOutcome::Acked;
            }
            if (is_lifecycle_kind(kind) || kind == "session_run")
                && status == StatusCode::TOO_MANY_REQUESTS
            {
                // A rate-limited lifecycle row is coord PACING this runner,
                // not refusing the row. Dropping it would leave coord's
                // session row wrong for good (never created, stuck in a
                // stale state, never closed — so its claim is held until
                // the staleness watcher reaps it — or never marked finished,
                // so coord's work axis keeps reading it as unfinished: coord
                // keeps prompting it, and restart-readiness / the drained
                // wind-down keep counting it as work in flight. The local
                // mark stays `finish_synced: false`, but nothing re-sends it
                // short of a late bind or a re-finish), so keep the row and
                // retry on the session's backoff, like `output_chunk`'s
                // retryable 429 above. Decided HERE rather than in the shared
                // `classify_coord_write_status`, whose closeout-spool caller
                // deliberately keeps 429 permanent. The drain's quarantine
                // accounting reads the `429` prefix as `rate_limited` and never
                // counts it. A `session_run` row is kept the same way: a run's
                // start or end is the only record of that run.
                let detail = resp.text().await.unwrap_or_default();
                return PushOutcome::Transport(format!("{status}: {detail}"));
            }
            if kind == "session_run"
                && matches!(
                    status,
                    StatusCode::NOT_FOUND | StatusCode::METHOD_NOT_ALLOWED
                )
            {
                // A coord build that predates `/coord/session-runs` — the
                // restore-record precedent: best-effort observability, so
                // ACK-drop rather than error-spam the PermanentFailure path.
                // A route-wide fact (every row 404s until coord ships it), so
                // logged on the first drop and every 1000th, with the total;
                // `GET /health` `sessionRuns.drainDropped` carries the count.
                let n = SESSION_RUN_DROPPED_NO_ROUTE.fetch_add(1, Ordering::Relaxed) + 1;
                if n == 1 || n.is_multiple_of(1000) {
                    tracing::info!(
                        dropped_total = n,
                        status = %status,
                        "coord_sync: coord has no /coord/session-runs route — \
                         dropping session run rows (the run ledger under-counts \
                         until coord ships it)"
                    );
                }
                return PushOutcome::Acked;
            }
            if kind == "session_run"
                && status == StatusCode::UNAUTHORIZED
                && !session_run_authed
                && session_run_credential_can_never_resolve(scope)
            {
                // No bearer was presented, and for the ONE cause that cannot
                // change: an unresolved owning tenant on a multi-bound device
                // (the resolver refuses before reading any slot). Every other
                // no-bearer cause — an expired or not-yet-minted device JWT, a
                // slot miss on an unpaired device — can recover, so it takes
                // the bounded credential wait below instead.
                SESSION_RUN_DROPPED_NO_CREDENTIAL.fetch_add(1, Ordering::Relaxed);
                tracing::warn!(
                    session = %rec.session_id,
                    seq = rec.seq,
                    "coord_sync: session run row refused 401 with NO credential presented — dropped, counted"
                );
                return PushOutcome::Acked;
            }
            if kind == "session_run"
                && status == StatusCode::UNAUTHORIZED
                && chrono::Utc::now().signed_duration_since(rec.recorded_at)
                    > chrono::Duration::milliseconds(SESSION_RUN_CREDENTIAL_WAIT_MAX_MS)
            {
                // A credential that has not recovered in a day will not: cap
                // the wait, drop, count.
                SESSION_RUN_DROPPED_CREDENTIAL_WAIT.fetch_add(1, Ordering::Relaxed);
                tracing::warn!(
                    session = %rec.session_id,
                    seq = rec.seq,
                    "coord_sync: session run row still refused 401 after the credential-wait cap — dropped, counted"
                );
                return PushOutcome::Acked;
            }
            if kind == "session_run" && status == StatusCode::UNAUTHORIZED {
                // A 401 is a CREDENTIAL state (an expired or not-yet-minted
                // device JWT), not coord refusing the row's content: keep the
                // row and retry on this lane's backoff, as a lifecycle 429 is
                // — the drain's quarantine accounting never counts it, and the
                // run lane holds only run rows, so nothing else waits on it.
                let detail = resp.text().await.unwrap_or_default();
                return PushOutcome::Transport(format!(
                    "{status} {CREDENTIAL_WAIT_MARK}: {detail}"
                ));
            }
            if matches!(kind, "restore-record" | "coord-transport-rung")
                && matches!(
                    status,
                    StatusCode::NOT_FOUND | StatusCode::METHOD_NOT_ALLOWED
                )
            {
                drain_body(resp).await;
                // Coord build without the session-events ingest route (the
                // coord slice of Phase 4 ships it in parallel), or a
                // `coord.sessions` row that has since been GC'd — the ingest
                // 404s on an unknown :id rather than raising the raw FK
                // violation. Both mirrors are best-effort observability, so
                // drop quietly instead of error-spamming the PermanentFailure
                // path. Note restore-record's emitter debounce map already
                // counted the record as emitted, so an UNCHANGED record will
                // not re-emit until the runner restarts or the record
                // materially changes — acceptable for a mirror whose readers
                // always take the newest event. `coord-transport-rung` has no
                // debounce: it is one row per proxied call, so the next call
                // simply produces the next row.
                if kind == "coord-transport-rung" {
                    // This mirror IS the population of
                    // `success_metric/coord-mcp-first-rung-reachability`, so a
                    // quiet `info` drop is exactly how "40 rows out of 4000
                    // calls" becomes invisible. `warn` instead, and name WHICH
                    // of the two causes it was — they need opposite fixes.
                    //
                    // The two causes get DIFFERENT log cadences, because they
                    // are different KINDS of fact and this kind has no
                    // debounce (one row per proxied call):
                    //
                    //   * 405 is a PROCESS-WIDE, persistent fact — the serving
                    //     coord has no session-events ingest route, so EVERY
                    //     row 405s until that coord slice lands. Warning once
                    //     per call would emit thousands of identical lines and
                    //     dominate the 15 other `warn!` sites in this file,
                    //     burying them in `.dev-logs` — the fleet's first
                    //     debugging surface and what `/review-logs` consumes.
                    //     So: first occurrence, then every 1000th, carrying the
                    //     running total so the under-count stays quantified.
                    //   * 404 is PER-SESSION and should be genuinely rare (a
                    //     lane resolved, but coord does not know that session
                    //     id — a wrong lane, or a GC'd `coord.sessions` row).
                    //     Per-occurrence detail is what makes it diagnosable,
                    //     so it is NOT throttled.
                    //
                    // Both are counted at module level
                    // (`TRANSPORT_RUNG_DROPPED_404` / `_405`) so `GET /health`
                    // `transportRung.drainDropped` carries the totals a log
                    // grep used to be the only way to reach.
                    if status == StatusCode::METHOD_NOT_ALLOWED {
                        let n = TRANSPORT_RUNG_DROPPED_405.fetch_add(1, Ordering::Relaxed) + 1;
                        if n == 1 || n % 1000 == 0 {
                            tracing::warn!(
                                dropped_total = n,
                                kind = %kind,
                                status = %status,
                                "coord_sync: transport-rung rows dropped — coord \
                                 build lacks the session-events ingest route; \
                                 first-rung reachability under-counts"
                            );
                        }
                        return PushOutcome::Acked;
                    }
                    TRANSPORT_RUNG_DROPPED_404.fetch_add(1, Ordering::Relaxed);
                    tracing::warn!(
                        session = %rec.session_id,
                        seq = rec.seq,
                        kind = %kind,
                        status = %status,
                        cause = "coord does not know this session id (404 — wrong \
                                 lane, or the coord.sessions row was GC'd)",
                        "coord_sync: transport-rung row dropped — the first-rung \
                         reachability metric will under-count"
                    );
                    return PushOutcome::Acked;
                }
                tracing::info!(
                    session = %rec.session_id,
                    seq = rec.seq,
                    kind = %kind,
                    status = %status,
                    "coord_sync: session-events ingest unavailable — dropping mirror event"
                );
                return PushOutcome::Acked;
            }
            // A 409 on a run row means nothing to coord's run ledger: it goes
            // on to the shared classifier, which drops and counts it.
            if status == StatusCode::CONFLICT && kind != "session_run" {
                // Plan §Phase 3 conflict-on-acquire. Only POST
                // /sessions carries semantic meaning for 409; for a PATCH
                // (heartbeat, state_change, and `closed`, which is a PATCH
                // into `closed`) it means "row gone or already in target
                // state", which we treat as success (idempotent).
                if kind == "started" {
                    let row = resp.json::<JsonValue>().await.ok();
                    return PushOutcome::Conflict { row };
                }
                // Nor is a 409 on the `finished` PATCH a finish: "row gone"
                // and "already finished" read the same here, and only a row
                // OBSERVED reading `finished` may stamp `finish_synced`. A
                // 409 body that carries the row reading `finished` is
                // observed; anything else is unconfirmed and takes the
                // bounded retry like an unconfirmed 2xx.
                if kind == "finished" {
                    use super::coord_sync_finish_ack::{
                        finished_ack_verdict, unconfirmed_message, FinishedAck,
                    };
                    // coord ANSWERED (409); a body that cannot be read did
                    // not show the row finished, so it takes the same bounded
                    // unconfirmed arm — never a network-class transport fault.
                    let body = match resp.text().await {
                        Ok(body) => body,
                        Err(e) => {
                            return PushOutcome::Transport(unconfirmed_message(
                                status.as_u16(),
                                &format!(
                                    "a 409 answer whose body could not be read: {}",
                                    transport_error(&e)
                                ),
                            ))
                        }
                    };
                    // Judge the BODY as a row: the status is already known.
                    return match finished_ack_verdict(200, &body) {
                        FinishedAck::Observed => PushOutcome::Acked,
                        FinishedAck::Unconfirmed(reason) => {
                            PushOutcome::Transport(unconfirmed_message(
                                status.as_u16(),
                                &format!("a 409 answer: {reason}"),
                            ))
                        }
                        // Unreachable for the 200 judged above.
                        FinishedAck::Refused => PushOutcome::Transport(unconfirmed_message(
                            status.as_u16(),
                            "a 409 answer",
                        )),
                    };
                }
                // Except a re-key: acking a 409 as success voided the re-key
                // silently while the local record claimed it. coord's refusal
                // that another active row holds the id is its own outcome; any
                // other 409 on a re-key still did not apply it, so the ledger
                // hears about it and the row keeps the idempotent ack. A
                // plain-state 409 is unaffected. An unreadable body says nothing
                // about what coord refused, so that row is retried.
                if let Some(id) = rekey_id(rec) {
                    let body = match resp.text().await {
                        Ok(body) => body,
                        Err(e) => return PushOutcome::Transport(transport_error(&e)),
                    };
                    if refusal_error_code(&body).as_deref() == Some(HARNESS_SESSION_ALREADY_BOUND) {
                        note_rekey_declined(
                            inner,
                            rec,
                            id,
                            super::coord_identity::DeclineKind::AlreadyBound,
                        );
                        return PushOutcome::Refused(format!("{status}: {}", snippet(&body)));
                    }
                    note_rekey_declined(
                        inner,
                        rec,
                        id,
                        super::coord_identity::DeclineKind::Rejected,
                    );
                } else {
                    drain_body(resp).await;
                }
                return PushOutcome::Acked;
            }
            let detail = resp.text().await.unwrap_or_default();
            // 4xx → Ack-drop; 5xx → transient. Shared classifier.
            let outcome = write_failure_outcome(status, format!("{status}: {detail}"));
            // The drain ACK-drops a permanent failure. For a re-key that leaves
            // the local record claiming an id coord never took, and every later
            // confirmation of it would read "already current".
            if matches!(outcome, PushOutcome::PermanentFailure(_)) {
                if let Some(id) = rekey_id(rec) {
                    note_rekey_declined(
                        inner,
                        rec,
                        id,
                        super::coord_identity::DeclineKind::Rejected,
                    );
                }
            }
            if kind == "session_run" && matches!(outcome, PushOutcome::PermanentFailure(_)) {
                SESSION_RUN_DROPPED_OTHER_4XX.fetch_add(1, Ordering::Relaxed);
            }
            if kind == "coord-transport-rung" && matches!(outcome, PushOutcome::PermanentFailure(_))
            {
                // The third drain-drop arm for this mirror (404 and 405 are
                // counted above): without it `/health` `transportRung`
                // could read all-zero drops while rows vanished at `error!`.
                TRANSPORT_RUNG_DROPPED_OTHER_4XX.fetch_add(1, Ordering::Relaxed);
            }
            outcome
        }
        // The FULL source chain: reqwest's top-level Display is only "error
        // sending request for url (…)", which names no cause — the connect /
        // TLS / DNS / timeout reason lives in `.source()`.
        Err(e) => PushOutcome::Transport(transport_error(&e)),
    }
}

/// Read a coord response body to its end and discard it, chunk by chunk (no
/// buffering). Every response from the shared coord client must be consumed
/// before it is dropped: an unread HTTP/2 body leaves DATA frames unconsumed
/// on the connection, and coord answered that with `too_many_data_frames`
/// GOAWAYs that quarantined sessions in the outbox (lifecycle plan Phase 85).
/// A read error mid-body is ignored — the caller has already decided on the
/// status, and there is nothing left to drain.
pub(crate) async fn drain_body(mut resp: reqwest::Response) {
    while let Ok(Some(_)) = resp.chunk().await {}
}

/// A non-2xx answer to a `usage_totals` push. 429 and 5xx (coord's 503
/// while its usage table is not migrated) are TRANSIENT — the row stays
/// pending on its own backoff. Every 4xx is ACK-dropped, warned ONCE per
/// session (never an error per row): a 404 — coord does not know the session
/// yet — asks the tailer to re-send it on a capped backoff; any other 4xx
/// (400 `invalid_session_id`, 405 no route, 422) is coord refusing the content
/// and is not re-sent. A later change to the totals still ships a new row.
async fn usage_totals_failure_outcome(
    rec: &OutboxRecord,
    status: StatusCode,
    resp: reqwest::Response,
) -> PushOutcome {
    let detail = resp.text().await.unwrap_or_default();
    if status == StatusCode::TOO_MANY_REQUESTS || status.is_server_error() {
        return PushOutcome::Transport(format!("{status}: {detail}"));
    }
    let resend = status == StatusCode::NOT_FOUND;
    if resend {
        request_usage_resend(rec);
    }
    let n = USAGE_TOTALS_DROPPED_4XX.fetch_add(1, Ordering::Relaxed) + 1;
    let csid = rec
        .payload
        .get("claude_code_session_id")
        .and_then(|v| v.as_str())
        .unwrap_or_default();
    if usage_drop_warn_due(csid, n) {
        tracing::warn!(
            dropped_total = n,
            status = %status,
            claude_code_session_id = %csid,
            session = %rec.session_id,
            body = %snippet(&detail),
            resend,
            "coord_sync: usage_totals row dropped by coord (4xx) — a 404 is re-sent on a \
             capped backoff, any other refusal is not; warned once per session"
        );
    }
    PushOutcome::Acked
}

/// A reqwest transport failure rendered with its FULL source chain
/// ([`crate::util::error_chain::error_chain`]) and a leading `[<kind>]` tag —
/// `timeout` | `connect` | `dns` | `tls` | `body` | `other` — so a log line and
/// `/health` `sessionOutbox.lastFailure` say WHICH transport fault it was
/// instead of reqwest's generic "error sending request for url (…)".
///
/// The kind is the ONE runner classifier,
/// `qontinui_runner_lib::outbound_net::failure_kind` (plan
/// `2026-10-19-runner-ui-wedge-signal-fires-when-the-app-runtime-is-starved-by-process-spawns`,
/// Phase 0 item 4, which absorbed the `[timeout]` / `[connect]` split that
/// used to live here).
pub(crate) fn transport_error(e: &reqwest::Error) -> String {
    tagged_transport_error(qontinui_runner_lib::outbound_net::failure_kind(e), e)
}

/// The rendering half of [`transport_error`], over any error chain, so a
/// chain a real `reqwest::Error` cannot be built with (an OS connect timeout)
/// is testable end to end through [`classify_push_failure`].
fn tagged_transport_error(kind: &str, e: &(dyn std::error::Error + 'static)) -> String {
    format!("[{kind}] {}", crate::util::error_chain::error_chain(e))
}

/// Resolve which tenant binding OWNS an outbox record's session — the slot
/// selector for the per-session credential seam (Phase 8b, plan §D4).
///
/// Resolution order:
/// 1. The record payload — the `started` create body carries the full
///    intent (whose `tenant_id` the registry stamped at creation), and a
///    top-level `tenant_id` is the carrier for sessions OUTSIDE the registry:
///    `AiCoordRegistrar` stamps one on every row of its sessions (create and
///    thin rows alike) and on their transcript `output_chunk` rows.
/// 2. The live [`SessionRegistry`] record for `rec.session_id` — thin
///    payloads (heartbeat / state_change / closed) carry no intent, but the
///    registry still holds the session's stamped tenant while it's alive.
/// 3. [`TenantScope::Unresolved`] — replayed rows for sessions the registry no
///    longer holds (post-restart) and pre-8b rows. A single-bound device still
///    presents the default slot (the pre-8b behavior, so nothing regresses); a
///    multi-bound one degrades to unauthenticated rather than filing the row
///    under whichever tenant happens to be default.
fn record_session_tenant(inner: &Arc<CoordSyncInner>, rec: &OutboxRecord) -> TenantScope {
    let from_payload = rec
        .payload
        .get("intent")
        .and_then(|i| i.get("tenant_id"))
        .or_else(|| rec.payload.get("tenant_id"))
        .and_then(|v| v.as_str())
        .and_then(|s| Uuid::parse_str(s.trim()).ok());
    if from_payload.is_some() {
        // GATED for the same reason the registry arm below is: this scope both
        // selects the bearer and (on `started`) decides what the body may
        // declare, so a tenant this device cannot present must not become a
        // declared tenant on an unauthenticated request.
        return TenantScope::for_bound_session(from_payload, &inner.binding_check);
    }
    session_tenant_by_id(inner, rec.session_id)
}

/// The tenant that OWNS a session, read from the live registry.
///
/// The registry arm of [`record_session_tenant`], split out because two
/// callers need a tenant from a bare `session_id` with no outbox record in
/// hand: [`CoordSync::probe_resume`] and the output pipe.
///
/// [`TenantScope::Unresolved`] whenever the registry is gone (post-restart),
/// the session is unknown, or its intent carries no tenant. It is never
/// [`TenantScope::Device`]: a session row HAS an owning tenant, so failing to
/// find it is a failure, and the D2 degrade is what should decide the outcome.
fn session_tenant_by_id(inner: &Arc<CoordSyncInner>, session_id: Uuid) -> TenantScope {
    TenantScope::for_bound_session(
        inner
            .registry
            .lock()
            .expect("coord_sync registry slot poisoned")
            .as_ref()
            .and_then(Weak::upgrade)
            .and_then(|reg| reg.describe_by_id(session_id).ok())
            .and_then(|d| d.intent.tenant_id),
        &inner.binding_check,
    )
}

/// Response handling for `helper_task_created` POSTs — best-effort posture.
///
/// - **2xx** — the 201 body is the created `HelperTask` (camelCase JSON with
///   `id` / `appId` / `source.pageId`); its provenance is recorded into the
///   persisted helper-task store so reflection verdict lines can name the
///   page/app instead of an unactionable coord task UUID. The store is the
///   `helper_tasks` module's process-global (`OnceLock`) store, so no state
///   handle needs plumbing into the drain.
/// - **503 with body `helper_task_queue_unavailable`** — coord's helper-task
///   tables aren't migrated; retrying can't help until the operator runs
///   migrations, so the record is Ack-dropped with a warn.
/// - **any other 503 (ELB/deploy blip), 5xx** — `Transport`, which the drain
///   loop maps to a bounded per-record retry that never breaks the batch.
/// - **4xx** — `PermanentFailure` (Ack-drop), same as other kinds.
async fn helper_task_outcome(rec: &OutboxRecord, resp: reqwest::Response) -> PushOutcome {
    let status = resp.status();
    if status.is_success() {
        match resp.json::<JsonValue>().await {
            Ok(body) => {
                let task_id = body.get("id").and_then(JsonValue::as_str);
                let app_id = body.get("appId").and_then(JsonValue::as_str);
                let page_id = body
                    .pointer("/source/pageId")
                    .and_then(JsonValue::as_str)
                    .map(str::to_string);
                if let (Some(task_id), Some(app_id)) = (task_id, app_id) {
                    crate::helper_tasks::record_task_metadata(task_id, app_id, page_id);
                } else {
                    tracing::debug!(
                        session = %rec.session_id,
                        seq = rec.seq,
                        "coord_sync: helper-task 201 body missing id/appId — provenance skipped"
                    );
                }
            }
            Err(e) => tracing::debug!(
                session = %rec.session_id,
                seq = rec.seq,
                error = %e,
                "coord_sync: helper-task 201 body not parseable — provenance skipped"
            ),
        }
        return PushOutcome::Acked;
    }
    let detail = resp.text().await.unwrap_or_default();
    if status == StatusCode::SERVICE_UNAVAILABLE {
        if detail.contains("helper_task_queue_unavailable") {
            tracing::warn!(
                session = %rec.session_id,
                seq = rec.seq,
                "coord_sync: POST /coord/helper-tasks returned 503 \
                 helper_task_queue_unavailable (tables not migrated) — dropping \
                 helper task event"
            );
            return PushOutcome::Acked;
        }
        // Transient 503 (ELB / deploy) — bounded-retry, don't drop the task.
        return PushOutcome::Transport(format!("{status}: {detail}"));
    }
    write_failure_outcome(status, format!("{status}: {detail}"))
}

/// The close route answers 200 for every DECIDED outcome (plan
/// `2026-10-05-operator-touch-close-path` Phase 2a). Two of them record NO
/// close — `touch_not_found` (a foreign or other-device key; never retried,
/// plan D1) and `token_carries_no_tenant` — so they are counted and warned at
/// most once a minute rather than acked silently. Any 2xx is acked. The
/// non-2xx answers (409 `touch_kind_mismatch`, 503 while the schema is pending
/// or the database is unavailable, 422 on a refused body, 403 for a non-device
/// principal) are not outcomes: they take the generic
/// `write_failure_outcome` classification below, like every other kind.
async fn operator_touch_close_outcome(rec: &OutboxRecord, resp: reqwest::Response) -> PushOutcome {
    use crate::session::operator_touch_close::{
        is_unrecorded_close_outcome, note_unrecorded_close,
    };
    let status = resp.status();
    if status.is_success() {
        let outcome = resp.json::<JsonValue>().await.ok().and_then(|b| {
            b.get("outcome")
                .and_then(JsonValue::as_str)
                .map(str::to_string)
        });
        if let Some(outcome) = outcome.filter(|o| is_unrecorded_close_outcome(o)) {
            let (total, log) = note_unrecorded_close();
            if log {
                tracing::warn!(
                    session = %rec.session_id,
                    seq = rec.seq,
                    outcome = %outcome,
                    unrecorded_total = total,
                    "coord_sync: coord recorded NO operator-touch close — acked, not retried"
                );
            }
        }
        return PushOutcome::Acked;
    }
    let detail = resp.text().await.unwrap_or_default();
    write_failure_outcome(status, format!("{status}: {detail}"))
}

/// Response handling for `finding_posted` POSTs.
///
/// Storage-wise this is the generic path — 2xx acks, 4xx is a
/// `PermanentFailure` (Ack-drop; the queue cannot edit a body coord refuses),
/// 5xx is `Transport` and gets the bounded best-effort retry. The one thing it
/// adds is DISCLOSURE of coord's graceful degradation: when the `coord_findings`
/// migration has not been applied, coord answers **200** with
/// `{"posted": false, "reason": …}` rather than an error. That is a 2xx, so the
/// generic arm would ack it silently and the finding would read as delivered
/// while nothing was stored. The record is still dropped — retrying cannot
/// apply a migration, the same call the helper-task `helper_task_queue_unavailable`
/// 503 makes — but it says so.
async fn finding_outcome(rec: &OutboxRecord, resp: reqwest::Response) -> PushOutcome {
    let status = resp.status();
    if status.is_success() {
        match resp.json::<JsonValue>().await {
            Ok(body) if body.get("posted").and_then(JsonValue::as_bool) == Some(false) => {
                tracing::warn!(
                    session = %rec.session_id,
                    seq = rec.seq,
                    reason = ?body.get("reason").and_then(JsonValue::as_str),
                    "coord_sync: coord accepted the closeout finding but did NOT store it \
                     (coord.findings not provisioned) — dropping"
                );
            }
            Ok(_) => tracing::info!(
                session = %rec.session_id,
                seq = rec.seq,
                "coord_sync: closeout finding posted"
            ),
            Err(e) => tracing::debug!(
                session = %rec.session_id,
                seq = rec.seq,
                error = %e,
                "coord_sync: agent-findings 2xx body not parseable — storage not confirmed"
            ),
        }
        return PushOutcome::Acked;
    }
    let detail = resp.text().await.unwrap_or_default();
    write_failure_outcome(status, format!("{status}: {detail}"))
}

/// Push one `agent_notification` row to `POST /coord/agent-notifications`.
///
/// ## The `undo` fallback (plan `2026-09-18-notifications-are-agent-actions-and-alerts-are-agent-work`)
///
/// The runner sends `undo` — the prior sha of a force-updated ref — because
/// that plan's Phase 4 adds it to coord's `AgentNotificationBody`. That coord
/// change ships in a PARALLEL pull request, and until it deploys coord's body
/// is `deny_unknown_fields` WITHOUT `undo`: the whole notification is a 400.
/// A 400 is a permanent failure to the drain, so without a fallback every
/// force-push notification would be dropped for the entire window between the
/// two deploys — losing the record of an action that already happened, which
/// is the failure this plan exists to prevent.
///
/// So: on a 400 whose body names an unknown `undo` field, retry ONCE with
/// `undo` removed. Only that exact refusal earns the retry; any other 400
/// (unknown action, empty artifact, a field too long) is a body the queue
/// cannot fix and is dropped as before. Once coord serves `undo`, the first
/// POST succeeds and the retry never runs, so this arm needs no removal to be
/// correct — it can be deleted once every coord this runner can talk to
/// carries the field.
async fn agent_notification_push(
    inner: &Arc<CoordSyncInner>,
    rec: &OutboxRecord,
    scope: TenantScope,
    base: &str,
) -> PushOutcome {
    let url = format!("{base}/coord/agent-notifications");
    let post = |body: &JsonValue| {
        crate::auth::attach_device_auth_for(inner.http.post(&url).json(body), scope).send()
    };

    let resp = match post(&rec.payload).await {
        Ok(r) => r,
        Err(e) => return PushOutcome::Transport(transport_error(&e)),
    };
    let status = resp.status();
    if status.is_success() {
        return agent_notification_acked(rec, resp).await;
    }
    let detail = resp.text().await.unwrap_or_default();
    if status == StatusCode::BAD_REQUEST
        && rec.payload.get("undo").is_some()
        && rejects_unknown_undo_field(&detail)
    {
        tracing::info!(
            session = %rec.session_id,
            seq = rec.seq,
            "coord_sync: coord predates the notification `undo` field — retrying once without it"
        );
        let mut stripped = rec.payload.clone();
        if let Some(obj) = stripped.as_object_mut() {
            obj.remove("undo");
        }
        let resp = match post(&stripped).await {
            Ok(r) => r,
            Err(e) => return PushOutcome::Transport(transport_error(&e)),
        };
        let status = resp.status();
        if status.is_success() {
            return agent_notification_acked(rec, resp).await;
        }
        let detail = resp.text().await.unwrap_or_default();
        return agent_notification_failure(rec, status, detail);
    }
    agent_notification_failure(rec, status, detail)
}

/// Whether a coord 400 body is the deserializer refusing an unknown `undo`
/// field. Coord answers `{"error":"invalid_body","detail":"… unknown field
/// `undo`, expected one of …"}`; the check reads `detail` when the body is
/// JSON and the raw text otherwise.
fn rejects_unknown_undo_field(body: &str) -> bool {
    let detail = serde_json::from_str::<JsonValue>(body)
        .ok()
        .and_then(|v| {
            v.get("detail")
                .and_then(JsonValue::as_str)
                .map(str::to_string)
        })
        .unwrap_or_else(|| body.to_string());
    detail.contains("unknown field `undo`")
}

/// A 2xx from the notifications door. Logs the line coord will show the
/// operator (`summary`), so the runner log carries what was actually said.
async fn agent_notification_acked(rec: &OutboxRecord, resp: reqwest::Response) -> PushOutcome {
    let summary = resp.json::<JsonValue>().await.ok().and_then(|b| {
        b.get("summary")
            .and_then(JsonValue::as_str)
            .map(str::to_string)
    });
    tracing::info!(
        session = %rec.session_id,
        seq = rec.seq,
        summary = summary.as_deref().unwrap_or("<no summary in response>"),
        "coord_sync: agent notification recorded"
    );
    PushOutcome::Acked
}

/// A refused notification. A 429 is coord's per-tenant fatigue bound: the
/// window reopens, so it is retried within the best-effort budget rather than
/// dropped on first sight like other 4xx. Everything else follows the shared
/// classifier (4xx permanent, 5xx transient).
fn agent_notification_failure(
    rec: &OutboxRecord,
    status: StatusCode,
    detail: String,
) -> PushOutcome {
    if status == StatusCode::TOO_MANY_REQUESTS {
        return PushOutcome::Transport(format!("{status}: {detail}"));
    }
    if status.is_client_error() {
        tracing::warn!(
            session = %rec.session_id,
            seq = rec.seq,
            status = %status,
            detail = %detail,
            "coord_sync: coord refused an agent notification; the action it reports already happened, so this line is its only remaining trace"
        );
    }
    write_failure_outcome(status, format!("{status}: {detail}"))
}

/// The work-unit slug a `gate_registration` payload names, validated as a
/// single URL path segment.
///
/// `None` when the key is absent, not a string, empty after trimming, or
/// carries anything that would change the request's shape rather than its
/// path segment (`/`, `?`, `#`, or whitespace). The runner has no
/// percent-encoder on this path, so refusing is the honest answer — and a
/// slug that cannot be a path segment can never succeed, which is why the
/// caller turns this into a `PermanentFailure` instead of a retry.
fn gate_registration_slug(payload: &JsonValue) -> Option<String> {
    let slug = payload.get("work_unit_slug")?.as_str()?.trim();
    if slug.is_empty()
        || slug.contains('/')
        || slug.contains('?')
        || slug.contains('#')
        || slug.chars().any(char::is_whitespace)
    {
        return None;
    }
    Some(slug.to_string())
}

/// The runner-resolved author a `gate_registration` payload carries under
/// [`super::closeout_spool::GATE_CALLER_SESSION_KEY`], as the strict UUID the
/// `X-Coord-Caller-Session` header must be — or `None`.
///
/// Absent (a row spooled with no resolution, or by a build predating the key)
/// and malformed both mean "replay headerless": a value that is not a UUID can
/// name no `coord.agent_sessions` row, and coord would only ignore it.
fn gate_registration_caller_session(payload: &JsonValue) -> Option<Uuid> {
    let raw = payload
        .get(super::closeout_spool::GATE_CALLER_SESSION_KEY)?
        .as_str()?;
    Uuid::parse_str(raw.trim()).ok()
}

/// Attach the spooled author ([`gate_registration_caller_session`]) to a
/// register-gate request, when the row carries one.
///
/// The ONE place a replayed gate gets its `X-Coord-Caller-Session`, used by
/// both register-gate POSTs — the first replay and the retry after a
/// `work_unit_not_found` bootstrap — so the retry cannot land the very gates
/// the bootstrap exists for without their author.
fn with_gate_caller_session(
    rb: reqwest::RequestBuilder,
    payload: &JsonValue,
) -> reqwest::RequestBuilder {
    match gate_registration_caller_session(payload) {
        Some(sid) => rb.header(crate::coord_mcp::CALLER_SESSION_HEADER, sid.to_string()),
        None => rb,
    }
}

/// Build the `POST /coord/work-units/:slug/register-gate` body from a
/// `gate_registration` outbox payload — coord's `UnitGateRequest` shape.
///
/// Only `UnitGateRequest`'s six body fields are forwarded: `work_unit_slug`
/// is a PATH segment and `work_unit_upsert` is the runner-side lazy bootstrap
/// (see [`gate_registration_upsert_body`]), so neither belongs on the wire
/// here. `continuation_spawn` / `clearance_audience` / `expires_at` /
/// `gate_class` are omitted when absent OR null so coord's `#[serde(default)]`
/// / `default_clearance_audience` apply — a literal `null` would be a
/// deserialize error on the non-`Option` `clearance_audience`. `expires_at` was
/// once missing here, so a gate spooled during a coord outage was replayed
/// with no deadline and the reconciler's expiry arm could never fire for it.
fn gate_registration_body(payload: &JsonValue) -> JsonValue {
    let mut body = serde_json::Map::new();
    // Required by coord; forwarded verbatim when present. Absent means coord
    // answers 4xx, which is an Ack-drop — correct, since the queue cannot
    // invent a predicate the producer never recorded.
    for key in ["predicate", "phase_name"] {
        if let Some(v) = payload.get(key) {
            body.insert(key.to_string(), v.clone());
        }
    }
    for key in [
        "continuation_spawn",
        "clearance_audience",
        "expires_at",
        "gate_class",
    ] {
        if let Some(v) = payload.get(key) {
            if !v.is_null() {
                body.insert(key.to_string(), v.clone());
            }
        }
    }
    JsonValue::Object(body)
}

/// Build the `POST /coord/work-units/upsert` body from a `gate_registration`
/// payload's optional `work_unit_upsert` bootstrap, or `None` when the
/// producer recorded none.
///
/// `slug` always comes from the record's own `work_unit_slug` — the same
/// value the register-gate path uses — so the bootstrap can never create a
/// work unit under a different slug than the gate it is unblocking.
fn gate_registration_upsert_body(payload: &JsonValue) -> Option<JsonValue> {
    let slug = gate_registration_slug(payload)?;
    let bootstrap = payload.get("work_unit_upsert")?.as_object()?;
    let mut body = serde_json::Map::new();
    body.insert("slug".to_string(), JsonValue::String(slug));
    // Every other column coord's `UpsertRequest` accepts is optional and
    // OVERWRITES when present — so a null is dropped rather than sent.
    for key in ["title", "status", "metadata", "by_actor"] {
        if let Some(v) = bootstrap.get(key) {
            if !v.is_null() {
                body.insert(key.to_string(), v.clone());
            }
        }
    }
    Some(JsonValue::Object(body))
}

/// Response handling for `gate_registration` POSTs — best-effort posture plus
/// the one recovery this kind needs.
///
/// - **2xx** — coord created the gate; the `gate_id` is logged so a replayed
///   closeout is traceable back to the gate it actually produced.
/// - **404 `work_unit_not_found`** — coord's register-gate door never upserts
///   the work unit, so a closeout recorded while coord was unreachable can
///   land on a slug coord has never seen. Recovered LAZILY: the payload's
///   optional `work_unit_upsert` bootstrap is sent to
///   `POST /coord/work-units/upsert`, then the gate is registered once more.
///   With no bootstrap recorded, the row is Ack-dropped with a warn — a retry
///   could only produce the same 404 forever.
/// - **any other 4xx** — `PermanentFailure` (Ack-drop): a body the queue
///   cannot edit is not going to start being accepted.
/// - **5xx** — `Transport`, which the drain maps to the bounded per-record
///   retry that never breaks the batch.
///
/// **Why the upsert is lazy and not unconditional.** Coord's `UpsertRequest`
/// overwrites `title` / `status` / `metadata` whenever they are present, so
/// upserting on every push would let a row replayed hours later stamp a live
/// work unit's status back to whatever the offline session happened to
/// record. Firing it only on the 404 means the bootstrap runs exactly when
/// there is no row to clobber.
async fn gate_registration_outcome(
    inner: &Arc<CoordSyncInner>,
    rec: &OutboxRecord,
    resp: reqwest::Response,
    scope: TenantScope,
) -> PushOutcome {
    let status = resp.status();
    if status.is_success() {
        log_registered_gate(rec, resp).await;
        return PushOutcome::Acked;
    }
    let detail = resp.text().await.unwrap_or_default();
    if status == StatusCode::NOT_FOUND && detail.contains("work_unit_not_found") {
        return bootstrap_then_register(inner, rec, scope).await;
    }
    write_failure_outcome(status, format!("{status}: {detail}"))
}

/// Log the `gate_id` a successful register-gate returned. Best-effort: an
/// unparseable body costs a debug line, never the ACK.
async fn log_registered_gate(rec: &OutboxRecord, resp: reqwest::Response) {
    match resp.json::<JsonValue>().await {
        Ok(body) => tracing::info!(
            session = %rec.session_id,
            seq = rec.seq,
            gate_id = ?body.get("gate_id").and_then(JsonValue::as_str),
            "coord_sync: closeout gate registered"
        ),
        Err(e) => tracing::debug!(
            session = %rec.session_id,
            seq = rec.seq,
            error = %e,
            "coord_sync: register-gate 201 body not parseable — gate_id not logged"
        ),
    }
}

/// The `work_unit_not_found` recovery: upsert the work unit from the recorded
/// bootstrap, then register the gate once more. See
/// [`gate_registration_outcome`] for why this is reached only on the 404.
async fn bootstrap_then_register(
    inner: &Arc<CoordSyncInner>,
    rec: &OutboxRecord,
    scope: TenantScope,
) -> PushOutcome {
    let Some(slug) = gate_registration_slug(&rec.payload) else {
        // Unreachable in practice — the push arm refuses to build a URL
        // without a valid slug — but stated rather than unwrapped.
        return PushOutcome::PermanentFailure(
            "gate_registration payload lost its `work_unit_slug` between push and \
             recovery"
                .to_string(),
        );
    };
    let Some(upsert) = gate_registration_upsert_body(&rec.payload) else {
        tracing::warn!(
            session = %rec.session_id,
            seq = rec.seq,
            %slug,
            "coord_sync: register-gate 404 work_unit_not_found and the record carries \
             no `work_unit_upsert` bootstrap — dropping the closeout gate (retrying \
             can only reproduce the same 404)"
        );
        return PushOutcome::Acked;
    };

    let base = inner.coord_url.trim_end_matches('/');
    let upsert_url = format!("{base}/coord/work-units/upsert");
    match crate::auth::attach_device_auth_for(inner.http.post(&upsert_url).json(&upsert), scope)
        .send()
        .await
    {
        Ok(resp) => {
            let status = resp.status();
            if !status.is_success() {
                let detail = resp.text().await.unwrap_or_default();
                return write_failure_outcome(
                    status,
                    format!("work-unit bootstrap upsert: {status}: {detail}"),
                );
            }
            drain_body(resp).await;
            tracing::info!(
                session = %rec.session_id,
                seq = rec.seq,
                %slug,
                "coord_sync: bootstrapped the missing work unit for a replayed closeout gate"
            );
        }
        Err(e) => return PushOutcome::Transport(format!("work-unit bootstrap upsert failed: {e}")),
    }

    // Register once more. A failure here leaves the row unacked, and the next
    // tick re-runs the whole arm — the upsert is idempotent on the same
    // values, so the retry costs nothing beyond one extra request.
    let url = format!("{base}/coord/work-units/{slug}/register-gate");
    let body = gate_registration_body(&rec.payload);
    let rb = crate::auth::attach_device_auth_for(inner.http.post(&url).json(&body), scope);
    // Same author as the first attempt — see [`with_gate_caller_session`].
    match with_gate_caller_session(rb, &rec.payload).send().await {
        Ok(resp) => {
            let status = resp.status();
            if status.is_success() {
                log_registered_gate(rec, resp).await;
                return PushOutcome::Acked;
            }
            let detail = resp.text().await.unwrap_or_default();
            write_failure_outcome(
                status,
                format!("register-gate after bootstrap: {status}: {detail}"),
            )
        }
        Err(e) => PushOutcome::Transport(format!("register-gate after bootstrap: {e}")),
    }
}

/// Reassemble a `POST /sessions` body from the outbox payload + the row's
/// machine_id. The session start path writes the create body shape into
/// `payload` directly (`{id, kind, intent, state, started_at}`), so
/// rebuilding for the wire is mostly relabeling.
fn rebuild_create_body(rec: &OutboxRecord) -> JsonValue {
    // tenant_id resolution order: the intent/payload body (Phase 8b: the
    // registry stamps the session's tenant into the intent at creation —
    // spawn input, else the machine.json pin, else on an unpinned device the
    // paired default binding; `AiCoordRegistrar` stamps a top-level
    // `tenant_id` from the same resolver — so this arm is the common case) → the device's `active_tenant_id` from
    // `~/.qontinui/machine.json` (pre-8b outbox rows) → nil. The
    // machine.json fallback is what makes a single-tenant operator's
    // sessions visible on their tenant-scoped dashboard: without it, every
    // session registers under the nil tenant `00000000-…` and the
    // operator's `/sessions` view (which scopes to their resolved tenant)
    // shows nothing despite a healthy pipeline.
    let intent = rec
        .payload
        .get("intent")
        .cloned()
        .unwrap_or_else(|| json!({}));
    let tenant_id = intent
        .get("tenant_id")
        .or_else(|| rec.payload.get("tenant_id"))
        .cloned()
        .or_else(|| {
            crate::session::tenant_pin::resolve_tenant_pin()
                .pinned()
                .map(|u| JsonValue::String(u.to_string()))
        })
        .unwrap_or_else(|| JsonValue::String(Uuid::nil().to_string()));
    let kind = rec
        .payload
        .get("kind")
        .or_else(|| rec.payload.get("session_kind"))
        .cloned()
        .unwrap_or_else(|| JsonValue::String("terminal_shell".to_string()));
    let parent = rec.payload.get("parent_session_id").cloned();
    let mut body = json!({
        "id": rec.session_id,
        "tenant_id": tenant_id,
        "device_id": rec.machine_id,
        "session_kind": kind,
        "intent": intent,
    });
    if let Some(p) = parent {
        if !p.is_null() {
            body["parent_session_id"] = p;
        }
    }
    // Forward the ambient Claude Code session id (the `Session-Id` git-trailer
    // id) as a first-class field so coord can join session rows to commit
    // history. Omitted when absent/null — coord tolerates its absence.
    if let Some(ccsid) = rec.payload.get("claude_code_session_id") {
        if !ccsid.is_null() {
            body["claude_code_session_id"] = ccsid.clone();
        }
    }
    // Session-automation Phase 0 — forward the runner `SessionManager` key
    // (UUIDv4 `task_run_id`) so coord persists `coord.sessions.task_run_id`
    // for inject-target resolution. Omitted when absent/null; coord's
    // `CreateSessionRequest.task_run_id` is `#[serde(default)]`.
    if let Some(trid) = rec.payload.get("task_run_id") {
        if !trid.is_null() {
            body["task_run_id"] = trid.clone();
        }
    }
    // Unfinished-resume Phase 1 — the account / config dir a later
    // `claude --resume` must be pinned to. Optional on coord's
    // `CreateSessionRequest` (`#[serde(default)]`); omitted when absent/null.
    for key in ["account_label", "config_dir"] {
        if let Some(v) = rec.payload.get(key) {
            if !v.is_null() {
                body[key] = v.clone();
            }
        }
    }
    body
}

/// Gate the tenant a `POST /sessions` body DECLARES against the scope whose
/// bearer the request carries (plan
/// `2026-09-10-session-and-device-default-body-tenants-bypass-the-binding-gate`).
///
/// [`rebuild_create_body`] fills the body's `tenant_id` from the intent, the
/// payload, or the machine pin. That value is kept only when the request can
/// present it:
///
/// - the scope is `Owned(t)` for that same tenant (already gated by
///   [`TenantScope::for_bound_session`] in [`record_session_tenant`]); or
/// - the scope is `Unresolved` and [`TenantScope::or_device_default`] would
///   present that tenant — a SINGLE-bound device whose default it is, backed by
///   a usable credential (the machine-pin fill on a single-tenant box).
///
/// Anything else — an `Unbacked` owner, a multi-bound device with no
/// resolved owner — becomes coord's nil resolve-server-side signal. An
/// explicit JSON `null` (a session whose tenant was deliberately withheld)
/// is left alone.
///
/// Returns the scope the caller must attach the bearer with: the scope the
/// kept declaration was judged against (so "declares t" implies "presents
/// t" by construction), else the original scope.
fn gate_create_body_tenant(
    body: &mut JsonValue,
    scope: TenantScope,
    binding_check: &dyn Fn(&Uuid) -> bool,
    binding_count: usize,
) -> TenantScope {
    let Some(named) = body
        .get("tenant_id")
        .and_then(|v| v.as_str())
        .and_then(|s| Uuid::parse_str(s.trim()).ok())
        .filter(|t| !t.is_nil())
    else {
        return scope;
    };
    // `Ok` keeps the declaration (and presents that scope); `Err` drops it to
    // nil and presents the carried scope instead.
    let effective = match scope {
        TenantScope::Owned(t) if t == named => Ok(scope),
        TenantScope::Unresolved => {
            match scope.or_device_default_with_count(Some(named), binding_count, binding_check) {
                owned @ TenantScope::Owned(t) if t == named => Ok(owned),
                // The pin is KNOWN and this device cannot present it: keep the
                // `Unbacked` so the bearer presents nothing, exactly as
                // `commit_report_scope` does for the same session. Falling
                // back to `Unresolved` would let D2's single-bound arm present
                // the default binding for a row whose tenant is someone else.
                unbacked @ TenantScope::Unbacked(_) => Err(unbacked),
                _ => Err(scope),
            }
        }
        _ => Err(scope),
    };
    match effective {
        Ok(effective) => effective,
        Err(carried) => {
            body["tenant_id"] = JsonValue::String(Uuid::nil().to_string());
            carried
        }
    }
}

/// The `POST /sessions` body the drain would send for `rec` — the wire body a
/// test asserts on, so a tenant the payload omits is seen as what the drain
/// FILLS rather than as an absent key.
#[cfg(test)]
pub(crate) fn create_body_for_test(rec: &OutboxRecord) -> JsonValue {
    rebuild_create_body(rec)
}

/// Body of the `closed` row's `PATCH /sessions/:id`: `{state:"closed"}` only.
///
/// The state_change shape ([`state_change_body`]) carrying just the terminal
/// state. A `closed` outbox row's payload holds no fields coord needs (just the
/// routing id and the tenant stamp), so the body is fixed. No `heartbeat`:
/// stamping liveness on the write that ends the session would be a lie coord
/// has no use for.
fn closed_body() -> JsonValue {
    json!({ "state": SessionState::Closed.as_str() })
}

/// Extract the subset of `state_change` payload fields that map to
/// `UpdateSessionRequest` (state, repo, branch, intent_updates,
/// claude_code_session_id).
fn state_change_body(payload: &JsonValue) -> JsonValue {
    let mut body = serde_json::Map::new();
    if let Some(state) = payload.get("state") {
        body.insert("state".into(), state.clone());
    }
    if let Some(repo) = payload.get("repo") {
        body.insert("repo".into(), repo.clone());
    }
    if let Some(branch) = payload.get("branch") {
        body.insert("branch".into(), branch.clone());
    }
    if let Some(intent_updates) = payload.get("intent_updates") {
        body.insert("intent_updates".into(), intent_updates.clone());
    }
    // Phase 2b of plan
    // `2026-09-02-coord-report-status-unscoped-write-hits-a-peer-session`: the
    // harness session id a provider CONFIRMED for this row, emitted by
    // `SessionRegistry::confirm_claude_code_session_id`. Coord validates it as
    // a Uuid and refuses (whole-PATCH) an id another active row on the device
    // holds, so the runner sends the value and reads the outcome from the
    // response rather than pre-checking ownership.
    if let Some(ccsid) = payload.get("claude_code_session_id") {
        body.insert("claude_code_session_id".into(), ccsid.clone());
    }
    // Unfinished-resume: an ADOPTED row's account / config dir (coord stamps
    // them on PATCH under the caller's own tenant + device, with the create
    // path's validation). Omitted when absent/null.
    for key in ["account_label", "config_dir"] {
        if let Some(v) = payload.get(key) {
            if !v.is_null() {
                body.insert(key.into(), v.clone());
            }
        }
    }
    // Coord refreshes last_heartbeat_at on any PATCH — passing
    // heartbeat=true ensures the row gets a fresh stamp even when the
    // caller only changed metadata.
    // A resume-parameter-only PATCH (`no_heartbeat`) is metadata for a row
    // that may be CLOSED: it must not stamp liveness on it.
    if payload.get("no_heartbeat").and_then(JsonValue::as_bool) != Some(true) {
        body.insert("heartbeat".into(), JsonValue::Bool(true));
    }
    JsonValue::Object(body)
}

/// The `PATCH /sessions/:id` body for a `finished` outbox row.
///
/// `{progress:{session_status:"finished", last_progress_at:<RFC 3339>}}`,
/// where `last_progress_at` is the payload's `finished_at` (unix millis — the
/// runner's own mark, `SessionLifecycleStore::set_finished`) rendered with
/// millisecond precision in UTC. coord's `ProgressUpdate::last_progress_at` is
/// a `DateTime<Utc>`, and coord uses an explicit one as the write instant of
/// the whole report, so WHENEVER this report moves coord's transition clock
/// (`state_started_at`, served back as `since`) it moves it to this instant
/// (plan
/// `2026-10-23-coord-records-a-session-finished-but-not-when-so-a-revival-cannot-be-told-from-a-re-finish`,
/// Phase 3 (b)). That is on a real status change on any coord, and on every
/// finish — finished → finished included — only on a coord carrying that
/// plan's Phase 2. Without it a late drain post-dates the finish, which is the
/// unsafe direction for a reader deciding whether a prompt came after it.
///
/// A payload with no usable `finished_at` (a row queued by an older build, a
/// `null`, or a value chrono cannot represent) omits the field, and coord
/// stamps `now()` exactly as before.
///
/// A non-blank `finish_reason` in the payload rides along as
/// `progress.finish_reason`, which coord stores on the row beside the status. A
/// finish with no reason omits it. Pure.
fn finished_body(payload: &JsonValue) -> JsonValue {
    let mut progress = serde_json::Map::new();
    progress.insert("session_status".into(), json!("finished"));
    if let Some(at) = payload
        .get("finished_at")
        .and_then(JsonValue::as_i64)
        .and_then(chrono::DateTime::<chrono::Utc>::from_timestamp_millis)
    {
        progress.insert(
            "last_progress_at".into(),
            json!(at.to_rfc3339_opts(chrono::SecondsFormat::Millis, true)),
        );
    }
    if let Some(reason) = payload
        .get("finish_reason")
        .and_then(JsonValue::as_str)
        .map(str::trim)
        .filter(|r| !r.is_empty())
    {
        progress.insert("finish_reason".into(), json!(reason));
    }
    json!({ "progress": JsonValue::Object(progress) })
}

/// Build the `PATCH /sessions/:id {progress:{…}}` body from a `progress`
/// outbox payload. The registrar records the work-progress fields flat in the
/// payload (`session_status`, optional `last_progress_at` / `progress_detail`);
/// coord's `UpdateSessionRequest` nests them under `progress` and stamps
/// `last_progress_at = now()` when omitted. Advances the work-progress axis
/// (`coord.sessions.last_progress_at`), independent of the liveness heartbeat.
///
/// `tool_name` / `tool_input_digest` / `model` are the TOOL-GRAIN half (plan
/// `2026-08-11-coord-hook-sourced-agent-status`), written by the OSC 9999
/// sideband (`terminal::agent_status_sideband`) and by the Claude Code
/// `PostToolUse` hook. **Coord accepts them only once that plan's Phase 2
/// widens `ProgressUpdate`.** Forwarding them before then is safe and inert,
/// not a 4xx: coord's `ProgressUpdate` carries no `deny_unknown_fields`, so
/// serde drops an unknown key rather than rejecting the body. (Verified
/// against `qontinui-coord/src/sessions.rs`.) The three pre-existing keys
/// above are byte-identical to what they were.
fn progress_body(payload: &JsonValue) -> JsonValue {
    let mut progress = serde_json::Map::new();
    if let Some(status) = payload.get("session_status") {
        progress.insert("session_status".into(), status.clone());
    }
    if let Some(at) = payload.get("last_progress_at") {
        progress.insert("last_progress_at".into(), at.clone());
    }
    if let Some(detail) = payload.get("progress_detail") {
        progress.insert("progress_detail".into(), detail.clone());
    }
    if let Some(tool_name) = payload.get("tool_name") {
        progress.insert("tool_name".into(), tool_name.clone());
    }
    if let Some(digest) = payload.get("tool_input_digest") {
        progress.insert("tool_input_digest".into(), digest.clone());
    }
    if let Some(model) = payload.get("model") {
        progress.insert("model".into(), model.clone());
    }
    json!({ "progress": JsonValue::Object(progress) })
}

/// Output chunks the drain ACKed and dropped because their egress switch was
/// off (both streams). Process-global, read by tests and diagnostics; the
/// per-flow tally is in `/health` `egress.<flow>.refused`.
pub(crate) static OUTPUT_CHUNKS_DROPPED_EGRESS_OFF: AtomicU64 = AtomicU64::new(0);

/// The egress flow that refuses this output chunk right now, if any.
///
/// Stream `pty` is terminal streaming; every other stream — `transcript`, and
/// an absent stream, which [`output_chunk_body`] defaults to `transcript` — is
/// transcript sync, whose verdict includes the user's own consent.
fn output_chunk_egress_refusal(
    payload: &JsonValue,
    scope: crate::egress::SessionScope,
) -> Option<crate::egress::Flow> {
    use crate::egress::Flow;
    let stream = payload
        .get("stream")
        .and_then(|v| v.as_str())
        .unwrap_or(crate::session::transcript_emitter::TRANSCRIPT_STREAM);
    let (flow, allowed) = if stream == PTY_STREAM {
        (
            Flow::TerminalStream,
            crate::egress::permit_or_count_session(Flow::TerminalStream, scope),
        )
    } else {
        // Counted as an egress refusal only when the TENANT switch refused; a
        // user who turned their own consent off is not the switch's doing.
        crate::egress::permit_or_count_session(Flow::TranscriptSync, scope);
        (
            Flow::TranscriptSync,
            crate::egress::transcript_sync_gate_session(scope).is_open(),
        )
    };
    (!allowed).then_some(flow)
}

/// The `stream` value of raw terminal output on `POST /sessions/:id/output`
/// (coord's `session_output.stream` default).
const PTY_STREAM: &str = "pty";

/// Build the `POST /sessions/:id/output` body from an `output_chunk`
/// outbox payload. The transcript emitter records `{stream, chunk_offset,
/// payload_b64}` — forward exactly the subset coord's ingest understands.
/// `stream` defaults to "transcript" when absent: the ONLY writer of
/// `output_chunk` outbox rows is the transcript emitter (the PTY stream
/// bypasses the outbox via `output_pipe.rs`), so a missing field can only
/// be a transcript row.
fn output_chunk_body(payload: &JsonValue) -> JsonValue {
    json!({
        "chunk_offset": payload.get("chunk_offset").cloned().unwrap_or(json!(0)),
        "payload_b64": payload.get("payload_b64").cloned().unwrap_or(json!("")),
        "stream": payload
            .get("stream")
            .cloned()
            .unwrap_or_else(|| json!(crate::session::transcript_emitter::TRANSCRIPT_STREAM)),
    })
}

/// Build the `POST /sessions/:id/steal` body from the claim_stolen
/// outbox payload. The runner's machine_id is the stealer.
fn steal_body(rec: &OutboxRecord) -> JsonValue {
    let reason = rec
        .payload
        .get("reason")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    json!({
        "reason": reason,
        "machine_id": rec.machine_id,
    })
}

async fn handle_conflict(inner: &Arc<CoordSyncInner>, rec: &OutboxRecord, row: Option<JsonValue>) {
    tracing::warn!(
        session = %rec.session_id,
        "coord_sync: POST /sessions returned 409 — conflict on acquire"
    );

    // Flip the in-memory session state so the frontend hides the
    // half-acquired session under PendingResolution.
    if let Some(reg) = inner
        .registry
        .lock()
        .expect("coord_sync registry slot poisoned")
        .as_ref()
        .and_then(Weak::upgrade)
    {
        reg.set_state(rec.session_id, SessionState::PendingResolution);
    }

    // Emit the existing `agent-claim-conflict` event so ConflictModal
    // picks it up unchanged.
    let handle = {
        let slot = inner
            .app_handle
            .lock()
            .expect("coord_sync app_handle slot poisoned");
        slot.clone()
    };
    if let Some(handle) = handle {
        let current_holder = row
            .as_ref()
            .and_then(|r| r.get("device_id"))
            .and_then(|d| d.as_str())
            .and_then(|s| Uuid::parse_str(s).ok());
        let intent = row
            .as_ref()
            .and_then(|r| r.get("intent"))
            .and_then(|i| i.get("purpose"))
            .and_then(|p| p.as_str())
            .map(|s| s.to_string());
        let payload = AgentClaimConflict {
            kind: "Session".to_string(),
            resource_key: format!("session:{}", rec.session_id),
            current_holder,
            intent,
            session_id: rec.session_id,
        };
        use tauri::Emitter;
        if let Err(e) = handle.emit("agent-claim-conflict", payload) {
            tracing::warn!(error = %e, "coord_sync: emit agent-claim-conflict failed");
        }
    }
}

// ---------------------------------------------------------------------------
// Heartbeat loop
// ---------------------------------------------------------------------------

async fn run_heartbeat_loop(inner: Arc<CoordSyncInner>) {
    let interval = inner.heartbeat;
    tracing::info!(
        ?interval,
        stale_after = ?inner.stale,
        "coord_sync: heartbeat loop starting"
    );

    let mut tick: u64 = 0;

    loop {
        tokio::time::sleep(interval).await;
        tick = tick.wrapping_add(1);

        // Phase 3b: the outside observer of coord's OWN liveness rides this
        // tick. It is hosted here and evaluated BEFORE the registry upgrade
        // deliberately — coord liveness is a property of the fleet, not of
        // this runner's session population, so a runner with no live session
        // (the `continue` below) must still observe it. `on_host_tick`
        // spawns detached and returns immediately, so a slow coord can never
        // delay a session heartbeat, and its own single-flight latch drops a
        // tick rather than stacking probes.
        if let Some(observer) = inner.outside_observer.as_ref() {
            let app = inner
                .app_handle
                .lock()
                .expect("coord_sync app_handle slot poisoned")
                .clone();
            observer.on_host_tick(tick, interval, app);
        }

        let reg = match inner
            .registry
            .lock()
            .expect("coord_sync registry slot poisoned")
            .as_ref()
            .and_then(Weak::upgrade)
        {
            Some(r) => r,
            None => continue,
        };

        let now = Utc::now();
        let snapshot = reg.snapshot();
        let machine_id = reg.machine_id();

        let mut to_stale: Vec<Uuid> = Vec::new();
        let mut to_heartbeat: HashMap<Uuid, ()> = HashMap::new();

        for desc in snapshot {
            // Already closed — skip.
            if matches!(desc.state, SessionState::Closed) {
                continue;
            }
            let last = desc.last_heartbeat_at.unwrap_or(desc.started_at);
            let elapsed = (now - last)
                .to_std()
                .unwrap_or_else(|_| Duration::from_secs(0));

            // NOTE (plan A3): the runner deliberately does NOT auto-close /
            // DELETE an abandoned session here. When heartbeats cease (runner
            // stopped/crashed/slept), coord's own watcher ages the row
            // (Active→Stale at 600s, →Closed at 1800s). Self-closing at a
            // shorter local threshold would race coord and prematurely DELETE
            // a session coord still considers live. The local Stale flip below
            // is a UI affordance only — it never emits a DELETE.
            if elapsed >= inner.stale && !matches!(desc.state, SessionState::Stale) {
                to_stale.push(desc.id);
            }
            // Always emit a heartbeat row for active/stale sessions —
            // the drain loop folds it into a PATCH and the row's
            // `last_heartbeat_at` moves forward on success, eventually
            // pulling the session out of `Stale`.
            if matches!(
                desc.state,
                SessionState::Active | SessionState::Stale | SessionState::PendingResolution
            ) {
                to_heartbeat.insert(desc.id, ());
            }
        }

        // Phase 3: flip local state for stale sessions so the UI tile
        // greys out even when coord is unreachable.
        for id in to_stale {
            reg.set_state(id, SessionState::Stale);
        }

        // Emit heartbeat outbox rows. The drain loop picks them up on
        // its next tick and PATCHes coord with `{heartbeat: true}`.
        //
        // ONE batched append + ONE fsync for the whole sweep (plan
        // `2026-07-28-runner-many-sessions-performance` §7a/B6). The per-row
        // `record` loop this replaces cost one fsync per live session per
        // tick. This is purely the runner's local write path — each session
        // still gets its own row and its own `PATCH /sessions/:id`, so it
        // carries no coord-side dependency (that is Phase 7b).
        if !to_heartbeat.is_empty() {
            let events: Vec<OutboxEvent> = to_heartbeat
                .keys()
                .map(|id| {
                    OutboxEvent::new(
                        machine_id,
                        *id,
                        SessionEventKind::Heartbeat,
                        json!({ "id": id, "at": now }),
                    )
                })
                .collect();
            let count = events.len();
            if let Err(e) = inner.outbox.record_batch(events) {
                tracing::warn!(
                    sessions = count,
                    error = %e,
                    "coord_sync: heartbeat outbox write failed"
                );
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session::transport::{DynTransport, Transport, TransportError, TransportHandle};

    /// `commit_report` presents and names ONE scope: the machine pin
    /// backfills an `Unresolved` session only on a single-bound device whose
    /// credential store holds the pin — and then as `Owned(pin)`, so the bearer
    /// is pin's own slot — while the session's own tenant wins whenever it is
    /// declared, without reading the pin or the binding count.
    #[test]
    fn commit_report_backfills_the_pin_only_when_presentable_and_single_bound() {
        let pin = Uuid::from_u128(0xA1);
        let session = Uuid::from_u128(0xB2);
        let bound = |t: &Uuid| *t == pin;
        let unbound = |_: &Uuid| false;
        let no_pin_read = || -> Option<Uuid> { panic!("pin read off the Unresolved arm") };
        let no_count_read = || -> usize { panic!("binding count read off the Unresolved arm") };

        // The session's own tenant wins; neither the pin nor the count is read.
        assert_eq!(
            commit_report_scope(
                TenantScope::Owned(session),
                no_pin_read,
                no_count_read,
                &bound
            ),
            TenantScope::Owned(session)
        );
        // Single-bound, pin presentable: the pin is both named AND presented.
        let backfilled = commit_report_scope(TenantScope::Unresolved, || Some(pin), || 1, &bound);
        assert_eq!(backfilled, TenantScope::Owned(pin));
        assert_eq!(backfilled.declared_tenant(), Some(pin));
        // Single-bound, pin NOT presentable: `Unbacked` — nothing named and
        // nothing presented (not the D2 default slot `Unresolved` would send).
        let unbacked = commit_report_scope(TenantScope::Unresolved, || Some(pin), || 1, &unbound);
        assert_eq!(unbacked, TenantScope::Unbacked(pin));
        assert_eq!(unbacked.declared_tenant(), None);
        // Multi-bound: stays `Unresolved` — no bearer is sent, nothing named.
        assert_eq!(
            commit_report_scope(TenantScope::Unresolved, || Some(pin), || 2, &bound),
            TenantScope::Unresolved
        );
        // No pin, single-bound: `Device` — the default slot, nothing named
        // (the single-tenant shape, unchanged).
        assert_eq!(
            commit_report_scope(TenantScope::Unresolved, || None, || 1, &bound),
            TenantScope::Device
        );
        // No pin, multi-bound: stays `Unresolved`.
        assert_eq!(
            commit_report_scope(TenantScope::Unresolved, || None, || 2, &bound),
            TenantScope::Unresolved
        );
    }

    // Phase 4 of plan 2026-11-05-finish-synced-is-stamped-on-a-2xx-that-did-
    // not-move-session-status: drain-level tests of the observed finish ACK:
    // `session/coord_sync/tests/finish_ack_drain_tests.rs`.
    mod finish_ack_drain_tests;

    // The arming tests of the change below, which also build without it:
    // `session/coord_sync/tests/drain_arming_tests.rs`.
    mod drain_arming_tests;

    // Which chains a tick runs first, and for how long:
    // `session/coord_sync/tests/drain_order_tests.rs`.
    mod drain_order_tests;

    /// Every kind the coord session drain pushes — shared by the dispatch-arm
    /// guard and the credential-scope test so the two cannot cover different
    /// sets. Excluded: `MemoryRecord` (written to its own `memory-outbox.jsonl`;
    /// this drain never sees it), and `HandoffRequest` / `AttachRequest`
    /// (never pushed by the runner — they fall to `push_record`'s ACK-drop
    /// catch-all on purpose).
    const DRAINED_KINDS: [SessionEventKind; 23] = [
        SessionEventKind::Started,
        SessionEventKind::StateChange,
        SessionEventKind::Closed,
        SessionEventKind::Heartbeat,
        SessionEventKind::ClaimStolen,
        SessionEventKind::OutputChunk,
        SessionEventKind::CommitReport,
        SessionEventKind::Progress,
        SessionEventKind::HelperTaskCreated,
        SessionEventKind::RestoreRecord,
        SessionEventKind::GateRegistration,
        SessionEventKind::FindingPosted,
        SessionEventKind::Finished,
        SessionEventKind::CoordTransportRung,
        SessionEventKind::AgentNotification,
        SessionEventKind::OperatorTouch,
        SessionEventKind::OperatorInput,
        SessionEventKind::SpawnFailedReport,
        SessionEventKind::LaunchConsumedAck,
        SessionEventKind::SessionRun,
        SessionEventKind::UsageTotals,
        SessionEventKind::OperatorTouchClose,
        SessionEventKind::LifecycleEvent,
    ];

    /// SOURCE GUARD: every session-outbox event kind has a dispatch arm.
    ///
    /// The drain matches on `&str`, not on [`SessionEventKind`], and its
    /// fallthrough **quietly ACKs and drops** ("so the file doesn't grow"). So a
    /// new variant added to the enum but missed here COMPILES CLEANLY and
    /// silently discards every event of that kind — no exhaustiveness error, no
    /// warning, and no failing test unless one is written on purpose. This is
    /// that test.
    ///
    /// `MemoryRecord` is deliberately excluded: it is written to its own
    /// `memory-outbox.jsonl` and the coord session drain never sees it. Any
    /// OTHER kind reaching this list without an arm is a silent data-loss bug.
    #[test]
    fn every_session_outbox_kind_has_a_dispatch_arm() {
        let src = include_str!("coord_sync.rs");
        // Isolate the dispatch match so an arm name appearing in a doc comment
        // elsewhere cannot satisfy the assertion.
        let dispatch = src
            .split_once("async fn push_record")
            .expect("the dispatch function must exist")
            .1;

        for kind in DRAINED_KINDS {
            let arm = format!("\"{}\" =>", kind.as_str());
            assert!(
                dispatch.contains(&arm),
                "SessionEventKind::{kind:?} (wire {:?}) has NO dispatch arm — the \
                 `other =>` fallthrough will ACK and DROP every one of these \
                 silently. Add the arm in push_record.",
                kind.as_str()
            );
        }
        // `SessionEventKind::GateContinuationOutcome`, by its wire name.
        assert!(
            dispatch.contains("\"gate_continuation_outcome\" =>"),
            "gate_continuation_outcome has NO dispatch arm — the catch-all would ACK and \
             DROP the only record of a consume"
        );
    }

    /// The finished marker must ride `PATCH /sessions/:id`, where the target is
    /// the URL PATH. Routing it through `coord_report_status` instead would
    /// reintroduce the peer-clobber trap: an omitted `claude_code_session_id`
    /// there resolves to the DEVICE's most-recently-started active session,
    /// which on a multi-session box is usually a peer's row.
    #[test]
    fn finished_rides_the_path_addressed_patch_not_a_device_wide_write() {
        let src = include_str!("coord_sync.rs");
        let dispatch = src
            .split_once("async fn push_record")
            .expect("the dispatch function must exist")
            .1;
        let arm = dispatch
            .split_once("\"finished\" =>")
            .expect("the finished arm must exist")
            .1;
        // Bound the scan to this arm's body.
        let body = match arm.find("\n        \"") {
            Some(end) => arm.get(..end).unwrap_or(arm),
            None => crate::str_utils::truncate_str(arm, 1200),
        };

        assert!(
            body.contains("{base}/sessions/{}") && body.contains("rec.session_id"),
            "the finished write must address the session by PATH: {body}"
        );
        assert!(
            body.contains(".patch(&url)"),
            "the finished write must be a PATCH, matching the progress arm: {body}"
        );
        // The body is built by `finished_body` (which also carries the mark's
        // time — pinned by `finished_body_carries_the_marks_own_time_as_last_progress_at`).
        assert!(
            body.contains("finished_body(&rec.payload)"),
            "the finished arm must send the finished body: {body}"
        );
        assert_eq!(
            finished_body(&json!({}))["progress"]["session_status"],
            "finished",
            "the body must set coord's WORK axis to finished"
        );
    }
    use crate::session::{Intent, RowTenant, SessionKind, SessionRegistry, SessionTransports};
    use axum::{
        extract::{Path as AxumPath, State as AxumState},
        http::StatusCode as AxumStatus,
        response::IntoResponse,
        routing::{get, patch, post},
        Json, Router,
    };
    use std::sync::Arc;
    use tokio::net::TcpListener;
    use tokio::sync::Mutex as TokMutex;

    use crate::test_env::env_lock;

    /// In-memory transport that lets sessions start without touching
    /// PTY / Claude / workflow subsystems.
    struct NoopTransport(SessionKind);
    impl Transport for NoopTransport {
        fn start(&self, _intent: &Intent) -> Result<TransportHandle, TransportError> {
            Ok(TransportHandle::Pty {
                terminal_id: format!("noop-{:?}", self.0),
            })
        }
        fn write_input(&self, _h: &TransportHandle, _b: &[u8]) -> Result<(), TransportError> {
            Ok(())
        }
        fn resize(&self, _h: &TransportHandle, _c: u16, _r: u16) -> Result<(), TransportError> {
            Ok(())
        }
        fn close(&self, _h: &TransportHandle) -> Result<(), TransportError> {
            Ok(())
        }
        /// No PTY behind this fake, so nothing to tap — these tests exercise
        /// the coord-sync outbox, not output streaming.
        fn tap_output(
            &self,
            _h: &TransportHandle,
        ) -> Option<tokio::sync::broadcast::Receiver<String>> {
            None
        }
    }

    fn make_test_intent() -> Intent {
        Intent {
            kind: SessionKind::TerminalShell,
            purpose: "coord-sync test".into(),
            repo: Some("qontinui-runner".into()),
            branch: Some("feat/coord-sync".into()),
            work_unit_slug: None,
            plan_slug: None,
            correlation_topic: None,
            page_id: None,
            declared_paths: vec![],
            share_output: false,
            redact_secrets: None,
            tenant_id: None,
        }
    }

    /// Per-test recorder: every coord call lands here so the test can
    /// assert on count + body.
    #[derive(Default)]
    struct CoordRecorder {
        posts: Vec<JsonValue>,
        patches: Vec<(Uuid, JsonValue)>,
        deletes: Vec<Uuid>,
        steals: Vec<(Uuid, JsonValue)>,
        outputs: Vec<(Uuid, JsonValue)>,
        events: Vec<(Uuid, JsonValue)>,
        /// `(slug, body)` per accepted
        /// `POST /coord/work-units/:slug/register-gate`.
        gates: Vec<(String, JsonValue)>,
        /// The `X-Coord-Caller-Session` each accepted register-gate carried,
        /// index-aligned with `gates` (`None` = no header).
        gate_callers: Vec<Option<String>>,
        /// Bodies accepted by `POST /coord/work-units/upsert`.
        unit_upserts: Vec<JsonValue>,
        /// Bodies accepted by `POST /coord/agent-findings`.
        findings: Vec<JsonValue>,
        /// When true, register-gate answers 404 `work_unit_not_found` for any
        /// slug no upsert has created yet — the shape that drives the lazy
        /// `work_unit_upsert` bootstrap.
        gate_needs_work_unit: bool,
        /// Slugs `POST /coord/work-units/upsert` has created.
        upserted_slugs: Vec<String>,
        /// When true, `POST /coord/agent-findings` answers coord's graceful
        /// degradation: 200 with `{"posted": false}` (the `coord_findings`
        /// migration is not applied).
        findings_degraded: bool,
        /// Bodies accepted by `POST /coord/agent-notifications`.
        notifications: Vec<JsonValue>,
        /// Every `POST /coord/agent-notifications` attempt, accepted or not.
        notification_attempts: usize,
        /// When true, `POST /coord/agent-notifications` refuses a body carrying
        /// `undo` exactly as a coord predating the field does: 400
        /// `invalid_body` naming the unknown field.
        notifications_reject_undo: bool,
        /// When true, the next POST returns 409 + a synthetic row.
        next_post_conflict: bool,
        /// When >0, the next N POSTs return 500.
        next_post_5xx: usize,
        /// `POST /sessions` for any of these session ids ALWAYS answers 500 —
        /// one poisoned session among healthy ones.
        poison_post_ids: Vec<Uuid>,
        /// When true, `POST /sessions` answers coord's unauthenticated 401.
        post_unauthorized: bool,
        /// When true, `POST /sessions`, `PATCH /sessions/:id` and
        /// `POST /coord/agent-findings` all answer 500 — coord down.
        fail_all: bool,
        /// Milliseconds `POST /sessions` sleeps before answering.
        post_delay_ms: u64,
        /// The `Authorization` header each `POST /sessions` carried, in order
        /// (`None` = went out unauthenticated).
        post_auth: Vec<Option<String>>,
        /// `PATCH /sessions/:id` for any of these session ids ALWAYS answers
        /// 502 — an overloaded gateway in front of one session's rows.
        poison_patch_ids: Vec<Uuid>,
        /// `PATCH /sessions/:id` carrying a `state` field for any of these
        /// session ids answers 502 — a failing `state_change` / `closed`
        /// while that session's plain heartbeats still go through.
        poison_state_patch_ids: Vec<Uuid>,
        /// When >0, the next N PATCHes return 500. Each attempt decrements it,
        /// so `budget - remaining` counts how many pushes were actually
        /// issued — which is how the bounded-parallel drain is asserted.
        next_patch_5xx: usize,
        /// When >0, the next N PATCHes return 429 (coord / edge rate limit),
        /// recording nothing — a PATCH in `patches` is one that was accepted.
        next_patch_429: usize,
        /// When >0, the next N `POST /sessions` return 429, recording nothing.
        next_post_429: usize,
        /// When set, EVERY `POST /sessions/:id/output` answers 429 with this
        /// raw body, recording nothing in `outputs` — a standing tenant answer
        /// such as coord's `transcript_sync_disabled`, not a one-off pace.
        output_429_body: Option<String>,
        /// How many output POSTs were answered from `output_429_body`.
        output_429_served: usize,
        /// When true, every PATCH answers coord's 403
        /// `close_requires_device_identity`, recording nothing.
        patch_forbidden: bool,
        /// The `Authorization` header each ACCEPTED `PATCH /sessions/:id`
        /// carried, index-aligned with `patches` (`None` = unauthenticated).
        patch_auth: Vec<Option<String>>,
        /// A `PATCH /sessions/:id` re-keying the row onto any of these harness
        /// ids answers coord's `409 harness_session_already_bound` (another
        /// ACTIVE row on the device holds it), recording the attempt.
        rekey_conflict_ids: Vec<String>,
        /// When true, every PATCH returns 404 (simulates a GC'd / missing
        /// coord row — drives the R2 resume 404-fallback path).
        patch_returns_404: bool,
        /// When set (and `patch_returns_404` is not), every PATCH answers
        /// this status instead of 200 — drives the resume-probe refusal arm.
        patch_status: Option<u16>,
        /// When set, a PATCH carrying `progress.session_status: "finished"`
        /// answers this `(status, raw JSON body)` instead of the default 200
        /// whose body echoes the row as coord re-hydrates it — drives the
        /// unconfirmed-finish arms (a row reading `working`, an absent
        /// `session_status`, a 503, a 422 refusal). Still recorded in
        /// `patches` (it was received).
        finished_answer: Option<(u16, String)>,
        /// The `tenant_id` field of a 2xx PATCH answer: `None` omits it (the
        /// field-absent arm), `Some(v)` sends `v` verbatim (a non-UUID string
        /// drives the unparseable arm).
        patch_tenant: Option<serde_json::Value>,
        /// When set, `POST /sessions/:id/events` answers this status instead
        /// of 201 (still recording the body) — drives the mirror-drop arms
        /// (404 unknown session id, 405 no ingest route).
        events_status: Option<u16>,
        /// Bodies accepted by `POST /coord/sessions/operator-touch`.
        operator_touches: Vec<JsonValue>,
        /// Bodies accepted by `POST /coord/sessions/operator-input`.
        operator_inputs: Vec<JsonValue>,
        /// When set, `POST /coord/sessions/operator-input` answers this
        /// `(status, raw JSON body)` instead of `200 {"recorded": true}`
        /// (still recording the body) — drives the delivery arms.
        operator_input_answer: Option<(u16, String)>,
        /// Bodies POSTed to `/coord/session-runs` (run ledger, Phase 4).
        session_runs: Vec<JsonValue>,
        /// When set, `/coord/session-runs` answers this status instead of
        /// 200 — a coord build that predates the route (404/405).
        session_runs_status: Option<u16>,
        /// Answered (front first) before `session_runs_status` applies — a
        /// scripted sequence, e.g. two 5xx then success.
        session_runs_script: std::collections::VecDeque<u16>,
        /// Whether a `200` from `/coord/session-runs` says that coord holds
        /// another end for the run and kept it.
        session_runs_end_conflict: bool,
        /// The `Authorization` header each `/coord/session-runs` POST carried.
        session_run_auth: Vec<Option<String>>,
        /// `(claude_code_session_id, body)` per ACCEPTED
        /// `POST /coord/sessions/:id/usage`.
        usage_posts: Vec<(Uuid, JsonValue)>,
        /// Every `POST /coord/sessions/:id/usage` attempt, accepted or not.
        usage_attempts: usize,
        /// When set, the usage route answers this status and records nothing
        /// (503 = coord's usage table not migrated; 404 = no route).
        usage_status: Option<u16>,
        /// Bodies accepted by `POST /coord/sessions/operator-touch/close`.
        operator_touch_closes: Vec<JsonValue>,
        /// `(session id, body)` per accepted
        /// `POST /sessions/:id/lifecycle-events`.
        lifecycle_events: Vec<(Uuid, JsonValue)>,
        /// When >0, the next N of them answer 500.
        lifecycle_events_5xx: usize,
        /// Answered to the next ones, the last status first, before any is taken.
        lifecycle_events_refused: Vec<u16>,
    }

    impl CoordRecorder {
        fn new() -> Arc<TokMutex<Self>> {
            Arc::new(TokMutex::new(Self::default()))
        }
    }

    /// Spin up a fake coord server. Returns the base URL + the recorder.
    async fn spawn_fake_coord() -> (String, Arc<TokMutex<CoordRecorder>>) {
        let rec = CoordRecorder::new();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let app: Router = Router::new()
            .route(
                "/sessions",
                post(
                    |AxumState(state): AxumState<Arc<TokMutex<CoordRecorder>>>,
                     headers: axum::http::HeaderMap,
                     Json(body): Json<JsonValue>| async move {
                        let delay = state.lock().await.post_delay_ms;
                        if delay > 0 {
                            tokio::time::sleep(Duration::from_millis(delay)).await;
                        }
                        let mut g = state.lock().await;
                        if g.fail_all {
                            return (
                                AxumStatus::INTERNAL_SERVER_ERROR,
                                Json(json!({"error": "fake-down"})),
                            )
                                .into_response();
                        }
                        g.post_auth.push(
                            headers
                                .get("authorization")
                                .and_then(|v| v.to_str().ok())
                                .map(str::to_string),
                        );
                        if g.next_post_429 > 0 {
                            g.next_post_429 -= 1;
                            return (
                                AxumStatus::TOO_MANY_REQUESTS,
                                Json(json!({"error": "rate_limited"})),
                            )
                                .into_response();
                        }
                        if g.next_post_5xx > 0 {
                            g.next_post_5xx -= 1;
                            return (
                                AxumStatus::INTERNAL_SERVER_ERROR,
                                Json(json!({"error": "fake-5xx"})),
                            )
                                .into_response();
                        }
                        let body_id = body
                            .get("id")
                            .and_then(|v| v.as_str())
                            .and_then(|s| Uuid::parse_str(s).ok());
                        if body_id.is_some_and(|id| g.poison_post_ids.contains(&id)) {
                            return (
                                AxumStatus::INTERNAL_SERVER_ERROR,
                                Json(json!({"error": "fake-poison"})),
                            )
                                .into_response();
                        }
                        if g.post_unauthorized {
                            return (
                                AxumStatus::UNAUTHORIZED,
                                Json(json!({"error": "operator context missing; SSO required"})),
                            )
                                .into_response();
                        }
                        if g.next_post_conflict {
                            g.next_post_conflict = false;
                            g.posts.push(body.clone());
                            return (
                                AxumStatus::CONFLICT,
                                Json(json!({
                                    "id": body.get("id"),
                                    "device_id": "aaaaaaaa-aaaa-aaaa-aaaa-aaaaaaaaaaaa",
                                    "intent": body.get("intent"),
                                })),
                            )
                                .into_response();
                        }
                        g.posts.push(body.clone());
                        (AxumStatus::CREATED, Json(body)).into_response()
                    },
                ),
            )
            .route(
                "/sessions/{id}",
                patch(
                    |AxumState(state): AxumState<Arc<TokMutex<CoordRecorder>>>,
                     AxumPath(id): AxumPath<Uuid>,
                     headers: axum::http::HeaderMap,
                     Json(body): Json<JsonValue>| async move {
                        let mut g = state.lock().await;
                        if g.fail_all {
                            return (
                                AxumStatus::INTERNAL_SERVER_ERROR,
                                Json(json!({"error": "fake-down"})),
                            )
                                .into_response();
                        }
                        if g.poison_state_patch_ids.contains(&id) && body.get("state").is_some() {
                            return (AxumStatus::BAD_GATEWAY, Json(json!({"error": "fake-502"})))
                                .into_response();
                        }
                        if g.poison_patch_ids.contains(&id) {
                            return (AxumStatus::BAD_GATEWAY, Json(json!({"error": "fake-502"})))
                                .into_response();
                        }
                        if g.next_patch_5xx > 0 {
                            g.next_patch_5xx -= 1;
                            return (
                                AxumStatus::INTERNAL_SERVER_ERROR,
                                Json(json!({"error": "fake-5xx"})),
                            )
                                .into_response();
                        }
                        if g.next_patch_429 > 0 {
                            g.next_patch_429 -= 1;
                            return (
                                AxumStatus::TOO_MANY_REQUESTS,
                                Json(json!({"error": "rate_limited"})),
                            )
                                .into_response();
                        }
                        if g.patch_forbidden {
                            return (
                                AxumStatus::FORBIDDEN,
                                Json(json!({"error": "close_requires_device_identity"})),
                            )
                                .into_response();
                        }
                        g.patches.push((id, body.clone()));
                        if body
                            .get("claude_code_session_id")
                            .and_then(|v| v.as_str())
                            .is_some_and(|c| g.rekey_conflict_ids.iter().any(|x| x == c))
                        {
                            return (
                                AxumStatus::CONFLICT,
                                Json(json!({
                                    "error": "harness_session_already_bound",
                                    "detail": "another active session on this device holds it",
                                })),
                            )
                                .into_response();
                        }
                        g.patch_auth.push(
                            headers
                                .get("authorization")
                                .and_then(|v| v.to_str().ok())
                                .map(str::to_string),
                        );
                        if g.patch_returns_404 {
                            return (
                                AxumStatus::NOT_FOUND,
                                Json(json!({"error": "session not found"})),
                            )
                                .into_response();
                        }
                        if let Some(code) = g.patch_status {
                            return (
                                AxumStatus::from_u16(code).unwrap(),
                                Json(json!({"error": "refused"})),
                            )
                                .into_response();
                        }
                        let reported = body
                            .get("progress")
                            .and_then(|p| p.get("session_status"))
                            .cloned();
                        if reported.as_ref().and_then(JsonValue::as_str) == Some("finished") {
                            if let Some((code, raw)) = g.finished_answer.clone() {
                                return (
                                    AxumStatus::from_u16(code).unwrap(),
                                    [(axum::http::header::CONTENT_TYPE, "application/json")],
                                    raw,
                                )
                                    .into_response();
                            }
                        }
                        let mut answer = json!({"id": id});
                        if let Some(t) = g.patch_tenant.clone() {
                            answer["tenant_id"] = t;
                        }
                        // coord answers with the row re-hydrated after the
                        // write, so a progress report that landed reads back
                        // its own status.
                        if let Some(status) = reported {
                            answer["session_status"] = status;
                        }
                        (AxumStatus::OK, Json(answer)).into_response()
                    },
                )
                .delete(
                    |AxumState(state): AxumState<Arc<TokMutex<CoordRecorder>>>,
                     AxumPath(id): AxumPath<Uuid>| async move {
                        state.lock().await.deletes.push(id);
                        (AxumStatus::OK, Json(json!({"id": id}))).into_response()
                    },
                ),
            )
            .route(
                "/sessions/{id}/steal",
                post(
                    |AxumState(state): AxumState<Arc<TokMutex<CoordRecorder>>>,
                     AxumPath(id): AxumPath<Uuid>,
                     Json(body): Json<JsonValue>| async move {
                        state.lock().await.steals.push((id, body.clone()));
                        (AxumStatus::OK, Json(json!({"id": id}))).into_response()
                    },
                ),
            )
            .route(
                "/sessions/{id}/output",
                post(
                    |AxumState(state): AxumState<Arc<TokMutex<CoordRecorder>>>,
                     AxumPath(id): AxumPath<Uuid>,
                     Json(body): Json<JsonValue>| async move {
                        let mut g = state.lock().await;
                        if let Some(refusal) = g.output_429_body.clone() {
                            g.output_429_served += 1;
                            return (
                                AxumStatus::TOO_MANY_REQUESTS,
                                [(axum::http::header::CONTENT_TYPE, "application/json")],
                                refusal,
                            )
                                .into_response();
                        }
                        g.outputs.push((id, body.clone()));
                        (AxumStatus::OK, Json(json!({"id": id}))).into_response()
                    },
                ),
            )
            .route(
                "/sessions/{id}/events",
                post(
                    |AxumState(state): AxumState<Arc<TokMutex<CoordRecorder>>>,
                     AxumPath(id): AxumPath<Uuid>,
                     Json(body): Json<JsonValue>| async move {
                        let mut g = state.lock().await;
                        g.events.push((id, body.clone()));
                        let status = g
                            .events_status
                            .and_then(|s| AxumStatus::from_u16(s).ok())
                            .unwrap_or(AxumStatus::CREATED);
                        (status, Json(json!({"id": id}))).into_response()
                    },
                ),
            )
            .route(
                "/coord/work-units/upsert",
                post(
                    |AxumState(state): AxumState<Arc<TokMutex<CoordRecorder>>>,
                     Json(body): Json<JsonValue>| async move {
                        let mut g = state.lock().await;
                        if let Some(slug) = body.get("slug").and_then(JsonValue::as_str) {
                            g.upserted_slugs.push(slug.to_string());
                        }
                        g.unit_upserts.push(body.clone());
                        (AxumStatus::OK, Json(body)).into_response()
                    },
                ),
            )
            .route(
                "/coord/work-units/{slug}/register-gate",
                post(
                    |AxumState(state): AxumState<Arc<TokMutex<CoordRecorder>>>,
                     AxumPath(slug): AxumPath<String>,
                     headers: axum::http::HeaderMap,
                     Json(body): Json<JsonValue>| async move {
                        let caller = headers
                            .get("x-coord-caller-session")
                            .and_then(|v| v.to_str().ok())
                            .map(str::to_string);
                        let mut g = state.lock().await;
                        if g.gate_needs_work_unit && !g.upserted_slugs.iter().any(|s| *s == slug) {
                            // Byte-shape of coord's own refusal
                            // (`api::gate_routes::register_unit_gate`).
                            return (
                                AxumStatus::NOT_FOUND,
                                Json(json!({
                                    "error": "work_unit_not_found",
                                    "message": "no work unit with this slug in your tenant; \
                                                create it first via POST /coord/work-units/upsert",
                                })),
                            )
                                .into_response();
                        }
                        g.gates.push((slug, body));
                        g.gate_callers.push(caller);
                        (
                            AxumStatus::CREATED,
                            Json(json!({
                                "gate_id": "11111111-1111-1111-1111-111111111111",
                            })),
                        )
                            .into_response()
                    },
                ),
            )
            .route(
                "/coord/agent-findings",
                post(
                    |AxumState(state): AxumState<Arc<TokMutex<CoordRecorder>>>,
                     Json(body): Json<JsonValue>| async move {
                        let mut g = state.lock().await;
                        if g.fail_all {
                            return (
                                AxumStatus::INTERNAL_SERVER_ERROR,
                                Json(json!({"error": "fake-down"})),
                            )
                                .into_response();
                        }
                        if g.findings_degraded {
                            return (
                                AxumStatus::OK,
                                Json(json!({
                                    "posted": false,
                                    "reason": "coord.findings is not provisioned yet",
                                })),
                            )
                                .into_response();
                        }
                        g.findings.push(body.clone());
                        (AxumStatus::CREATED, Json(json!({"posted": true}))).into_response()
                    },
                ),
            )
            .route(
                "/coord/agent-notifications",
                post(
                    |AxumState(state): AxumState<Arc<TokMutex<CoordRecorder>>>,
                     Json(body): Json<JsonValue>| async move {
                        let mut g = state.lock().await;
                        g.notification_attempts += 1;
                        if g.notifications_reject_undo && body.get("undo").is_some() {
                            // Byte-shape of coord's own deserializer refusal
                            // (`notifications::post_agent_notification`).
                            return (
                                AxumStatus::BAD_REQUEST,
                                Json(json!({
                                    "error": "invalid_body",
                                    "detail": "Failed to deserialize the JSON body into the \
                                               target type: unknown field `undo`, expected one \
                                               of `action`, `artifact`, `reversible`, `checks`, \
                                               `repo`, `pr_number`, `actor`",
                                    "message": "`kind` is not a parameter of this door",
                                })),
                            )
                                .into_response();
                        }
                        if body.get("action").and_then(JsonValue::as_str) == Some("bogus") {
                            return (
                                AxumStatus::BAD_REQUEST,
                                Json(json!({"error": "unknown_action"})),
                            )
                                .into_response();
                        }
                        g.notifications.push(body.clone());
                        (
                            AxumStatus::OK,
                            Json(json!({
                                "notification_id": "22222222-2222-2222-2222-222222222222",
                                "kind": "agent_took_sensitive_action",
                                "summary": "agent force-pushed feat/x",
                            })),
                        )
                            .into_response()
                    },
                ),
            )
            .route(
                "/coord/session-runs",
                post(
                    |AxumState(state): AxumState<Arc<TokMutex<CoordRecorder>>>,
                     headers: axum::http::HeaderMap,
                     Json(body): Json<JsonValue>| async move {
                        let mut g = state.lock().await;
                        g.session_runs.push(body.clone());
                        g.session_run_auth.push(
                            headers
                                .get("authorization")
                                .and_then(|v| v.to_str().ok())
                                .map(str::to_string),
                        );
                        let code = g.session_runs_script.pop_front().or(g.session_runs_status);
                        let status = code
                            .and_then(|c| AxumStatus::from_u16(c).ok())
                            .unwrap_or(AxumStatus::OK);
                        let answer = if status.is_success() {
                            json!({ "ok": true, "end_conflict": g.session_runs_end_conflict })
                        } else {
                            json!({ "ok": false })
                        };
                        (status, Json(answer)).into_response()
                    },
                ),
            )
            .route(
                "/coord/sessions/operator-touch",
                post(
                    |AxumState(state): AxumState<Arc<TokMutex<CoordRecorder>>>,
                     Json(body): Json<JsonValue>| async move {
                        let mut g = state.lock().await;
                        g.operator_touches.push(body.clone());
                        (
                            AxumStatus::OK,
                            Json(json!({
                                "recorded": true,
                                "session_id": JsonValue::Null,
                            })),
                        )
                            .into_response()
                    },
                ),
            )
            .route(
                "/sessions/{id}/lifecycle-events",
                post(
                    |AxumState(state): AxumState<Arc<TokMutex<CoordRecorder>>>,
                     AxumPath(id): AxumPath<Uuid>,
                     Json(body): Json<JsonValue>| async move {
                        let mut g = state.lock().await;
                        if let Some(status) = g.lifecycle_events_refused.pop() {
                            return AxumStatus::from_u16(status).unwrap();
                        }
                        if g.lifecycle_events_5xx > 0 {
                            g.lifecycle_events_5xx -= 1;
                            return AxumStatus::INTERNAL_SERVER_ERROR;
                        }
                        g.lifecycle_events.push((id, body));
                        AxumStatus::CREATED
                    },
                ),
            )
            .route(
                "/coord/sessions/operator-touch/close",
                post(
                    |AxumState(state): AxumState<Arc<TokMutex<CoordRecorder>>>,
                     Json(body): Json<JsonValue>| async move {
                        let mut g = state.lock().await;
                        g.operator_touch_closes.push(body.clone());
                        (AxumStatus::OK, Json(json!({ "outcome": "closed" }))).into_response()
                    },
                ),
            )
            .route(
                "/coord/sessions/operator-input",
                post(
                    |AxumState(state): AxumState<Arc<TokMutex<CoordRecorder>>>,
                     Json(body): Json<JsonValue>| async move {
                        let mut g = state.lock().await;
                        g.operator_inputs.push(body.clone());
                        if let Some((code, raw)) = g.operator_input_answer.clone() {
                            return (
                                AxumStatus::from_u16(code).unwrap(),
                                [(axum::http::header::CONTENT_TYPE, "application/json")],
                                raw,
                            )
                                .into_response();
                        }
                        (AxumStatus::OK, Json(json!({ "recorded": true }))).into_response()
                    },
                ),
            )
            .route(
                "/coord/sessions/{id}/usage",
                post(
                    |AxumState(state): AxumState<Arc<TokMutex<CoordRecorder>>>,
                     AxumPath(id): AxumPath<Uuid>,
                     Json(body): Json<JsonValue>| async move {
                        let mut g = state.lock().await;
                        g.usage_attempts += 1;
                        if let Some(code) = g.usage_status {
                            return (
                                AxumStatus::from_u16(code).unwrap(),
                                Json(json!({"error": "fake-usage-status"})),
                            )
                                .into_response();
                        }
                        g.usage_posts.push((id, body));
                        (AxumStatus::OK, Json(json!({"upserted": true}))).into_response()
                    },
                ),
            )
            .with_state(rec.clone());

        let rec_clone = rec.clone();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        (format!("http://{}", addr), rec_clone)
    }

    fn build_outbox(dir: &std::path::Path) -> Arc<OutboxWriter> {
        Arc::new(OutboxWriter::open(dir.join("outbox.jsonl")).unwrap())
    }

    fn build_registry(coord: CoordSync) -> Arc<SessionRegistry> {
        let transports = SessionTransports {
            pty: Arc::new(NoopTransport(SessionKind::TerminalShell)) as DynTransport,
            claude_cli: Arc::new(NoopTransport(SessionKind::TerminalClaude)) as DynTransport,
            workflow: Arc::new(NoopTransport(SessionKind::Workflow)) as DynTransport,
        };
        let registry = SessionRegistry::new(Uuid::new_v4(), transports, coord.clone());
        coord.attach_registry(&registry);
        registry
    }

    /// Wait until `cond` returns true or `timeout` elapses.
    async fn wait_until<F>(timeout: Duration, mut cond: F)
    where
        F: FnMut() -> bool,
    {
        let started = std::time::Instant::now();
        while !cond() {
            if started.elapsed() > timeout {
                panic!("wait_until: timed out after {timeout:?}");
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn drain_pushes_started_event_as_post_sessions() {
        let _amb = crate::test_env::isolated_ambient();
        let dir = tempfile::tempdir().unwrap();
        let outbox = build_outbox(dir.path());
        let (base, rec) = spawn_fake_coord().await;
        let coord = CoordSync::new_for_test(
            outbox.clone(),
            base,
            Duration::from_millis(50),
            Duration::from_secs(10),
        );
        let registry = build_registry(coord.clone());
        // Establish the session (writes the `started` row) BEFORE starting
        // the drain loop. On a multi_thread runtime the loop runs at once;
        // if it polls an empty outbox first it sleeps a full TICK_IDLE (5s)
        // before re-polling, colliding with the 5s budget (~50% flake).
        // Ordering the row first makes the drain's first poll find work.
        let _handle = registry.start(make_test_intent()).unwrap();
        let _drain = coord.start_drain_task();

        wait_until(Duration::from_secs(5), || {
            let r = rec.try_lock();
            r.map(|g| !g.posts.is_empty()).unwrap_or(false)
        })
        .await;

        let g = rec.lock().await;
        assert_eq!(g.posts.len(), 1, "exactly one POST /sessions");
        let body = &g.posts[0];
        assert_eq!(body["session_kind"], "terminal_shell");
        assert_eq!(body["intent"]["purpose"], "coord-sync test");
        assert!(body["id"].as_str().is_some(), "id present");
        assert!(body["device_id"].as_str().is_some(), "device_id present");

        drop(g);
        // Outbox row was ACKed.
        wait_until(Duration::from_secs(3), || {
            outbox.pending().map(|p| p.is_empty()).unwrap_or(false)
        })
        .await;
    }

    /// Transcript coord sync (plan 2026-07-09) — an `output_chunk` outbox
    /// row drains to `POST /sessions/:id/output` carrying
    /// `{chunk_offset, payload_b64, stream}` and is ACKed on 2xx.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn drain_pushes_output_chunk_to_output_endpoint() {
        let _amb = crate::test_env::isolated_ambient();
        let dir = tempfile::tempdir().unwrap();
        let outbox = build_outbox(dir.path());
        let (base, rec) = spawn_fake_coord().await;
        let coord = CoordSync::new_for_test(
            outbox.clone(),
            base,
            Duration::from_millis(50),
            Duration::from_secs(10),
        );
        let _registry = build_registry(coord.clone());

        let machine_id = Uuid::new_v4();
        let session_id = Uuid::new_v4();
        outbox
            .record(
                machine_id,
                session_id,
                SessionEventKind::OutputChunk,
                json!({
                    "stream": "transcript",
                    "chunk_offset": 128,
                    "payload_b64": "aGVsbG8=",
                }),
            )
            .unwrap();
        let _drain = coord.start_drain_task();

        wait_until(Duration::from_secs(5), || {
            let r = rec.try_lock();
            r.map(|g| !g.outputs.is_empty()).unwrap_or(false)
        })
        .await;

        let g = rec.lock().await;
        assert_eq!(g.outputs.len(), 1, "exactly one POST /sessions/:id/output");
        let (posted_id, body) = &g.outputs[0];
        assert_eq!(*posted_id, session_id);
        assert_eq!(body["chunk_offset"], json!(128));
        assert_eq!(body["payload_b64"], json!("aGVsbG8="));
        assert_eq!(body["stream"], json!("transcript"));
        drop(g);

        // The row is ACKed (at-least-once delivery confirmed).
        wait_until(Duration::from_secs(3), || {
            outbox.pending().map(|p| p.is_empty()).unwrap_or(false)
        })
        .await;
    }

    /// ANTI-TRAP TEST (plan
    /// 2026-09-07-no-per-session-record-of-which-transport-rung-carried-a-coord-read,
    /// Phase 1, the whole reason the phase exists).
    ///
    /// `push_record`'s `other =>` catch-all ACKs and DROPS: a kind added to
    /// [`SessionEventKind`] with no arm of its own is written durably to the
    /// outbox, drained, discarded at `debug` level and acked as delivered.
    /// Nothing errors, and `success_metric/coord-mcp-first-rung-reachability`
    /// reads a clean zero.
    ///
    /// So this asserts on the HTTP request coord actually receives, not on a
    /// second list of handled kinds that could drift from the match: delete the
    /// `"coord-transport-rung"` arm and the record falls to the catch-all,
    /// which issues NO request at all, `g.events` stays empty and this test
    /// fails at the `assert_eq!` below.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn drain_pushes_coord_transport_rung_to_events_endpoint() {
        let dir = tempfile::tempdir().unwrap();
        let outbox = build_outbox(dir.path());
        let (base, rec) = spawn_fake_coord().await;
        let coord = CoordSync::new_for_test(
            outbox.clone(),
            base,
            Duration::from_millis(50),
            Duration::from_secs(10),
        );
        let _registry = build_registry(coord.clone());

        let machine_id = Uuid::new_v4();
        let session_id = Uuid::new_v4();
        let agent_session_id = Uuid::new_v4();
        let obs = crate::session::coord_transport_rung::RungObservation::from_declaration(
            Some("loopback_proxy"),
            Some("policy"),
            Some("2"),
            Some("native_mcp"),
            None,
            crate::session::coord_transport_rung::OUTCOME_OK,
            "https://coord.qontinui.io/mcp",
            crate::session::coord_transport_rung::OPERATION_READ,
            Some(agent_session_id),
        );
        outbox
            .record(
                machine_id,
                session_id,
                SessionEventKind::CoordTransportRung,
                obs.payload(),
            )
            .unwrap();
        let _drain = coord.start_drain_task();

        wait_until(Duration::from_secs(5), || {
            let r = rec.try_lock();
            r.map(|g| !g.events.is_empty()).unwrap_or(false)
        })
        .await;

        let g = rec.lock().await;
        assert_eq!(
            g.events.len(),
            1,
            "exactly one POST /sessions/:id/events — an empty `events` here means \
             push_record has no `coord-transport-rung` arm and the row was \
             Ack-DROPPED by the catch-all"
        );
        let (posted_id, body) = &g.events[0];
        assert_eq!(*posted_id, session_id, "the lane is the coord.sessions.id");
        assert_eq!(body["event_kind"], json!("coord-transport-rung"));
        assert!(
            body["seq"].as_i64().is_some(),
            "the outbox allocated the seq"
        );
        assert_eq!(body["payload"]["v"], json!(1));
        assert_eq!(body["payload"]["transport"], json!("loopback_proxy"));
        assert_eq!(body["payload"]["reporter"], json!("policy"));
        assert_eq!(body["payload"]["reporter_step"], json!("2"));
        assert_eq!(body["payload"]["attempted"], json!(["native_mcp"]));
        assert_eq!(body["payload"]["operation"], json!("read"));
        assert_eq!(body["payload"]["outcome"], json!("ok"));
        assert_eq!(body["payload"]["off_cascade"], json!(false));
        assert_eq!(
            body["payload"]["agent_session_id"],
            json!(agent_session_id.to_string()),
            "the runner-observed agent-session anchor rides the payload — it is a \
             DIFFERENT id space from the row's session_id"
        );
        // The row's own columns must not be duplicated into the payload.
        assert!(body["payload"].get("session_id").is_none());
        assert!(body["payload"].get("occurred_at").is_none());
        drop(g);

        // ACKed (at-least-once delivery confirmed).
        wait_until(Duration::from_secs(3), || {
            outbox.pending().map(|p| p.is_empty()).unwrap_or(false)
        })
        .await;
    }

    /// A fake coord serving only `POST /agents/:id/spawn-failed`, answering
    /// each request with the next scripted status (then 200 once the script
    /// is spent) and recording every request it saw.
    async fn spawn_scripted_spawn_failed_coord(
        script: Vec<u16>,
    ) -> (String, Arc<TokMutex<(Vec<u16>, Vec<(Uuid, JsonValue)>)>>) {
        let state = Arc::new(TokMutex::new((script, Vec::new())));
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let app: Router = Router::new()
            .route(
                "/agents/{id}/spawn-failed",
                post(
                    |AxumState(state): AxumState<
                        Arc<TokMutex<(Vec<u16>, Vec<(Uuid, JsonValue)>)>>,
                    >,
                     AxumPath(id): AxumPath<Uuid>,
                     Json(body): Json<JsonValue>| async move {
                        let mut g = state.lock().await;
                        g.1.push((id, body));
                        let status = if g.0.is_empty() { 200 } else { g.0.remove(0) };
                        (
                            AxumStatus::from_u16(status).unwrap(),
                            Json(json!({"agent_id": id})),
                        )
                            .into_response()
                    },
                ),
            )
            .with_state(state.clone());
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        (format!("http://{addr}"), state)
    }

    /// The replay of a spooled spawn-failed report presents the DEVICE
    /// credential the live POST presents, never the synthetic lane's
    /// `Unresolved` scope (which sends no bearer on a multi-bound device, so
    /// coord would class the report unverified and keep the dispatch marker).
    /// Every other kind keeps its record's own scope.
    ///
    /// The source pin at the end is a LEXICAL wiring guard only: it proves
    /// `push_record`'s head calls `push_credential_scope(kind, …)` before the
    /// dispatch match, not what the call returns — the value asserts above it
    /// do that.
    ///
    /// Mutation: in `push_record`, use `record_session_tenant(inner, rec)`
    /// directly (the source pin fails), or return `record_scope` for this kind
    /// in `push_credential_scope` (the value asserts fail).
    #[test]
    fn a_spooled_spawn_failed_report_replays_under_the_device_credential() {
        let t = Uuid::new_v4();
        for record_scope in [
            TenantScope::Unresolved,
            TenantScope::Owned(t),
            TenantScope::Device,
        ] {
            assert_eq!(
                push_credential_scope(SessionEventKind::SpawnFailedReport.as_str(), record_scope),
                TenantScope::Device
            );
            assert_eq!(
                push_credential_scope(SessionEventKind::LaunchConsumedAck.as_str(), record_scope),
                TenantScope::Device
            );
            for other in DRAINED_KINDS.into_iter().filter(|k| {
                *k != SessionEventKind::SpawnFailedReport
                    && *k != SessionEventKind::LaunchConsumedAck
            }) {
                assert_eq!(
                    push_credential_scope(other.as_str(), record_scope),
                    record_scope,
                    "{other:?} must keep its record's own scope"
                );
            }
        }
        let src = include_str!("coord_sync.rs");
        let dispatch = src
            .split_once("async fn push_record(")
            .expect("the dispatch function must exist")
            .1;
        let head = dispatch
            .split_once("let result = match kind {")
            .expect("the dispatch match must exist")
            .0;
        assert!(
            head.contains("let scope = push_credential_scope(kind,"),
            "push_record must route the record scope through push_credential_scope"
        );
    }

    /// A spooled `spawn_failed_report` is replayed to coord's spawn-failed
    /// route EXACTLY once on success — to the agent the payload names, with the
    /// body the live POST would have sent — and a transient 5xx keeps it for a
    /// retry rather than dropping it.
    ///
    /// Mutation: remove the `"spawn_failed_report"` arm from `push_record` (the
    /// catch-all ACK-drops the row: coord sees ZERO requests and the count
    /// assertion fails). Adding the kind to `is_best_effort_kind` is caught by
    /// `a_spooled_spawn_failed_report_outlasts_the_best_effort_budget`, not
    /// here — one 503 is inside that budget.
    #[tokio::test]
    async fn the_drain_replays_a_spooled_spawn_failed_once() {
        let dir = tempfile::tempdir().unwrap();
        let outbox = build_outbox(dir.path());
        // First delivery attempt: coord 503 (transient). Then 200.
        let (base, seen) = spawn_scripted_spawn_failed_coord(vec![503]).await;
        let coord = CoordSync::new_for_test(
            outbox.clone(),
            base,
            Duration::from_millis(50),
            Duration::from_secs(10),
        );
        let _registry = build_registry(coord.clone());

        let agent_id = Uuid::new_v4();
        let body = json!({
            "reason": "deferred_load:thread_pressure:warn:380_over_376",
            "exit_code": null,
            "restarts_attempted": 0,
            "phase": "blocked",
        });
        let spool =
            super::super::closeout_spool::CloseoutSpool::new(outbox.clone(), Uuid::new_v4());
        super::super::spawn_report_spool::spool_spawn_failed(&spool, agent_id, &body)
            .expect("spools");
        let _drain = coord.start_drain_task();

        wait_until(Duration::from_secs(20), || {
            outbox.pending().map(|p| p.is_empty()).unwrap_or(false)
        })
        .await;
        // Let any (wrong) extra replay surface before counting.
        tokio::time::sleep(Duration::from_millis(300)).await;

        let g = seen.lock().await;
        assert_eq!(
            g.1.len(),
            2,
            "one 503 (kept, retried) and one 200 (acked) — never dropped on the \
             transient failure, never re-sent after the ack: {:?}",
            g.1
        );
        for (id, sent) in &g.1 {
            assert_eq!(*id, agent_id, "replayed to the agent the payload names");
            assert_eq!(
                sent, &body,
                "the live POST's body, verbatim, minus agent_id"
            );
        }
    }

    /// More transient failures than the best-effort budget
    /// ([`BEST_EFFORT_MAX_ATTEMPTS`], 3) still end in delivery: the kind is NOT
    /// best-effort, because until coord hears the report it counts the
    /// allocation in flight.
    ///
    /// Mutation: add `SpawnFailedReport` to `is_best_effort_kind` — the row is
    /// Ack-dropped after its third 503, coord never sees the 200 attempt, and
    /// the count assertion (5) fails.
    #[tokio::test]
    async fn a_spooled_spawn_failed_report_outlasts_the_best_effort_budget() {
        const {
            assert!(
                BEST_EFFORT_MAX_ATTEMPTS < 4,
                "the script must exceed the budget"
            )
        };
        let dir = tempfile::tempdir().unwrap();
        let outbox = build_outbox(dir.path());
        let (base, seen) = spawn_scripted_spawn_failed_coord(vec![503, 503, 503, 503]).await;
        let coord = CoordSync::new_for_test(
            outbox.clone(),
            base,
            Duration::from_millis(50),
            Duration::from_secs(10),
        );
        let _registry = build_registry(coord.clone());
        let spool =
            super::super::closeout_spool::CloseoutSpool::new(outbox.clone(), Uuid::new_v4());
        super::super::spawn_report_spool::spool_spawn_failed(
            &spool,
            Uuid::new_v4(),
            &json!({"reason": "deferred_load:thread_pressure:warn:380_over_376", "restarts_attempted": 0}),
        )
        .expect("spools");
        let _drain = coord.start_drain_task();
        // Backoff 1+2+4+8 s across the four 503s, plus the loop's own cadence.
        wait_until(Duration::from_secs(60), || {
            outbox.pending().map(|p| p.is_empty()).unwrap_or(false)
        })
        .await;
        tokio::time::sleep(Duration::from_millis(300)).await;
        let g = seen.lock().await;
        assert_eq!(
            g.1.len(),
            5,
            "four 503s retried, then the 200 that acked it: {:?}",
            g.1
        );
    }

    /// A 4xx on replay is coord's verdict on the report: Ack-dropped after ONE
    /// request, never retried.
    ///
    /// Mutation: map the 4xx to `Transport` (the row is retried forever).
    #[tokio::test]
    async fn a_4xx_on_replay_is_dropped_not_retried() {
        let dir = tempfile::tempdir().unwrap();
        let outbox = build_outbox(dir.path());
        let (base, seen) = spawn_scripted_spawn_failed_coord(vec![404, 404, 404]).await;
        let coord = CoordSync::new_for_test(
            outbox.clone(),
            base,
            Duration::from_millis(50),
            Duration::from_secs(10),
        );
        let _registry = build_registry(coord.clone());
        let spool =
            super::super::closeout_spool::CloseoutSpool::new(outbox.clone(), Uuid::new_v4());
        super::super::spawn_report_spool::spool_spawn_failed(
            &spool,
            Uuid::new_v4(),
            &json!({"reason": "spawn failure: x", "restarts_attempted": 0}),
        )
        .expect("spools");
        let _drain = coord.start_drain_task();
        wait_until(Duration::from_secs(10), || {
            outbox.pending().map(|p| p.is_empty()).unwrap_or(false)
        })
        .await;
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert_eq!(seen.lock().await.1.len(), 1, "a 4xx is not retried");
    }

    /// The plan's highest-consequence risk, made concrete for the
    /// `operator_touch` kind: an empty `operator_touches` recording here means
    /// `push_record` has no arm for it and the row was silently ACK-dropped by
    /// the catch-all — the exact failure `every_session_outbox_kind_has_a_dispatch_arm`
    /// exists to catch at the source level, pinned here end-to-end through a
    /// real drain. Also asserts the arm hits the DEDICATED route (not
    /// `/sessions/:id/events`, which every restore/transport-rung kind shares)
    /// and forwards `crate::session::operator_touch`'s payload verbatim — no
    /// `tenant_id`, no reshaping.
    #[tokio::test]
    async fn drain_pushes_operator_touch_to_the_dedicated_route() {
        let dir = tempfile::tempdir().unwrap();
        let outbox = build_outbox(dir.path());
        let (base, rec) = spawn_fake_coord().await;
        let coord = CoordSync::new_for_test(
            outbox.clone(),
            base,
            Duration::from_millis(50),
            Duration::from_secs(10),
        );
        let _registry = build_registry(coord.clone());

        let machine_id = Uuid::new_v4();
        let session_id = Uuid::new_v4();
        let payload = crate::session::operator_touch::touch_payload(
            crate::session::operator_touch::KIND_PERMISSION_PROMPT,
            session_id,
            Some("harness-session-abc"),
            1_726_000_020,
        );
        outbox
            .record(
                machine_id,
                session_id,
                SessionEventKind::OperatorTouch,
                payload,
            )
            .unwrap();
        let _drain = coord.start_drain_task();

        wait_until(Duration::from_secs(5), || {
            let r = rec.try_lock();
            r.map(|g| !g.operator_touches.is_empty()).unwrap_or(false)
        })
        .await;

        let g = rec.lock().await;
        assert_eq!(
            g.operator_touches.len(),
            1,
            "exactly one POST /coord/sessions/operator-touch — an empty \
             `operator_touches` here means push_record has no `operator_touch` \
             arm and the row was Ack-DROPPED by the catch-all"
        );
        assert!(
            g.events.is_empty(),
            "operator_touch must NOT ride /sessions/:id/events — it is its own route"
        );
        let body = &g.operator_touches[0];
        assert_eq!(
            body["kind"],
            json!(crate::session::operator_touch::KIND_PERMISSION_PROMPT)
        );
        assert_eq!(
            body["idempotency_key"],
            json!(format!("{session_id}:permission_prompt:1726000020"))
        );
        assert_eq!(
            body["source"],
            json!(crate::session::operator_touch::SOURCE_RUNNER_HOOK)
        );
        assert_eq!(body["claude_code_session_id"], json!("harness-session-abc"));
        // The producer never sends a tenant, a reason_code, or a
        // policy_authorized guess — coord derives identity from the device
        // JWT and defaults the rest (module header, `operator_touch::touch_payload`).
        assert!(body.get("tenant_id").is_none());
        assert!(body.get("reason_code").is_none());
        assert!(body.get("policy_authorized").is_none());
        drop(g);

        // ACKed (at-least-once delivery confirmed) — the fake route answers
        // 200, which is a success status for this best-effort kind.
        wait_until(Duration::from_secs(3), || {
            outbox.pending().map(|p| p.is_empty()).unwrap_or(false)
        })
        .await;
    }

    // The `operator_input` kind's drain tests:
    // `session/coord_sync/tests/operator_input_drain_tests.rs`.
    mod operator_input_drain_tests;
    // The `lifecycle_event` kind's:
    // `session/coord_sync/tests/lifecycle_event_drain_tests.rs`.
    mod lifecycle_event_drain_tests;
    /// Drain one `session_run` row into a fake coord whose
    /// `/coord/session-runs` answers `status`; returns the POSTed bodies once
    /// the row is ACKed (removed from the outbox).
    async fn drain_one_session_run(status: Option<u16>) -> Vec<JsonValue> {
        drain_one_session_run_answering(status, false).await
    }

    /// [`drain_one_session_run`] with what a `200` says about the run's end.
    async fn drain_one_session_run_answering(
        status: Option<u16>,
        end_conflict: bool,
    ) -> Vec<JsonValue> {
        let dir = tempfile::tempdir().unwrap();
        let outbox = build_outbox(dir.path());
        let (base, rec) = spawn_fake_coord().await;
        {
            let mut g = rec.lock().await;
            g.session_runs_status = status;
            g.session_runs_end_conflict = end_conflict;
        }
        let coord = CoordSync::new_for_test(
            outbox.clone(),
            base,
            Duration::from_millis(50),
            Duration::from_secs(10),
        );
        let _registry = build_registry(coord.clone());
        let ccsid = "0b0e8d2c-7a51-4b8e-9c9a-3f1f6a5e2d10";
        outbox
            .record(
                Uuid::new_v4(),
                crate::session::run_record_emitter::run_lane(ccsid),
                SessionEventKind::SessionRun,
                json!({
                    "tenant_id": "4f8c1c1e-1111-4222-8333-444455556666",
                    "body": {
                        "claude_code_session_id": ccsid,
                        "run_seq": 1,
                        "event": "end",
                        "started_at": "2026-10-26T00:00:00.000Z",
                        "ended_at": "2026-10-26T01:00:00.000Z",
                        "close_reason": "pty-exit",
                        "facts": {"spawn_origin": "gate_continuation"},
                    },
                }),
            )
            .unwrap();
        let _drain = coord.start_drain_task();
        wait_until(Duration::from_secs(5), || {
            outbox.pending().map(|p| p.is_empty()).unwrap_or(false)
        })
        .await;
        assert!(
            outbox.pending().unwrap().is_empty(),
            "the row must be ACKed (delivered or dropped), never retried forever"
        );
        let g = rec.lock().await;
        assert!(
            g.events.is_empty(),
            "session_run must NOT ride /sessions/:id/events"
        );
        g.session_runs.clone()
    }

    /// The `session_run` arm POSTs `payload.body` VERBATIM to
    /// `/coord/session-runs` — the envelope's `tenant_id` only picks the
    /// credential slot and never reaches the body. An empty recording means
    /// push_record lost its arm and the catch-all ACK-dropped the row.
    #[tokio::test]
    async fn session_run_posts_its_body_to_the_session_runs_route() {
        let posted = drain_one_session_run(None).await;
        assert_eq!(posted.len(), 1, "exactly one POST /coord/session-runs");
        let body = &posted[0];
        assert_eq!(body["event"], json!("end"));
        assert_eq!(body["run_seq"], json!(1));
        assert_eq!(body["close_reason"], json!("pty-exit"));
        assert_eq!(body["facts"]["spawn_origin"], json!("gate_continuation"));
        assert!(
            body.get("tenant_id").is_none(),
            "the envelope is not the body"
        );
        assert!(body.get("body").is_none(), "the body is unwrapped");
    }

    /// A coord that predates the route (404 / 405) ACK-drops the row — the
    /// restore-record precedent — and counts it for `/health`.
    #[tokio::test]
    async fn session_run_on_a_coord_without_the_route_is_ack_dropped() {
        for status in [404u16, 405] {
            let before = SESSION_RUN_DROPPED_NO_ROUTE.load(Ordering::Relaxed);
            let posted = drain_one_session_run(Some(status)).await;
            assert_eq!(posted.len(), 1, "{status}: attempted once, not retried");
            assert!(
                SESSION_RUN_DROPPED_NO_ROUTE.load(Ordering::Relaxed) > before,
                "{status}: the drop is counted"
            );
        }
    }

    /// Record `rows` `session_run` rows on ONE run lane and start the drain
    /// against a fake coord scripted with `script` then `status`.
    async fn start_session_run_drain(
        rows: usize,
        script: &[u16],
        status: Option<u16>,
    ) -> (
        Arc<OutboxWriter>,
        Arc<TokMutex<CoordRecorder>>,
        CoordSync,
        tempfile::TempDir,
    ) {
        start_session_run_drain_for(rows, script, status, None).await
    }

    /// [`start_session_run_drain`] for rows owned by `tenant` (whose bearer
    /// the drain then presents, when the test installed one).
    async fn start_session_run_drain_for(
        rows: usize,
        script: &[u16],
        status: Option<u16>,
        tenant: Option<Uuid>,
    ) -> (
        Arc<OutboxWriter>,
        Arc<TokMutex<CoordRecorder>>,
        CoordSync,
        tempfile::TempDir,
    ) {
        let dir = tempfile::tempdir().unwrap();
        let outbox = build_outbox(dir.path());
        let (base, rec) = spawn_fake_coord().await;
        {
            let mut g = rec.lock().await;
            g.session_runs_status = status;
            g.session_runs_script = script.iter().copied().collect();
        }
        let coord = CoordSync::new_for_test(
            outbox.clone(),
            base,
            Duration::from_millis(50),
            Duration::from_secs(10),
        );
        let ccsid = "0b0e8d2c-7a51-4b8e-9c9a-3f1f6a5e2d10";
        let machine = Uuid::new_v4();
        for n in 0..rows {
            let mut payload = json!({"body": {
                "claude_code_session_id": ccsid,
                "run_seq": n + 1,
                "event": "start",
                "started_at": "2026-10-26T00:00:00.000Z",
                "facts": {},
            }});
            if let Some(t) = tenant {
                payload["tenant_id"] = json!(t);
            }
            outbox
                .record(
                    machine,
                    crate::session::run_record_emitter::run_lane(ccsid),
                    SessionEventKind::SessionRun,
                    payload,
                )
                .unwrap();
        }
        (outbox, rec, coord, dir)
    }

    /// Give the device ONE binding with a stored device JWT, so the drain
    /// presents a bearer for rows owned by the returned tenant.
    fn install_one_tenant_bearer(amb: &crate::test_env::IsolatedAmbient) -> Uuid {
        amb.write_machine_json("{\"device_id\":\"fixture-device\"}");
        let storage = std::path::PathBuf::from(
            std::env::var("QONTINUI_SECURE_STORAGE_DIR")
                .expect("the ambient fixture pins the secure-storage dir"),
        );
        std::fs::create_dir_all(&storage).unwrap();
        let t = Uuid::now_v7();
        std::fs::write(
            storage.join("paired_user.json"),
            json!({"default_tenant_id": t, "bindings": [{ "tenant_id": t }]}).to_string(),
        )
        .unwrap();
        crate::auth::AuthManager::new()
            .store_tenant_device_jwt(&t, &device_jwt_for(&t))
            .expect("T's credential slot");
        t
    }

    /// A 401 is this device's CREDENTIAL state, not coord refusing the row: the
    /// row is KEPT and retried on the lane's backoff — not dropped, and not a
    /// hot loop (a handful of attempts in seconds, not hundreds).
    #[tokio::test]
    async fn session_run_refused_401_does_not_loop() {
        let amb = crate::test_env::isolated_ambient();
        let t = install_one_tenant_bearer(&amb);
        let (outbox, rec, coord, _dir) =
            start_session_run_drain_for(1, &[], Some(401), Some(t)).await;
        let _registry = build_registry(coord.clone());
        let _drain = coord.start_drain_task();
        tokio::time::sleep(Duration::from_secs(4)).await;
        let attempts = rec.lock().await.session_runs.len();
        assert!(attempts >= 1, "the drain attempted the row");
        assert!(
            attempts <= 5,
            "backed off between attempts, not a hot loop: {attempts} in 4s"
        );
        assert_eq!(
            outbox.pending().unwrap().len(),
            1,
            "a 401 keeps the row for retry"
        );
        assert!(
            rec.lock()
                .await
                .session_run_auth
                .iter()
                .all(|a| a.is_some()),
            "the retried requests carried a bearer"
        );
    }

    /// A credential wait is retried, but it is about this device's JWT and not
    /// about coord being up: the first lane's 401 must not trip the tick-wide
    /// abort that reads as an outage and puts EVERY lane on outage backoff.
    #[tokio::test]
    async fn a_401_on_a_session_run_row_is_not_an_outage() {
        let amb = crate::test_env::isolated_ambient();
        let t = install_one_tenant_bearer(&amb);
        let (outbox, rec, coord, _dir) =
            start_session_run_drain_for(1, &[], Some(401), Some(t)).await;
        let mut state = DrainState::default();
        let tick = drain_tick(&coord.inner, &mut state).await;
        assert_eq!(
            rec.lock().await.session_runs.len(),
            1,
            "the row was attempted"
        );
        assert_eq!(
            outbox.pending().unwrap().len(),
            1,
            "a 401 keeps the row for retry"
        );
        assert!(
            !tick.outage,
            "a credential wait put the whole drain on outage backoff"
        );
    }

    /// A 429 is coord pacing this runner, not refusing the row: a run's start or
    /// end is the only record of that run, so it is kept and retried on the
    /// lane's backoff (as a lifecycle 429 is) and delivered once coord relents.
    #[tokio::test]
    async fn session_run_429_is_kept_and_retried() {
        let (outbox, rec, coord, _dir) = start_session_run_drain(1, &[429, 429], None).await;
        let _registry = build_registry(coord.clone());
        let _drain = coord.start_drain_task();
        wait_until(Duration::from_secs(15), || {
            outbox.pending().map(|p| p.is_empty()).unwrap_or(false)
        })
        .await;
        assert!(
            outbox.pending().unwrap().is_empty(),
            "delivered once coord stopped pacing"
        );
        assert_eq!(
            rec.lock().await.session_runs.len(),
            3,
            "429, 429, then the 2xx: never dropped"
        );
    }

    /// A 4xx no arm names (a malformed row, a refused route) is ACK-dropped by
    /// the shared classifier — and COUNTED, so a dropped run row is never silent.
    #[tokio::test]
    async fn session_run_other_4xx_is_counted_not_silent() {
        for status in [400u16, 403, 409, 422] {
            let before = SESSION_RUN_DROPPED_OTHER_4XX.load(Ordering::Relaxed);
            let posted = drain_one_session_run(Some(status)).await;
            assert_eq!(posted.len(), 1, "{status}: attempted once, not retried");
            assert!(
                SESSION_RUN_DROPPED_OTHER_4XX.load(Ordering::Relaxed) > before,
                "{status}: the drop is counted"
            );
        }
    }

    /// A row that can NEVER succeed — its owning tenant is unresolved on a
    /// MULTI-bound device, so the resolver refuses to present any credential —
    /// is ACK-dropped and counted on its 401, never retried.
    #[tokio::test]
    async fn session_run_401_unresolved_on_a_multi_bound_device_is_dropped_and_counted() {
        let amb = crate::test_env::isolated_ambient();
        amb.write_machine_json("{\"device_id\":\"fixture-device\"}");
        let storage = std::path::PathBuf::from(
            std::env::var("QONTINUI_SECURE_STORAGE_DIR")
                .expect("the ambient fixture pins the secure-storage dir"),
        );
        std::fs::create_dir_all(&storage).unwrap();
        let (a, b) = (Uuid::now_v7(), Uuid::now_v7());
        std::fs::write(
            storage.join("paired_user.json"),
            json!({"default_tenant_id": a, "bindings": [{ "tenant_id": a }, { "tenant_id": b }]})
                .to_string(),
        )
        .unwrap();
        assert_eq!(crate::auth::device_binding_count(), 2);
        let before = SESSION_RUN_DROPPED_NO_CREDENTIAL.load(Ordering::Relaxed);
        // No `tenant_id` on the row: the scope is Unresolved.
        let (outbox, rec, coord, _dir) = start_session_run_drain(1, &[], Some(401)).await;
        let _registry = build_registry(coord.clone());
        let _drain = coord.start_drain_task();
        wait_until(Duration::from_secs(5), || {
            outbox.pending().map(|p| p.is_empty()).unwrap_or(false)
        })
        .await;
        assert!(outbox.pending().unwrap().is_empty(), "dropped");
        let g = rec.lock().await;
        assert_eq!(g.session_runs.len(), 1, "one attempt, then dropped");
        assert!(
            g.session_run_auth.iter().all(|a| a.is_none()),
            "sent unauthenticated"
        );
        assert!(SESSION_RUN_DROPPED_NO_CREDENTIAL.load(Ordering::Relaxed) > before);
    }

    /// An EXPIRED device JWT also sends no bearer — but it recovers when the
    /// refresher re-mints, so the row is RETAINED on the bounded credential
    /// wait, not dropped.
    #[tokio::test]
    async fn session_run_401_with_an_expired_slot_is_retained() {
        let amb = crate::test_env::isolated_ambient();
        amb.write_machine_json("{\"device_id\":\"fixture-device\"}");
        let storage = std::path::PathBuf::from(
            std::env::var("QONTINUI_SECURE_STORAGE_DIR")
                .expect("the ambient fixture pins the secure-storage dir"),
        );
        std::fs::create_dir_all(&storage).unwrap();
        let t = Uuid::now_v7();
        std::fs::write(
            storage.join("paired_user.json"),
            json!({"default_tenant_id": t, "bindings": [{ "tenant_id": t }]}).to_string(),
        )
        .unwrap();
        let expired = {
            use base64::Engine as _;
            let enc = |b: &[u8]| base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(b);
            let exp = chrono::Utc::now().timestamp() - 3600;
            format!(
                "{}.{}.sig",
                enc(br#"{"alg":"none","typ":"JWT"}"#),
                enc(format!(r#"{{"tenant_id":"{t}","exp":{exp}}}"#).as_bytes())
            )
        };
        crate::auth::AuthManager::new()
            .store_tenant_device_jwt(&t, &expired)
            .expect("T's (expired) credential slot");
        let before = SESSION_RUN_DROPPED_NO_CREDENTIAL.load(Ordering::Relaxed);
        let (outbox, rec, coord, _dir) =
            start_session_run_drain_for(1, &[], Some(401), Some(t)).await;
        let _registry = build_registry(coord.clone());
        let _drain = coord.start_drain_task();
        tokio::time::sleep(Duration::from_secs(4)).await;
        let g = rec.lock().await;
        assert!(!g.session_runs.is_empty(), "attempted");
        assert!(
            g.session_run_auth.iter().all(|a| a.is_none()),
            "an expired slot presents nothing"
        );
        drop(g);
        assert_eq!(
            outbox.pending().unwrap().len(),
            1,
            "retained for the credential wait"
        );
        assert_eq!(
            SESSION_RUN_DROPPED_NO_CREDENTIAL.load(Ordering::Relaxed),
            before,
            "not counted as a permanent drop"
        );
    }

    /// A 5xx keeps the row and retries it, and the lane's rows still arrive IN
    /// ORDER once coord recovers — nothing dropped, nothing reordered.
    #[tokio::test]
    async fn session_run_5xx_is_kept_and_retried_in_order() {
        let (outbox, rec, coord, _dir) = start_session_run_drain(2, &[503, 500], None).await;
        let _registry = build_registry(coord.clone());
        let _drain = coord.start_drain_task();
        wait_until(Duration::from_secs(15), || {
            outbox.pending().map(|p| p.is_empty()).unwrap_or(false)
        })
        .await;
        assert!(outbox.pending().unwrap().is_empty(), "both rows delivered");
        let posted = rec.lock().await.session_runs.clone();
        let seqs: Vec<u64> = posted
            .iter()
            .map(|b| b["run_seq"].as_u64().unwrap())
            .collect();
        assert_eq!(
            seqs,
            vec![1, 1, 1, 2],
            "row 1 retried twice, then row 2 — in order"
        );
    }

    /// Coord keeps the end it already holds for a run and answers `200`: the
    /// row is ACKed, but COUNTED. An end it did record is not. (Exact counts:
    /// no other test makes coord answer so.)
    #[tokio::test]
    async fn session_run_conflict_is_counted_not_silent() {
        let before = SESSION_RUN_CONFLICTS.load(Ordering::Relaxed);
        assert_eq!(drain_one_session_run(None).await.len(), 1);
        assert_eq!(SESSION_RUN_CONFLICTS.load(Ordering::Relaxed), before);
        let posted = drain_one_session_run_answering(None, true).await;
        assert_eq!(posted.len(), 1, "delivered once, not retried");
        assert_eq!(SESSION_RUN_CONFLICTS.load(Ordering::Relaxed), before + 1);
    }

    /// `operator_touch_close` end-to-end through a real drain, recorded by the
    /// producer itself ([`crate::session::operator_touch_close`]): the close
    /// reaches the DEDICATED close route (an empty `operator_touch_closes`
    /// means `push_record` has no arm and the row was Ack-DROPPED), carries
    /// the full open verbatim (plan D1), the D4 words, and a wait measured
    /// from the two outbox `recorded_at`s (plan D3) — and nothing else.
    #[tokio::test]
    async fn drain_pushes_operator_touch_close_to_the_dedicated_route() {
        use crate::session::operator_touch_close::{
            record_closes, CloseActorClass, OpenTouch, PendingClose, Resolution,
        };
        let dir = tempfile::tempdir().unwrap();
        let outbox = build_outbox(dir.path());
        let (base, rec) = spawn_fake_coord().await;
        let coord = CoordSync::new_for_test(
            outbox.clone(),
            base,
            Duration::from_millis(50),
            Duration::from_secs(10),
        );
        let _registry = build_registry(coord.clone());

        let machine_id = Uuid::new_v4();
        let session_id = Uuid::new_v4();
        let open_payload = crate::session::operator_touch::touch_payload(
            crate::session::operator_touch::KIND_PERMISSION_PROMPT,
            session_id,
            Some("harness-session-abc"),
            1_726_000_020,
        );
        let open_recorded_at = chrono::Utc::now() - chrono::Duration::seconds(90);
        record_closes(
            &outbox,
            machine_id,
            &[PendingClose {
                touch: OpenTouch {
                    terminal_id: "t1".to_string(),
                    kind: crate::session::operator_touch::KIND_PERMISSION_PROMPT.to_string(),
                    coord_session_id: session_id,
                    idempotency_key: format!("{session_id}:permission_prompt:1726000020"),
                    open_payload: open_payload.clone(),
                    open_recorded_at,
                    open_confirmed: true,
                    failed_close: None,
                    tenant_id: Some(Uuid::new_v4()),
                    reloaded: false,
                },
                resolution: Resolution::Answered,
                actor_class: Some(CloseActorClass::Unknown),
            }],
        )
        .unwrap();
        let close_recorded_at = outbox.pending().unwrap()[0].recorded_at;
        let _drain = coord.start_drain_task();

        wait_until(Duration::from_secs(5), || {
            let r = rec.try_lock();
            r.map(|g| !g.operator_touch_closes.is_empty())
                .unwrap_or(false)
        })
        .await;

        let g = rec.lock().await;
        assert_eq!(g.operator_touch_closes.len(), 1);
        assert!(
            g.events.is_empty() && g.operator_touches.is_empty(),
            "the close rides its own route"
        );
        let body = &g.operator_touch_closes[0];
        assert_eq!(body["touch"], open_payload, "the full open, verbatim");
        assert_eq!(body["resolution"], json!("answered"));
        assert_eq!(body["close_actor_class"], json!("unknown"));
        assert_eq!(
            body["observed_wait_ms"],
            json!((close_recorded_at - open_recorded_at).num_milliseconds())
        );
        assert_eq!(
            body.as_object().unwrap().len(),
            4,
            "the record's tenant_id picks the credential and never rides the body"
        );
        drop(g);

        wait_until(Duration::from_secs(3), || {
            outbox.pending().map(|p| p.is_empty()).unwrap_or(false)
        })
        .await;
    }

    // ---- operator-touch close path: the production wiring (plan
    // 2026-10-05-operator-touch-close-path Phase 3) ------------------------

    /// A registry over `outbox` whose coord is never reached (nothing drains).
    fn close_path_registry(outbox: &Arc<OutboxWriter>) -> (CoordSync, Arc<SessionRegistry>) {
        let coord = CoordSync::new_for_test(
            outbox.clone(),
            "http://127.0.0.1:9".to_string(),
            Duration::from_secs(3600),
            Duration::from_secs(3600),
        );
        let registry = build_registry(coord.clone());
        (coord, registry)
    }

    fn start_with_tenant(registry: &Arc<SessionRegistry>, tenant: Uuid) -> Uuid {
        let mut intent = make_test_intent();
        intent.tenant_id = Some(tenant);
        registry.start(intent).unwrap().id()
    }

    fn close_rows(outbox: &OutboxWriter) -> Vec<OutboxRecord> {
        outbox
            .pending()
            .unwrap()
            .into_iter()
            .filter(|r| r.event_kind == SessionEventKind::OperatorTouchClose.as_str())
            .collect()
    }

    fn open_row_key(
        outbox: &OutboxWriter,
        session_id: Uuid,
    ) -> (String, chrono::DateTime<chrono::Utc>) {
        let row = outbox
            .pending()
            .unwrap()
            .into_iter()
            .find(|r| {
                r.session_id == session_id
                    && r.event_kind == SessionEventKind::OperatorTouch.as_str()
            })
            .expect("the open row");
        (
            row.payload["idempotency_key"].as_str().unwrap().to_string(),
            row.recorded_at,
        )
    }

    /// `emit` → `begin_tracking` (remembered AND persisted before the append,
    /// with the session's tenant) → append → `confirm_tracking` (the row's
    /// own `recorded_at`). Fails if either call site leaves `emit`.
    #[tokio::test]
    async fn emit_tracks_the_open_with_the_sessions_tenant_and_the_rows_recorded_at() {
        use crate::session::operator_touch::{self, KIND_IDLE_AT_PROMPT, KIND_SESSION_EXIT};
        use crate::session::operator_touch_close::OpenTouchStore;
        assert!(operator_touch::armed(), "kill switch set in the test env");
        let dir = tempfile::tempdir().unwrap();
        let outbox = build_outbox(dir.path());
        let (coord, registry) = close_path_registry(&outbox);
        let tenant = Uuid::from_bytes([0x37; 16]);
        let sid = start_with_tenant(&registry, tenant);

        let returned = operator_touch::emit(
            &registry,
            sid,
            KIND_IDLE_AT_PROMPT,
            Some("h"),
            Some("term-1"),
        )
        .unwrap();
        let (key, recorded_at) = open_row_key(&outbox, sid);
        assert_eq!(
            returned.as_deref(),
            Some(key.as_str()),
            "emit hands back the key of the very row it appended"
        );
        let held = coord.open_touches().snapshot();
        assert_eq!(held.len(), 1);
        assert_eq!(held[0].idempotency_key, key);
        assert_eq!(held[0].terminal_id, "term-1");
        assert_eq!(held[0].tenant_id, Some(tenant));
        assert!(held[0].open_confirmed, "confirm_tracking ran");
        assert_eq!(held[0].open_recorded_at, recorded_at, "the row's own stamp");

        let on_disk = OpenTouchStore::open_beside(outbox.path()).snapshot();
        assert_eq!(on_disk.len(), 1, "persisted");
        assert_eq!(on_disk[0].tenant_id, Some(tenant));

        operator_touch::emit(&registry, sid, KIND_SESSION_EXIT, None, Some("term-1")).unwrap();
        assert_eq!(
            coord.open_touches().snapshot().len(),
            1,
            "session_exit is never tracked"
        );
        operator_touch::emit(&registry, sid, KIND_IDLE_AT_PROMPT, Some("h"), None).unwrap();
        assert_eq!(
            coord.open_touches().snapshot().len(),
            1,
            "no terminal to track on, nothing tracked"
        );
    }

    /// Persist-before-append, at the exact point `emit` reaches between
    /// `begin_tracking` and its outbox append: the provisional open (with the
    /// session's tenant) is already ON DISK, unconfirmed. A failed append's
    /// `abort_tracking` removes it from disk again. A source guard pins that
    /// `emit` calls the three in that order, `abort_tracking` on the error arm.
    #[tokio::test]
    async fn begin_tracking_persists_before_the_append_and_abort_unpersists() {
        use crate::session::operator_touch::{self, KIND_PERMISSION_PROMPT};
        use crate::session::operator_touch_close::{
            abort_tracking, begin_tracking, OpenTouchStore,
        };
        let dir = tempfile::tempdir().unwrap();
        let outbox = build_outbox(dir.path());
        let (_coord, registry) = close_path_registry(&outbox);
        let tenant = Uuid::from_bytes([0x3b; 16]);
        let sid = start_with_tenant(&registry, tenant);
        let key = operator_touch::idempotency_key(sid, KIND_PERMISSION_PROMPT, 60);
        let payload = operator_touch::touch_payload(KIND_PERMISSION_PROMPT, sid, None, 60);
        let begun = begin_tracking(
            &registry,
            "term-p",
            sid,
            KIND_PERMISSION_PROMPT,
            &key,
            &payload,
        );
        assert_eq!(begun.as_deref(), Some(key.as_str()));
        let on_disk = OpenTouchStore::open_beside(outbox.path()).snapshot();
        assert_eq!(on_disk.len(), 1, "on disk before any append");
        assert!(!on_disk[0].open_confirmed);
        assert_eq!(on_disk[0].tenant_id, Some(tenant));
        abort_tracking(&registry, &key);
        assert!(OpenTouchStore::open_beside(outbox.path())
            .snapshot()
            .is_empty());

        let src =
            crate::terminal::operator_touch_watch::code_only(include_str!("operator_touch.rs"));
        let emit = src
            .split_once("pub fn emit(")
            .expect("emit exists")
            .1
            .split_once("\n}\n")
            .expect("emit body")
            .0;
        // The key is read off the body before anything is tracked or appended,
        // so a body no reader could name is refused with nothing written.
        let key_at = emit
            .find("body_idempotency_key(&payload)?")
            .expect("the key is read off the body");
        let begin = emit.find("close::begin_tracking(").expect("begin_tracking");
        let append = emit.find(".record(").expect("the append");
        let abort = emit.find("close::abort_tracking(").expect("abort_tracking");
        let confirm = emit
            .find("close::confirm_tracking(")
            .expect("confirm_tracking");
        assert!(key_at < begin && begin < append && append < abort && abort < confirm);
    }

    /// The orphan step against a fake terminal snapshot — a dead pane and a
    /// removed one are abandoned with a measured wait, a live one is kept —
    /// then a "restart" (a new CoordSync reloading the store beside the same
    /// outbox) abandons the survivor WITHOUT a wait, and its close still
    /// picks the session's tenant although the new registry never saw it.
    #[tokio::test]
    async fn orphan_step_abandons_dead_and_gone_terminals_and_a_restart_recovers_the_rest() {
        use crate::session::operator_touch::{self, KIND_IDLE_AT_PROMPT};
        use crate::session::operator_touch_close::{close_body, close_orphaned};
        assert!(operator_touch::armed(), "kill switch set in the test env");
        let dir = tempfile::tempdir().unwrap();
        let outbox = build_outbox(dir.path());
        let (coord, registry) = close_path_registry(&outbox);
        let tenant = Uuid::from_bytes([0x38; 16]);
        let mut keys = std::collections::HashMap::new();
        for term in ["dead", "gone", "live"] {
            let sid = start_with_tenant(&registry, tenant);
            operator_touch::emit(&registry, sid, KIND_IDLE_AT_PROMPT, None, Some(term)).unwrap();
            keys.insert(term, open_row_key(&outbox, sid).0);
        }

        // The tick's shape: candidates first, then the snapshot.
        let candidates = coord.open_touches().terminal_ids();
        let snapshot = [("dead", false), ("live", true)]; // "gone" was removed
        close_orphaned(&registry, &candidates, |tid| {
            snapshot.iter().any(|(id, alive)| *id == tid && *alive)
        });
        let rows = close_rows(&outbox);
        assert_eq!(rows.len(), 2);
        for row in &rows {
            let body = close_body(&row.payload, row.recorded_at).unwrap();
            assert_eq!(body["resolution"], json!("abandoned"));
            assert!(body.get("close_actor_class").is_none());
            assert!(body["observed_wait_ms"].is_u64(), "observed in-process");
            let key = body["touch"]["idempotency_key"].as_str().unwrap();
            assert!(key == keys["dead"] || key == keys["gone"], "{key}");
        }
        assert_eq!(
            coord.open_touches().terminal_ids(),
            vec!["live".to_string()]
        );

        // Restart.
        let (coord2, registry2) = close_path_registry(&outbox);
        let reloaded = coord2.open_touches().terminal_ids();
        assert_eq!(reloaded, vec!["live".to_string()]);
        close_orphaned(&registry2, &reloaded, |_| false);
        let rows = close_rows(&outbox);
        assert_eq!(rows.len(), 3);
        let recovered = rows
            .iter()
            .find(|r| r.payload["touch"]["idempotency_key"] == json!(keys["live"]))
            .expect("the survivor was closed");
        let body = close_body(&recovered.payload, recovered.recorded_at).unwrap();
        assert_eq!(body["resolution"], json!("abandoned"));
        assert!(
            body.get("observed_wait_ms").is_none(),
            "a reloaded open's end was not observed"
        );
        assert!(
            body.get("tenant_id").is_none(),
            "tenant never rides the body"
        );
        assert!(
            matches!(
                record_session_tenant(&coord2.inner, recovered),
                TenantScope::Owned(t) if t == tenant
            ),
            "the close presents the session's tenant credential"
        );
        assert!(coord2.open_touches().terminal_ids().is_empty());
    }

    /// The input path's production half: `close_on_input` takes the open and
    /// ENQUEUES it to the close thread, which appends the close. Fails if the
    /// enqueue is deleted.
    #[tokio::test]
    async fn an_input_close_is_enqueued_and_recorded_by_the_close_thread() {
        use crate::session::operator_touch::{self, KIND_PERMISSION_PROMPT};
        use crate::session::operator_touch_close::{close_body, close_on_input};
        use crate::terminal::session::PtyWriteCaller;
        assert!(operator_touch::armed(), "kill switch set in the test env");
        let dir = tempfile::tempdir().unwrap();
        let outbox = build_outbox(dir.path());
        let (coord, registry) = close_path_registry(&outbox);
        let tenant = Uuid::from_bytes([0x39; 16]);
        let sid = start_with_tenant(&registry, tenant);
        operator_touch::emit(
            &registry,
            sid,
            KIND_PERMISSION_PROMPT,
            None,
            Some("term-in"),
        )
        .unwrap();

        close_on_input(&registry, "term-in", &PtyWriteCaller::TauriTerminalWrite);
        wait_until(Duration::from_secs(5), || close_rows(&outbox).len() == 1).await;
        let row = &close_rows(&outbox)[0];
        assert_eq!(row.session_id, sid, "the open's own lane");
        assert_eq!(row.payload["tenant_id"], json!(tenant.to_string()));
        let body = close_body(&row.payload, row.recorded_at).unwrap();
        assert_eq!(body["resolution"], json!("answered"));
        assert_eq!(body["close_actor_class"], json!("human"));
        assert!(body["observed_wait_ms"].is_u64());
        assert!(coord.open_touches().terminal_ids().is_empty());
    }

    /// D4's episode-end row through a real registry: the idle open closes
    /// `self_resolved` / `none` with a measured wait; a permission prompt on
    /// the same terminal is NOT an idle episode and stays open.
    #[tokio::test]
    async fn an_idle_episode_that_ends_without_input_self_resolves_only_the_idle_open() {
        use crate::session::operator_touch::{self, KIND_IDLE_AT_PROMPT, KIND_PERMISSION_PROMPT};
        use crate::session::operator_touch_close::{close_body, close_idle_episode};
        assert!(operator_touch::armed(), "kill switch set in the test env");
        let dir = tempfile::tempdir().unwrap();
        let outbox = build_outbox(dir.path());
        let (coord, registry) = close_path_registry(&outbox);
        let tenant = Uuid::from_bytes([0x3a; 16]);
        let older = start_with_tenant(&registry, tenant);
        let newer = start_with_tenant(&registry, tenant);
        operator_touch::emit(&registry, older, KIND_IDLE_AT_PROMPT, None, Some("term-ep")).unwrap();
        operator_touch::emit(&registry, newer, KIND_IDLE_AT_PROMPT, None, Some("term-ep")).unwrap();
        operator_touch::emit(
            &registry,
            older,
            KIND_PERMISSION_PROMPT,
            None,
            Some("term-ep"),
        )
        .unwrap();

        close_idle_episode(&registry, "term-ep");
        let rows = close_rows(&outbox);
        assert_eq!(
            rows.len(),
            2,
            "every stale idle open, not the permission prompt"
        );
        for row in &rows {
            let body = close_body(&row.payload, row.recorded_at).unwrap();
            assert_eq!(body["touch"]["kind"], json!(KIND_IDLE_AT_PROMPT));
            assert_eq!(body["resolution"], json!("self_resolved"));
            assert_eq!(body["close_actor_class"], json!("none"));
            assert!(body["observed_wait_ms"].is_u64());
        }
        let left = coord.open_touches().snapshot();
        assert_eq!(left.len(), 1);
        assert_eq!(left[0].kind, KIND_PERMISSION_PROMPT);
    }

    /// The three drop counters are process-wide and each test below asserts
    /// the OTHER two did not move, so they serialise on one lock. (`mcp_api`'s
    /// tests replaced the same remedy with per-test counter handles.)
    fn drop_counter_lock() -> &'static TokMutex<()> {
        static LOCK: OnceLock<TokMutex<()>> = OnceLock::new();
        LOCK.get_or_init(|| TokMutex::new(()))
    }

    /// Drain one `coord-transport-rung` row into a fake coord answering
    /// `status` on the events route; returns how much the given drop counter
    /// moved, plus the `/health` accessor's totals read while the guard is
    /// still held. The row must end ACKed (the arm drops, it does not retry),
    /// and neither SIBLING counter may move.
    async fn drain_rung_row_dropped_with(
        status: u16,
        counter: &'static AtomicU64,
        siblings: [&'static AtomicU64; 2],
    ) -> (u64, TransportRungDrainDropped) {
        let _guard = drop_counter_lock().lock().await;
        let dir = tempfile::tempdir().unwrap();
        let outbox = build_outbox(dir.path());
        let (base, rec) = spawn_fake_coord().await;
        rec.lock().await.events_status = Some(status);
        let coord = CoordSync::new_for_test(
            outbox.clone(),
            base,
            Duration::from_millis(50),
            Duration::from_secs(10),
        );
        let _registry = build_registry(coord.clone());

        let obs = crate::session::coord_transport_rung::RungObservation::from_declaration(
            None,
            None,
            None,
            None,
            None,
            crate::session::coord_transport_rung::OUTCOME_OK,
            "https://coord.qontinui.io/mcp",
            crate::session::coord_transport_rung::OPERATION_READ,
            None,
        );
        let before = counter.load(Ordering::Relaxed);
        let siblings_before = siblings.map(|c| c.load(Ordering::Relaxed));
        outbox
            .record(
                Uuid::new_v4(),
                Uuid::new_v4(),
                SessionEventKind::CoordTransportRung,
                obs.payload(),
            )
            .unwrap();
        let _drain = coord.start_drain_task();

        wait_until(Duration::from_secs(5), || {
            let r = rec.try_lock();
            r.map(|g| !g.events.is_empty()).unwrap_or(false)
        })
        .await;
        // Ack-dropped, never retried: the outbox empties.
        wait_until(Duration::from_secs(3), || {
            outbox.pending().map(|p| p.is_empty()).unwrap_or(false)
        })
        .await;
        assert!(
            outbox.pending().unwrap().is_empty(),
            "a {status} on the events route is an Ack-drop, not a retry"
        );
        assert_eq!(
            rec.lock().await.events.len(),
            1,
            "exactly one POST — the drop must not be retried"
        );
        assert_eq!(
            siblings.map(|c| c.load(Ordering::Relaxed)),
            siblings_before,
            "the {status} drop must not move a sibling counter"
        );
        (
            counter.load(Ordering::Relaxed) - before,
            transport_rung_drain_dropped(),
        )
    }

    /// Phase 1 of plan 2026-09-18-runner-transport-rung-rows-never-reach-coord-
    /// despite-a-serving-emitter: a 404 Ack-drop is COUNTED at module level so
    /// `GET /health` can read it. Before this the arm only logged.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn drain_counts_a_404_transport_rung_drop() {
        let before = TRANSPORT_RUNG_DROPPED_404.load(Ordering::Relaxed);
        let (moved, totals) = drain_rung_row_dropped_with(
            404,
            &TRANSPORT_RUNG_DROPPED_404,
            [
                &TRANSPORT_RUNG_DROPPED_405,
                &TRANSPORT_RUNG_DROPPED_OTHER_4XX,
            ],
        )
        .await;
        assert_eq!(
            moved, 1,
            "one 404-dropped row moves `drainDropped.404` by one"
        );
        assert!(
            totals.not_found >= before + 1,
            "the /health accessor reads the hoisted 404 counter"
        );
    }

    /// The hoisted 405 counter: it used to be a function-local `static` the
    /// throttled `warn!` alone could read.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn drain_counts_a_405_transport_rung_drop() {
        let before = TRANSPORT_RUNG_DROPPED_405.load(Ordering::Relaxed);
        let (moved, totals) = drain_rung_row_dropped_with(
            405,
            &TRANSPORT_RUNG_DROPPED_405,
            [
                &TRANSPORT_RUNG_DROPPED_404,
                &TRANSPORT_RUNG_DROPPED_OTHER_4XX,
            ],
        )
        .await;
        assert_eq!(
            moved, 1,
            "one 405-dropped row moves `drainDropped.405` by one"
        );
        assert!(
            totals.method_not_allowed >= before + 1,
            "the /health accessor reads the hoisted 405 counter"
        );
    }

    /// Any other 4xx (here a 422) is `PermanentFailure` through the shared
    /// classifier and Ack-dropped at `error!` — the third drain-drop arm,
    /// counted as `drainDropped.other4xx` so `/health` has no uncounted 4xx.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn drain_counts_an_other_4xx_transport_rung_drop() {
        let before = TRANSPORT_RUNG_DROPPED_OTHER_4XX.load(Ordering::Relaxed);
        let (moved, totals) = drain_rung_row_dropped_with(
            422,
            &TRANSPORT_RUNG_DROPPED_OTHER_4XX,
            [&TRANSPORT_RUNG_DROPPED_404, &TRANSPORT_RUNG_DROPPED_405],
        )
        .await;
        assert_eq!(
            moved, 1,
            "one 422-dropped row moves `drainDropped.other4xx` by one"
        );
        assert!(
            totals.other_client_error >= before + 1,
            "the /health accessor reads the other-4xx counter"
        );
    }

    /// Restore-registry mirror (plan 2026-07-09 §3.4, Phase 4) — a
    /// `restore-record` outbox row drains to `POST /sessions/:id/events`
    /// carrying `{seq, event_kind, payload}` with the binding payload
    /// verbatim, and is ACKed on 2xx.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn drain_pushes_restore_record_to_events_endpoint() {
        let _amb = crate::test_env::isolated_ambient();
        let dir = tempfile::tempdir().unwrap();
        let outbox = build_outbox(dir.path());
        let (base, rec) = spawn_fake_coord().await;
        let coord = CoordSync::new_for_test(
            outbox.clone(),
            base,
            Duration::from_millis(50),
            Duration::from_secs(10),
        );
        let _registry = build_registry(coord.clone());

        let machine_id = Uuid::new_v4();
        let session_id = Uuid::new_v4();
        outbox
            .record(
                machine_id,
                session_id,
                SessionEventKind::RestoreRecord,
                json!({
                    "provider": "claude",
                    "authoritative_session_id": "abc-123",
                    "cwd": "C:/repo",
                    "launch_command": "claude --resume abc-123",
                    "restore_tier": "full",
                    "machine_id": machine_id,
                }),
            )
            .unwrap();
        let _drain = coord.start_drain_task();

        wait_until(Duration::from_secs(5), || {
            let r = rec.try_lock();
            r.map(|g| !g.events.is_empty()).unwrap_or(false)
        })
        .await;

        let g = rec.lock().await;
        assert_eq!(g.events.len(), 1, "exactly one POST /sessions/:id/events");
        let (posted_id, body) = &g.events[0];
        assert_eq!(*posted_id, session_id);
        assert_eq!(body["event_kind"], json!("restore-record"));
        assert!(body["seq"].as_i64().is_some(), "seq forwarded");
        assert_eq!(body["payload"]["restore_tier"], json!("full"));
        assert_eq!(
            body["payload"]["authoritative_session_id"],
            json!("abc-123")
        );
        assert_eq!(
            body["payload"]["launch_command"],
            json!("claude --resume abc-123")
        );
        drop(g);

        // The row is ACKed (at-least-once delivery confirmed).
        wait_until(Duration::from_secs(3), || {
            outbox.pending().map(|p| p.is_empty()).unwrap_or(false)
        })
        .await;
    }

    /// `output_chunk_body` forwards the recorded subset and defaults the
    /// stream to "transcript" (the outbox's only output_chunk writer).
    #[test]
    fn output_chunk_body_forwards_fields_and_defaults_stream() {
        let body = output_chunk_body(&json!({
            "stream": "transcript",
            "chunk_offset": 42,
            "payload_b64": "eA==",
            "extraneous": true,
        }));
        assert_eq!(
            body,
            json!({"chunk_offset": 42, "payload_b64": "eA==", "stream": "transcript"})
        );

        let defaulted = output_chunk_body(&json!({"chunk_offset": 0, "payload_b64": "eA=="}));
        assert_eq!(defaulted["stream"], json!("transcript"));
    }

    /// Phase 8b — an explicit spawn-input tenant survives to the coord
    /// `POST /sessions` body verbatim (session-create goes explicit).
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn drain_forwards_explicit_session_tenant_in_create_body() {
        let _amb = crate::test_env::isolated_ambient();
        let dir = tempfile::tempdir().unwrap();
        let outbox = build_outbox(dir.path());
        let (base, rec) = spawn_fake_coord().await;
        let coord = CoordSync::new_for_test(
            outbox.clone(),
            base,
            Duration::from_millis(50),
            Duration::from_secs(10),
        );
        let registry = build_registry(coord.clone());
        let tenant = Uuid::from_bytes([0x42; 16]);
        let mut intent = make_test_intent();
        intent.tenant_id = Some(tenant);
        let _handle = registry.start(intent).unwrap();
        let _drain = coord.start_drain_task();

        wait_until(Duration::from_secs(5), || {
            let r = rec.try_lock();
            r.map(|g| !g.posts.is_empty()).unwrap_or(false)
        })
        .await;

        let g = rec.lock().await;
        assert_eq!(
            g.posts[0]["tenant_id"],
            JsonValue::String(tenant.to_string()),
            "explicit spawn tenant must land in the create body"
        );
        assert_eq!(
            g.posts[0]["intent"]["tenant_id"],
            JsonValue::String(tenant.to_string()),
            "the stamped intent carries the session tenant too"
        );
    }

    /// The gate, on the drain path: a session whose stamped tenant this device
    /// cannot present must NOT have that tenant declared in the create body.
    ///
    /// The sibling above pins the presentable case; this one pins the arm that
    /// used to inject a row into a tenant the request could not authenticate
    /// as. It also pins the DECISION not to fail closed here — the create is
    /// still sent, with coord's nil resolve-server-side signal, because
    /// deferring `started` sets the shared abort flag for every other session's
    /// chain and never clears on a runner that holds no binding for the tenant.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn drain_declares_no_tenant_when_the_device_cannot_present_it() {
        let _amb = crate::test_env::isolated_ambient();
        let dir = tempfile::tempdir().unwrap();
        let outbox = build_outbox(dir.path());
        let (base, rec) = spawn_fake_coord().await;
        let coord = CoordSync::new_for_test_with_binding_check(
            outbox.clone(),
            base,
            Duration::from_millis(50),
            Duration::from_secs(10),
            // This device can present NOTHING.
            |_| false,
        );
        let registry = build_registry(coord.clone());
        let tenant = Uuid::from_bytes([0x77; 16]);
        let mut intent = make_test_intent();
        intent.tenant_id = Some(tenant);
        let _handle = registry.start(intent).unwrap();
        let _drain = coord.start_drain_task();

        wait_until(Duration::from_secs(5), || {
            let r = rec.try_lock();
            r.map(|g| !g.posts.is_empty()).unwrap_or(false)
        })
        .await;

        let g = rec.lock().await;
        assert_eq!(
            g.posts.len(),
            1,
            "exactly one create POST, and no retry storm"
        );
        assert_eq!(
            g.posts[0]["tenant_id"],
            JsonValue::String(Uuid::nil().to_string()),
            "an unpresentable tenant must not be declared — coord resolves it server-side"
        );
        assert_eq!(
            g.posts[0]["intent"]["tenant_id"],
            JsonValue::String(tenant.to_string()),
            "the intent blob is forwarded verbatim; it is the top-level declaration that is gated"
        );
    }

    /// `gate_create_body_tenant`, table-driven: a declared tenant survives
    /// only when the scope's bearer can present it.
    #[test]
    fn gate_create_body_tenant_keeps_only_a_presentable_tenant() {
        let t = Uuid::from_bytes([0x31; 16]);
        let other = Uuid::from_bytes([0x32; 16]);
        let nil = Uuid::nil().to_string();
        let run = |scope: TenantScope, check: &dyn Fn(&Uuid) -> bool, count: usize| {
            let mut body = json!({ "tenant_id": t.to_string() });
            let eff = gate_create_body_tenant(&mut body, scope, check, count);
            (body["tenant_id"].as_str().unwrap().to_string(), eff)
        };
        assert_eq!(
            run(TenantScope::Owned(t), &|_| true, 1),
            (t.to_string(), TenantScope::Owned(t))
        );
        assert_eq!(
            run(TenantScope::Owned(other), &|_| true, 1),
            (nil.clone(), TenantScope::Owned(other))
        );
        assert_eq!(
            run(TenantScope::Unbacked(t), &|_| true, 1),
            (nil.clone(), TenantScope::Unbacked(t))
        );
        assert_eq!(
            run(TenantScope::Device, &|_| true, 1),
            (nil.clone(), TenantScope::Device)
        );
        // The machine-pin fill on a single-tenant box: kept, and the bearer is
        // that tenant's own slot.
        assert_eq!(
            run(TenantScope::Unresolved, &|_| true, 1),
            (t.to_string(), TenantScope::Owned(t))
        );
        // ...but not when the pin is unbacked, nor on a multi-bound device.
        assert_eq!(
            run(TenantScope::Unresolved, &|_| false, 1),
            (nil.clone(), TenantScope::Unbacked(t)),
            "an unbacked pin presents nothing, never the default binding"
        );
        assert_eq!(
            run(TenantScope::Unresolved, &|_| true, 2),
            (nil.clone(), TenantScope::Unresolved)
        );
        // An explicit null is a deliberate withholding and is left alone.
        let mut withheld = json!({ "tenant_id": JsonValue::Null });
        let eff = gate_create_body_tenant(&mut withheld, TenantScope::Unresolved, &|_| true, 1);
        assert_eq!(withheld["tenant_id"], JsonValue::Null);
        assert_eq!(eff, TenantScope::Unresolved);
    }

    /// Phase 8b slot-selector resolution: payload intent wins, then the
    /// top-level payload field, then the live registry record, else None
    /// (→ default slot, the pre-8b behavior).
    #[test]
    fn record_session_tenant_prefers_payload_then_registry() {
        let dir = tempfile::tempdir().unwrap();
        let outbox = build_outbox(dir.path());
        let coord = CoordSync::new_for_test(
            outbox,
            "http://127.0.0.1:1".to_string(),
            Duration::from_millis(50),
            Duration::from_secs(10),
        );
        let registry = build_registry(coord.clone());
        let intent_tenant = Uuid::from_bytes([0xA1; 16]);
        let payload_tenant = Uuid::from_bytes([0xB2; 16]);
        let registry_tenant = Uuid::from_bytes([0xC3; 16]);

        let mk = |session_id: Uuid, payload: JsonValue| OutboxRecord {
            machine_id: Uuid::new_v4(),
            session_id,
            seq: 1,
            event_kind: "heartbeat".to_string(),
            payload,
            recorded_at: chrono::Utc::now(),
            acked_at: None,
        };

        // 1. intent.tenant_id wins over the top-level field.
        let rec1 = mk(
            Uuid::new_v4(),
            json!({
                "intent": { "tenant_id": intent_tenant.to_string() },
                "tenant_id": payload_tenant.to_string(),
            }),
        );
        assert_eq!(
            record_session_tenant(&coord.inner, &rec1),
            TenantScope::Owned(intent_tenant)
        );

        // 2. top-level payload tenant_id when the intent has none.
        let rec2 = mk(
            Uuid::new_v4(),
            json!({ "tenant_id": payload_tenant.to_string() }),
        );
        assert_eq!(
            record_session_tenant(&coord.inner, &rec2),
            TenantScope::Owned(payload_tenant)
        );

        // 3. thin payload (heartbeat shape) → the live registry record's
        //    stamped tenant.
        let mut intent = make_test_intent();
        intent.tenant_id = Some(registry_tenant);
        let handle = registry.start(intent).unwrap();
        let rec3 = mk(handle.id(), json!({ "at": chrono::Utc::now() }));
        assert_eq!(
            record_session_tenant(&coord.inner, &rec3),
            TenantScope::Owned(registry_tenant)
        );

        // 4. unknown session + thin payload → Unresolved. NOT `Device`: the
        //    row has an owning session, we just cannot name its tenant, and
        //    that distinction is what arms the D2 degrade on a multi-bound
        //    device while leaving a single-bound one on the default slot.
        let rec4 = mk(Uuid::new_v4(), json!({}));
        assert_eq!(
            record_session_tenant(&coord.inner, &rec4),
            TenantScope::Unresolved
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn drain_treats_409_as_acked_for_started() {
        let _amb = crate::test_env::isolated_ambient();
        let dir = tempfile::tempdir().unwrap();
        let outbox = build_outbox(dir.path());
        let (base, rec) = spawn_fake_coord().await;
        rec.lock().await.next_post_conflict = true;

        let coord = CoordSync::new_for_test(
            outbox.clone(),
            base,
            Duration::from_millis(50),
            Duration::from_secs(10),
        );
        let registry = build_registry(coord.clone());
        // See drain_pushes: start the session before the drain loop so its
        // first poll finds the `started` row instead of sleeping TICK_IDLE.
        let handle = registry.start(make_test_intent()).unwrap();
        let id = handle.id();
        let _drain = coord.start_drain_task();

        wait_until(Duration::from_secs(5), || {
            let r = rec.try_lock();
            r.map(|g| !g.posts.is_empty()).unwrap_or(false)
        })
        .await;
        // Give the drain loop a beat to finish the ACK + state flip
        // after the response is observed.
        wait_until(Duration::from_secs(3), || {
            outbox.pending().map(|p| p.is_empty()).unwrap_or(false)
                && registry
                    .describe_by_id(id)
                    .map(|d| matches!(d.state, SessionState::PendingResolution))
                    .unwrap_or(false)
        })
        .await;
    }

    /// Plan `2026-09-23-remote-create-residuals-after-coord-registration-confirm`
    /// Phase 3: a `closed` row goes out as `PATCH /sessions/:id
    /// {state:"closed"}` — the device-accepted door coord finalizes — and never
    /// as the operator-admin `DELETE`, which 401s a device JWT.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn closed_row_is_a_patch_into_closed_not_a_delete() {
        let _amb = crate::test_env::isolated_ambient();
        let dir = tempfile::tempdir().unwrap();
        let outbox = build_outbox(dir.path());
        let (base, rec) = spawn_fake_coord().await;
        let coord = CoordSync::new_for_test(
            outbox.clone(),
            base,
            Duration::from_secs(3600),
            Duration::from_secs(3600),
        );
        let s = Uuid::new_v4();
        let row = outbox
            .record(
                Uuid::new_v4(),
                s,
                SessionEventKind::Closed,
                json!({ "id": s }),
            )
            .unwrap();

        let outcome = push_record(&coord.inner, &row).await;
        assert!(matches!(outcome, PushOutcome::Acked), "{outcome:?}");

        let g = rec.lock().await;
        assert!(
            g.deletes.is_empty(),
            "a close must never DELETE: {:?}",
            g.deletes
        );
        assert_eq!(g.patches.len(), 1, "exactly one PATCH: {:?}", g.patches);
        assert_eq!(g.patches[0].0, s);
        assert_eq!(g.patches[0].1, json!({ "state": "closed" }));
    }

    /// Phase 3: a 429 on a LIFECYCLE row is coord pacing the runner — the row
    /// is kept for retry (`Transport`), read as `rate_limited` so it never
    /// counts toward quarantine, and delivered once coord stops pacing. A
    /// `heartbeat` 429 keeps the shared ACK-drop rule: the next heartbeat
    /// supersedes it.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_429_on_a_lifecycle_row_is_retried_not_dropped() {
        let _amb = crate::test_env::isolated_ambient();
        let dir = tempfile::tempdir().unwrap();
        let outbox = build_outbox(dir.path());
        let (base, rec) = spawn_fake_coord().await;
        let coord = CoordSync::new_for_test(
            outbox.clone(),
            base,
            Duration::from_secs(3600),
            Duration::from_secs(3600),
        );
        let m = Uuid::new_v4();
        let s = Uuid::new_v4();
        for (kind, payload) in [
            (
                SessionEventKind::StateChange,
                json!({ "id": s, "state": "active" }),
            ),
            (SessionEventKind::Closed, json!({ "id": s })),
            // `finished` (plan 2026-10-10-remote-create-residuals-followups,
            // Phase 1): a one-shot work-axis PATCH, so a lost one leaves
            // coord prompting a session that is done.
            (
                SessionEventKind::Finished,
                json!({ "claude_session_id": "csid", "finished_at": 1 }),
            ),
        ] {
            rec.lock().await.next_patch_429 = 1;
            let row = outbox.record(m, s, kind, payload).unwrap();
            let first = push_record(&coord.inner, &row).await;
            match &first {
                PushOutcome::Transport(msg) => assert_eq!(
                    classify_push_failure(msg, false).0,
                    "rate_limited",
                    "{kind:?}: a lifecycle 429 must read as rate_limited so it never \
                     counts toward quarantine"
                ),
                other => panic!("{kind:?}: a 429 must be retried, got {other:?}"),
            }
            // The retry lands.
            let second = push_record(&coord.inner, &row).await;
            assert!(matches!(second, PushOutcome::Acked), "{kind:?}: {second:?}");
        }
        {
            let g = rec.lock().await;
            assert_eq!(g.patches.len(), 3, "{:?}", g.patches);
            assert_eq!(
                g.patches[2].1,
                json!({ "progress": {
                    "session_status": "finished",
                    "last_progress_at": "1970-01-01T00:00:00.001Z",
                } }),
                "the finished row was DELIVERED on retry"
            );
        }

        // `started` rides POST /sessions and is a lifecycle kind too.
        rec.lock().await.next_post_429 = 1;
        let started = outbox
            .record(m, s, SessionEventKind::Started, json!({ "id": s }))
            .unwrap();
        assert!(matches!(
            push_record(&coord.inner, &started).await,
            PushOutcome::Transport(_)
        ));

        // Heartbeat is not: its 429 is still the shared ACK-drop.
        rec.lock().await.next_patch_429 = 1;
        let hb = outbox
            .record(m, s, SessionEventKind::Heartbeat, json!({}))
            .unwrap();
        assert!(matches!(
            push_record(&coord.inner, &hb).await,
            PushOutcome::PermanentFailure(_)
        ));
    }

    /// Phase 3, drain level: a rate-limited `closed` row stays in the outbox
    /// through its 429s and is delivered — it is not ACK-dropped, and the
    /// session is not quarantined for coord pacing it.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn drain_retries_a_rate_limited_close_until_delivered() {
        let _amb = crate::test_env::isolated_ambient();
        let dir = tempfile::tempdir().unwrap();
        let outbox = build_outbox(dir.path());
        let (base, rec) = spawn_fake_coord().await;
        rec.lock().await.next_patch_429 = 2;
        let coord = CoordSync::new_for_test(
            outbox.clone(),
            base,
            Duration::from_secs(3600),
            Duration::from_secs(3600),
        );
        let s = Uuid::new_v4();
        outbox
            .record(
                Uuid::new_v4(),
                s,
                SessionEventKind::Closed,
                json!({ "id": s }),
            )
            .unwrap();
        let _drain = coord.start_drain_task();

        wait_until(Duration::from_secs(30), || {
            outbox.pending().map(|p| p.is_empty()).unwrap_or(false)
        })
        .await;
        let g = rec.lock().await;
        assert_eq!(g.next_patch_429, 0, "both 429s were served");
        assert!(
            g.patches
                .iter()
                .any(|(id, body)| *id == s && body == &json!({ "state": "closed" })),
            "the close was DELIVERED after its 429s, not dropped: {:?}",
            g.patches
        );
    }

    /// Phase 3 review: a rate-limited lifecycle row still BREAKS its session's
    /// chain — a later row of the same session (here a heartbeat) is not sent
    /// until the lifecycle row is delivered, so seq order survives the retry.
    /// With exactly one 429 served, a heartbeat that jumped the queue would be
    /// the first PATCH coord accepts.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_rate_limited_close_holds_the_sessions_later_rows_behind_it() {
        let _amb = crate::test_env::isolated_ambient();
        let dir = tempfile::tempdir().unwrap();
        let outbox = build_outbox(dir.path());
        let (base, rec) = spawn_fake_coord().await;
        rec.lock().await.next_patch_429 = 1;
        let coord = CoordSync::new_for_test(
            outbox.clone(),
            base,
            Duration::from_secs(3600),
            Duration::from_secs(3600),
        );
        let m = Uuid::new_v4();
        let s = Uuid::new_v4();
        let rows = vec![
            outbox
                .record(m, s, SessionEventKind::Closed, json!({ "id": s }))
                .unwrap(),
            outbox
                .record(m, s, SessionEventKind::Heartbeat, json!({}))
                .unwrap(),
        ];

        // Chain level: the 429 stops the chain at the lifecycle row.
        let abort = Arc::new(TickStop::default());
        let outcome =
            push_chain_until(coord.inner.clone(), rows, HashMap::new(), abort, true, None).await;
        assert!(outcome.blocked_on.is_some(), "the 429 must block the chain");
        assert!(
            outcome.succeeded.is_empty(),
            "nothing after the rate-limited close may be acked: {:?}",
            outcome.succeeded
        );
        assert!(
            rec.lock().await.patches.is_empty(),
            "the heartbeat was sent while the close ahead of it was still pending"
        );

        // Drain level: both rows land, the close first.
        let _drain = coord.start_drain_task();
        wait_until(Duration::from_secs(30), || {
            outbox.pending().map(|p| p.is_empty()).unwrap_or(false)
        })
        .await;
        let g = rec.lock().await;
        assert_eq!(g.patches.len(), 2, "{:?}", g.patches);
        assert_eq!(g.patches[0].1, json!({ "state": "closed" }));
        assert_eq!(g.patches[1].1, json!({ "heartbeat": true }));
    }

    /// Plan 2026-10-10-remote-create-residuals-followups, Phase 2: coord
    /// answers an `output_chunk` with 429 `transcript_sync_disabled` for as
    /// long as the tenant has transcript sync off. That is a standing tenant
    /// setting, not pacing — the chunk is ACK-dropped, and the session's
    /// `closed` row queued behind it in the same chain is then delivered
    /// instead of waiting behind a chunk that can never land.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_transcript_sync_disabled_429_is_dropped_and_unblocks_the_session() {
        let _amb = crate::test_env::isolated_ambient();
        let dir = tempfile::tempdir().unwrap();
        let outbox = build_outbox(dir.path());
        let (base, rec) = spawn_fake_coord().await;
        // The pre-egress shape (no `reason`), which an older coord sends: it
        // ACK-drops through the terminal-reason arm. The drain-only twin below
        // feeds coord's current egress body instead.
        rec.lock().await.output_429_body = Some(
            json!({
                "error": "transcript_sync_disabled",
                "stream": "transcript",
                "column_missing": false,
                "detail": "this tenant has transcript sync turned off",
            })
            .to_string(),
        );
        let coord = CoordSync::new_for_test(
            outbox.clone(),
            base,
            Duration::from_secs(3600),
            Duration::from_secs(3600),
        );
        let m = Uuid::new_v4();
        let s = Uuid::new_v4();
        let chunk = outbox
            .record(
                m,
                s,
                SessionEventKind::OutputChunk,
                json!({ "stream": "transcript", "chunk_offset": 0, "payload_b64": "eA==" }),
            )
            .unwrap();
        outbox
            .record(m, s, SessionEventKind::Closed, json!({ "id": s }))
            .unwrap();

        // Row level: the refusal is an ACK-drop, not a retry.
        assert!(
            matches!(push_record(&coord.inner, &chunk).await, PushOutcome::Acked),
            "a transcript_sync_disabled 429 must ACK-drop the chunk"
        );

        // Drain level: the chunk does not hold the close behind it.
        let _drain = coord.start_drain_task();
        wait_until(Duration::from_secs(30), || {
            outbox.pending().map(|p| p.is_empty()).unwrap_or(false)
        })
        .await;
        let g = rec.lock().await;
        assert!(g.output_429_served >= 2, "the drain pushed the chunk too");
        assert!(
            g.outputs.is_empty(),
            "coord accepted no chunk: {:?}",
            g.outputs
        );
        assert_eq!(g.patches.len(), 1, "{:?}", g.patches);
        assert_eq!(g.patches[0].0, s);
        assert_eq!(
            g.patches[0].1,
            json!({ "state": "closed" }),
            "the close queued behind the refused chunk was delivered"
        );
    }

    /// Drain-only twin of the test above (plan
    /// 2026-10-10-remote-create-residuals-followups, Phase 2 review): enters
    /// ONLY through `start_drain_task`, never a row-level helper, so it proves
    /// the production path end to end. coord answers every chunk 429
    /// `transcript_sync_disabled` with `reason: egress_off` (coord's literal
    /// egress refusal, [`COORD_EGRESS_REFUSAL_429`]); the chunk must be
    /// ACK-dropped and the `closed` row queued behind it in the same session
    /// delivered. Before the fix the chunk was a retried
    /// `Transport` forever and the close never left the outbox.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_transcript_sync_disabled_chunk_does_not_hold_the_close_behind_it_in_the_drain() {
        let _amb = crate::test_env::isolated_ambient();
        let dir = tempfile::tempdir().unwrap();
        let outbox = build_outbox(dir.path());
        let (base, rec) = spawn_fake_coord().await;
        rec.lock().await.output_429_body = Some(COORD_EGRESS_REFUSAL_429.to_string());
        let coord = CoordSync::new_for_test(
            outbox.clone(),
            base,
            Duration::from_secs(3600),
            Duration::from_secs(3600),
        );
        let m = Uuid::new_v4();
        let s = Uuid::new_v4();
        outbox
            .record(
                m,
                s,
                SessionEventKind::OutputChunk,
                json!({ "stream": "transcript", "chunk_offset": 0, "payload_b64": "eA==" }),
            )
            .unwrap();
        outbox
            .record(m, s, SessionEventKind::Closed, json!({ "id": s }))
            .unwrap();

        let _drain = coord.start_drain_task();
        wait_until(Duration::from_secs(30), || {
            outbox.pending().map(|p| p.is_empty()).unwrap_or(false)
        })
        .await;
        let g = rec.lock().await;
        assert_eq!(
            g.output_429_served, 1,
            "the chunk was offered exactly once, then ACK-dropped"
        );
        assert!(
            g.outputs.is_empty(),
            "coord accepted no chunk: {:?}",
            g.outputs
        );
        assert_eq!(g.patches.len(), 1, "{:?}", g.patches);
        assert_eq!(g.patches[0].0, s);
        assert_eq!(
            g.patches[0].1,
            json!({ "state": "closed" }),
            "the close queued behind the refused chunk was delivered"
        );
        drop(g);
        assert!(
            outbox.pending().unwrap().is_empty(),
            "nothing is left pending behind the dropped chunk"
        );
    }

    /// Plan 2026-10-10-remote-create-residuals-followups, Phase 1, entered
    /// ONLY through `start_drain_task`: coord answers the first `finished`
    /// PATCH 429 and the second 200. The drain must keep the row and deliver
    /// it on retry — so a SECOND PATCH happens and is recorded. Before the
    /// fix the 429 reached `write_failure_outcome`, the row was ACK-dropped,
    /// and coord never recorded a finished PATCH at all.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_429_on_a_finished_row_is_retried_by_the_drain() {
        let _amb = crate::test_env::isolated_ambient();
        let dir = tempfile::tempdir().unwrap();
        let outbox = build_outbox(dir.path());
        let (base, rec) = spawn_fake_coord().await;
        rec.lock().await.next_patch_429 = 1;
        let coord = CoordSync::new_for_test(
            outbox.clone(),
            base,
            Duration::from_secs(3600),
            Duration::from_secs(3600),
        );
        let s = Uuid::new_v4();
        outbox
            .record(
                Uuid::new_v4(),
                s,
                SessionEventKind::Finished,
                json!({ "claude_session_id": "csid", "finished_at": 1 }),
            )
            .unwrap();

        let _drain = coord.start_drain_task();
        wait_until(Duration::from_secs(30), || {
            outbox.pending().map(|p| p.is_empty()).unwrap_or(false)
        })
        .await;
        let g = rec.lock().await;
        assert_eq!(g.next_patch_429, 0, "the one-shot 429 was served");
        assert_eq!(
            g.patches.len(),
            1,
            "the finished row was PATCHed again after the 429 and delivered: {:?}",
            g.patches
        );
        assert_eq!(g.patches[0].0, s);
        assert_eq!(
            g.patches[0].1,
            json!({ "progress": {
                "session_status": "finished",
                "last_progress_at": "1970-01-01T00:00:00.001Z",
            } })
        );
    }

    /// End to end (review round 1): a RESTAMPED mark drains with the NEW time.
    /// The lifecycle store's restamp → its finish observer → the registrar's
    /// `finished` outbox row → `push_record` → the PATCH coord receives, whose
    /// `last_progress_at` is the SECOND finish's stamp, not the first's.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_restamped_finish_drains_with_the_new_last_progress_at() {
        use crate::claude_session::coord_register::AiCoordRegistrar;
        use crate::session::session_lifecycle_store::{test_open_record, SessionLifecycleStore};

        let _amb = crate::test_env::isolated_ambient();
        let dir = tempfile::tempdir().unwrap();
        let outbox = build_outbox(dir.path());
        let (base, rec) = spawn_fake_coord().await;
        let coord = CoordSync::new_for_test(
            outbox.clone(),
            base,
            Duration::from_secs(3600),
            Duration::from_secs(3600),
        );
        let coord_row = Uuid::new_v4();
        let reg = AiCoordRegistrar::with_tenant_resolver(outbox.clone(), Uuid::new_v4(), || None);
        reg.attach_terminal_coord_lookup(move |_| Some(coord_row));
        let store = Arc::new(
            SessionLifecycleStore::open(dir.path().join("terminal-sessions.json")).unwrap(),
        );
        {
            let reg = reg.clone();
            store.attach_finish_observer(move |r| reg.forward_finish_change(r));
        }
        store.record_open(test_open_record("s"));

        let first = store
            .set_finished("s", true, Some("first".into()))
            .unwrap()
            .record
            .finished_at
            .unwrap();
        store.mark_finish_synced("s", Some(first));
        // Revived, then finished again: a reason-carrying re-finish restamps.
        let again = store
            .set_finished("s", true, Some("again".into()))
            .unwrap()
            .record
            .finished_at
            .unwrap();
        assert_ne!(again, first);

        let rows: Vec<_> = outbox
            .pending()
            .unwrap()
            .into_iter()
            .filter(|r| r.event_kind == SessionEventKind::Finished.as_str())
            .collect();
        assert_eq!(
            rows.len(),
            2,
            "the first finish and the re-sent one: {rows:?}"
        );
        let last = rows.last().unwrap();
        assert_eq!(
            last.payload["finished_at"], again,
            "the re-sent row carries the NEW stamp"
        );
        let outcome = push_record(&coord.inner, last).await;
        assert!(matches!(outcome, PushOutcome::Acked), "{outcome:?}");

        let expected = chrono::DateTime::<chrono::Utc>::from_timestamp_millis(again)
            .unwrap()
            .to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
        let g = rec.lock().await;
        let (id, body) = g.patches.last().expect("the re-sent finish was PATCHed");
        assert_eq!(
            *id, coord_row,
            "addressed to the session's coord row by PATH"
        );
        assert_eq!(body["progress"]["session_status"], "finished");
        assert_eq!(
            body["progress"]["last_progress_at"],
            expected.as_str(),
            "coord is told the SECOND finish's time: {body}"
        );
    }

    /// The other standing `output_chunk` refusal, `warm_quota_exceeded`, is
    /// still an ACK-drop through the same parser; a 429 whose body names
    /// neither reason in its `error` field — an edge rate limit, or a page
    /// that only MENTIONS a reason in prose — stays retryable.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn output_chunk_429_drops_only_on_a_parsed_terminal_reason() {
        let _amb = crate::test_env::isolated_ambient();
        let dir = tempfile::tempdir().unwrap();
        let outbox = build_outbox(dir.path());
        let (base, rec) = spawn_fake_coord().await;
        let coord = CoordSync::new_for_test(
            outbox.clone(),
            base,
            Duration::from_secs(3600),
            Duration::from_secs(3600),
        );
        let s = Uuid::new_v4();
        let chunk = outbox
            .record(
                Uuid::new_v4(),
                s,
                SessionEventKind::OutputChunk,
                json!({ "stream": "transcript", "chunk_offset": 0, "payload_b64": "eA==" }),
            )
            .unwrap();

        rec.lock().await.output_429_body = Some(
            json!({ "error": "warm_quota_exceeded", "tenant_warm_bytes": 10, "quota": 5 })
                .to_string(),
        );
        assert!(
            matches!(push_record(&coord.inner, &chunk).await, PushOutcome::Acked),
            "warm_quota_exceeded ACK-drops the chunk"
        );

        // A `transcript_sync_disabled` with no `reason` (an older coord)
        // ACK-drops through the terminal arm, and so does one still carrying
        // `column_missing`: coord now always sends it `false`, and the runner
        // no longer reads it, so `true` is not a retryable deploy window.
        for body in [
            json!({ "error": "transcript_sync_disabled" }),
            json!({ "error": "transcript_sync_disabled", "column_missing": false }),
            json!({ "error": "transcript_sync_disabled", "column_missing": true }),
        ] {
            rec.lock().await.output_429_body = Some(body.to_string());
            assert!(
                matches!(push_record(&coord.inner, &chunk).await, PushOutcome::Acked),
                "{body}: a standing transcript_sync_disabled ACK-drops the chunk"
            );
        }

        for body in [
            json!({ "error": "rate_limited" }).to_string(),
            "upstream says transcript_sync_disabled and warm_quota_exceeded".to_string(),
            json!({ "detail": "transcript_sync_disabled" }).to_string(),
        ] {
            rec.lock().await.output_429_body = Some(body.clone());
            match push_record(&coord.inner, &chunk).await {
                PushOutcome::Transport(msg) => assert_eq!(
                    classify_push_failure(&msg, false).0,
                    "rate_limited",
                    "{body}: a retryable 429 never counts toward quarantine"
                ),
                other => panic!("{body}: must be retried, got {other:?}"),
            }
        }
    }

    /// Coord's ingest-side egress refusal is recognised by its parsed fields
    /// only — `error: transcript_sync_disabled` with `reason: egress_off`
    /// ([`COORD_EGRESS_REFUSAL_429`]) is ACK-dropped and counted, while a body
    /// that merely MENTIONS egress_off (in `detail`, or a proxy page) stays
    /// retryable, so the chunk is not lost. `{"error":"egress_off"}` is the
    /// runner's own local-route shape, which coord never sends on this route:
    /// it is retried like any other unrecognised 429.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn output_chunk_egress_off_429_drops_only_on_the_parsed_error_and_reason() {
        let _amb = crate::test_env::isolated_ambient();
        let dir = tempfile::tempdir().unwrap();
        let outbox = build_outbox(dir.path());
        let (base, rec) = spawn_fake_coord().await;
        let coord = CoordSync::new_for_test(
            outbox.clone(),
            base,
            Duration::from_secs(3600),
            Duration::from_secs(3600),
        );
        let chunk = outbox
            .record(
                Uuid::new_v4(),
                Uuid::new_v4(),
                SessionEventKind::OutputChunk,
                json!({ "stream": "transcript", "chunk_offset": 0, "payload_b64": "eA==" }),
            )
            .unwrap();

        for body in [
            json!({ "error": "rate_limited", "detail": "egress_off for another flow" }).to_string(),
            json!({ "error": "rate_limited", "reason": "egress_off" }).to_string(),
            json!({ "detail": "egress_off" }).to_string(),
            "<html>proxy says egress_off</html>".to_string(),
        ] {
            rec.lock().await.output_429_body = Some(body.clone());
            match push_record(&coord.inner, &chunk).await {
                PushOutcome::Transport(msg) => assert_eq!(
                    classify_push_failure(&msg, false).0,
                    "rate_limited",
                    "{body}: a 429 that only mentions egress_off is retried"
                ),
                other => panic!("{body}: must be retried, got {other:?}"),
            }
        }

        rec.lock().await.output_429_body =
            Some(json!({ "error": "egress_off", "flow": "transcript_sync" }).to_string());
        match push_record(&coord.inner, &chunk).await {
            PushOutcome::Transport(msg) => assert_eq!(
                classify_push_failure(&msg, false).0,
                "rate_limited",
                "the runner's local-route `error: egress_off` shape is not coord's - retried"
            ),
            other => panic!("`error: egress_off` must be retried, got {other:?}"),
        }

        rec.lock().await.output_429_body = Some(COORD_EGRESS_REFUSAL_429.to_string());
        let before = OUTPUT_CHUNKS_DROPPED_EGRESS_OFF.load(Ordering::Relaxed);
        assert!(
            matches!(push_record(&coord.inner, &chunk).await, PushOutcome::Acked),
            "coord's egress refusal ACK-drops the chunk"
        );
        // Secondary: the counter is process-global and the egress source-gate
        // tests bump it concurrently, so this can only pass spuriously, never
        // fail spuriously. The pure predicate test below is the proof.
        assert!(
            OUTPUT_CHUNKS_DROPPED_EGRESS_OFF.load(Ordering::Relaxed) > before,
            "the egress_off drop is counted"
        );
    }

    #[test]
    fn output_chunk_429_is_egress_off_reads_the_reason_field() {
        assert!(
            output_chunk_429_is_egress_off(COORD_EGRESS_REFUSAL_429),
            "coord's literal egress refusal"
        );
        assert!(!output_chunk_429_is_egress_off(
            r#"{"error":"transcript_sync_disabled"}"#
        ));
        assert!(!output_chunk_429_is_egress_off(
            r#"{"error":"rate_limited","reason":"egress_off"}"#
        ));
        assert!(!output_chunk_429_is_egress_off(
            r#"{"error":"transcript_sync_disabled","reason":"legacy_column"}"#
        ));
        assert!(
            !output_chunk_429_is_egress_off(r#"{"error":"egress_off"}"#),
            "the runner's own local-route shape is not coord's"
        );
        assert!(!output_chunk_429_is_egress_off(
            r#"{"error":"rate_limited","detail":"egress_off"}"#
        ));
        assert!(!output_chunk_429_is_egress_off(
            r#"{"detail":"egress_off"}"#
        ));
        assert!(!output_chunk_429_is_egress_off("egress_off"));
        assert!(!output_chunk_429_is_egress_off(""));
    }

    #[test]
    fn output_chunk_terminal_429_reason_reads_the_error_field() {
        assert_eq!(
            output_chunk_terminal_429_reason(r#"{"error":"transcript_sync_disabled"}"#),
            Some("transcript_sync_disabled")
        );
        assert_eq!(
            output_chunk_terminal_429_reason(r#"{"error":"warm_quota_exceeded","quota":1}"#),
            Some("warm_quota_exceeded")
        );
        assert_eq!(
            output_chunk_terminal_429_reason(r#"{"error":"rate_limited"}"#),
            None
        );
        assert_eq!(
            output_chunk_terminal_429_reason(COORD_EGRESS_REFUSAL_429),
            Some("transcript_sync_disabled"),
            "coord's egress refusal is a standing answer"
        );
        assert_eq!(
            output_chunk_terminal_429_reason(
                r#"{"error":"transcript_sync_disabled","column_missing":true}"#
            ),
            Some("transcript_sync_disabled"),
            "column_missing is not read: coord no longer sends it true"
        );
        assert_eq!(output_chunk_terminal_429_reason(r#"{"error":42}"#), None);
        assert_eq!(
            output_chunk_terminal_429_reason("transcript_sync_disabled"),
            None
        );
        assert_eq!(output_chunk_terminal_429_reason(""), None);
    }

    /// Phase 3 review: a 404 on the `closed` PATCH (coord no longer has the
    /// row) is ACK-dropped, not retried forever — only a 429 is transient for
    /// lifecycle rows.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_404_on_the_close_patch_is_acked_not_retried() {
        let _amb = crate::test_env::isolated_ambient();
        let dir = tempfile::tempdir().unwrap();
        let outbox = build_outbox(dir.path());
        let (base, rec) = spawn_fake_coord().await;
        rec.lock().await.patch_returns_404 = true;
        let coord = CoordSync::new_for_test(
            outbox.clone(),
            base,
            Duration::from_secs(3600),
            Duration::from_secs(3600),
        );
        let s = Uuid::new_v4();
        let row = outbox
            .record(
                Uuid::new_v4(),
                s,
                SessionEventKind::Closed,
                json!({ "id": s }),
            )
            .unwrap();
        assert!(
            matches!(
                push_record(&coord.inner, &row).await,
                PushOutcome::PermanentFailure(_)
            ),
            "a 404 on the close is permanent"
        );

        let _drain = coord.start_drain_task();
        wait_until(Duration::from_secs(10), || {
            outbox.pending().map(|p| p.is_empty()).unwrap_or(false)
        })
        .await;
        // A few more ticks: the dropped row must not be re-sent.
        tokio::time::sleep(Duration::from_millis(1500)).await;
        assert_eq!(
            rec.lock().await.patches.len(),
            2,
            "one direct push + one drain push, then no retries"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn drain_retries_after_5xx() {
        let _amb = crate::test_env::isolated_ambient();
        let dir = tempfile::tempdir().unwrap();
        let outbox = build_outbox(dir.path());
        let (base, rec) = spawn_fake_coord().await;
        rec.lock().await.next_post_5xx = 2; // fail twice, then succeed

        let coord = CoordSync::new_for_test(
            outbox.clone(),
            base,
            Duration::from_millis(50),
            Duration::from_secs(10),
        );
        let registry = build_registry(coord.clone());
        // See drain_pushes: session before the drain loop to avoid the
        // empty-poll TICK_IDLE sleep racing the test budget.
        let _h = registry.start(make_test_intent()).unwrap();
        let _drain = coord.start_drain_task();

        // Backoff escalates after each fail (1s, 2s, …). After two 5xx
        // failures + one success the queue is empty.
        wait_until(Duration::from_secs(30), || {
            outbox.pending().map(|p| p.is_empty()).unwrap_or(false)
        })
        .await;
    }

    /// Bounded-parallel drain, semantic half: a transport error stops the
    /// failing session's chain at the FIRST failure (seq order on reconnect)
    /// and trips the shared abort flag.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn transport_error_stops_the_chain_and_trips_the_abort_flag() {
        let _amb = crate::test_env::isolated_ambient();
        let dir = tempfile::tempdir().unwrap();
        let outbox = build_outbox(dir.path());
        let (base, rec) = spawn_fake_coord().await;
        rec.lock().await.next_patch_5xx = 100;

        let coord = CoordSync::new_for_test(
            outbox.clone(),
            base,
            Duration::from_secs(3600),
            Duration::from_secs(3600),
        );
        let m = Uuid::new_v4();
        let s = Uuid::new_v4();
        let records: Vec<OutboxRecord> = (0..3)
            .map(|_| {
                outbox
                    .record(
                        m,
                        s,
                        SessionEventKind::StateChange,
                        json!({ "state": "active" }),
                    )
                    .unwrap()
            })
            .collect();

        let abort = Arc::new(TickStop::default());
        let outcome = push_chain_until(
            coord.inner.clone(),
            records,
            HashMap::new(),
            abort.clone(),
            true,
            None,
        )
        .await;

        assert!(outcome.had_transport_error);
        assert!(
            outcome.succeeded.is_empty(),
            "nothing may be acked when the transport is down"
        );
        assert!(
            abort.all.load(Ordering::Relaxed),
            "a transport error must trip the shared abort flag"
        );
        assert_eq!(
            100 - rec.lock().await.next_patch_5xx,
            1,
            "the chain must stop at the FIRST transport error, not push its tail"
        );
    }

    /// The other half of the abort contract: a chain that starts after the
    /// flag is set issues no requests at all.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_aborted_chain_issues_no_requests() {
        let dir = tempfile::tempdir().unwrap();
        let outbox = build_outbox(dir.path());
        let (base, rec) = spawn_fake_coord().await;
        rec.lock().await.next_patch_5xx = 100;

        let coord = CoordSync::new_for_test(
            outbox.clone(),
            base,
            Duration::from_secs(3600),
            Duration::from_secs(3600),
        );
        let m = Uuid::new_v4();
        let s = Uuid::new_v4();
        let records: Vec<OutboxRecord> = (0..3)
            .map(|_| {
                outbox
                    .record(m, s, SessionEventKind::Heartbeat, json!({}))
                    .unwrap()
            })
            .collect();

        let abort = Arc::new(TickStop::default());
        abort.all.store(true, Ordering::Relaxed);
        let outcome = push_chain_until(
            coord.inner.clone(),
            records,
            HashMap::new(),
            abort,
            false,
            None,
        )
        .await;

        assert!(outcome.succeeded.is_empty());
        assert!(!outcome.had_transport_error);
        assert_eq!(
            rec.lock().await.next_patch_5xx,
            100,
            "an already-aborted chain must not issue a single request"
        );
    }

    /// Bounded-parallel drain, budget half: a coord outage with many pending
    /// sessions must cost at most MAX_CONCURRENT_PUSH_CHAINS in-flight
    /// requests, not one per pending record.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_coord_outage_bounds_in_flight_pushes() {
        let dir = tempfile::tempdir().unwrap();
        let outbox = build_outbox(dir.path());
        let (base, rec) = spawn_fake_coord().await;
        rec.lock().await.next_patch_5xx = 1000;

        let coord = CoordSync::new_for_test(
            outbox.clone(),
            base,
            Duration::from_secs(3600),
            Duration::from_secs(3600),
        );
        // 40 independent sessions, one undelivered row each.
        let m = Uuid::new_v4();
        let events: Vec<crate::session::local_store::OutboxEvent> = (0..40)
            .map(|_| {
                crate::session::local_store::OutboxEvent::new(
                    m,
                    Uuid::new_v4(),
                    SessionEventKind::StateChange,
                    json!({ "state": "active" }),
                )
            })
            .collect();
        outbox.record_batch(events).unwrap();
        assert_eq!(outbox.pending().unwrap().len(), 40);

        let _drain = coord.start_drain_task();
        // The first tick fires immediately, then backs off for TICK_BUSY (1s),
        // so this samples exactly one tick.
        tokio::time::sleep(Duration::from_millis(350)).await;
        let attempted = 1000 - rec.lock().await.next_patch_5xx;
        assert!(
            attempted <= MAX_CONCURRENT_PUSH_CHAINS,
            "an outage must not fan out to one request per pending record: \
             {attempted} issued for 40 pending rows"
        );
        // And nothing was acked — every row survives for the next tick.
        assert_eq!(outbox.pending().unwrap().len(), 40);
    }

    /// A session already known to be failing does NOT trip the shared abort
    /// flag when it is retried — its failure says nothing about coord.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_known_failing_chain_does_not_trip_the_abort_flag() {
        let dir = tempfile::tempdir().unwrap();
        let outbox = build_outbox(dir.path());
        let (base, rec) = spawn_fake_coord().await;
        rec.lock().await.next_patch_5xx = 100;
        let coord = CoordSync::new_for_test(
            outbox.clone(),
            base,
            Duration::from_secs(3600),
            Duration::from_secs(3600),
        );
        let records = vec![outbox
            .record(
                Uuid::new_v4(),
                Uuid::new_v4(),
                SessionEventKind::StateChange,
                json!({ "state": "active" }),
            )
            .unwrap()];
        let abort = Arc::new(TickStop::default());
        let outcome = push_chain_until(
            coord.inner.clone(),
            records,
            HashMap::new(),
            abort.clone(),
            false,
            None,
        )
        .await;
        assert!(
            outcome.blocked_on.is_some(),
            "the chain is blocked on its row"
        );
        assert!(
            !abort.all.load(Ordering::Relaxed),
            "a known-failing session's retry must not stall every other session"
        );
    }

    /// A fake coord that accepts every TCP connection and closes it without
    /// answering — a network-class failure with NO HTTP status. Returns the
    /// base URL and the number of connections accepted (one per push).
    async fn spawn_dropping_coord() -> (String, Arc<std::sync::atomic::AtomicUsize>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let accepted = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counter = accepted.clone();
        tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                counter.fetch_add(1, Ordering::SeqCst);
                drop(stream);
            }
        });
        (format!("http://{addr}"), accepted)
    }

    /// Phase 2 of plan
    /// `2026-10-11-a-live-runner-sessions-coord-row-once-reaped-stays-closed-under-its-own-heartbeats`:
    /// a heartbeat answered with an HTTP 5xx is ACK-dropped and leaves its
    /// session unblocked — and, since coord's edge answered, it is NOT outage
    /// evidence: no abort, no `had_transport_error`.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_heartbeat_5xx_is_dropped_without_tripping_the_abort() {
        let dir = tempfile::tempdir().unwrap();
        let outbox = build_outbox(dir.path());
        let (base, rec) = spawn_fake_coord().await;
        rec.lock().await.next_patch_5xx = 100;
        let coord = CoordSync::new_for_test(
            outbox.clone(),
            base,
            Duration::from_secs(3600),
            Duration::from_secs(3600),
        );
        let m = Uuid::new_v4();
        let s = Uuid::new_v4();
        let records: Vec<OutboxRecord> = (0..3)
            .map(|_| {
                outbox
                    .record(m, s, SessionEventKind::Heartbeat, json!({}))
                    .unwrap()
            })
            .collect();

        let abort = Arc::new(TickStop::default());
        let outcome = push_chain_until(
            coord.inner.clone(),
            records,
            HashMap::new(),
            abort.clone(),
            true,
            None,
        )
        .await;

        assert_eq!(
            outcome.succeeded.len(),
            3,
            "every failed heartbeat is dropped"
        );
        assert!(
            !outcome.acked_by_coord,
            "a dropped row is not coord taking it"
        );
        assert!(
            outcome.blocked_on.is_none(),
            "a failing heartbeat must never become the session's blocking head"
        );
        assert!(
            !outcome.had_transport_error,
            "a 5xx answer is not an outage"
        );
        assert!(
            !abort.all.load(Ordering::Relaxed),
            "a 5xx heartbeat must not stop other sessions' chains"
        );
        assert_eq!(100 - rec.lock().await.next_patch_5xx, 3);
    }

    /// The outage half: a heartbeat that got NO HTTP answer (the connection
    /// was dropped) is still dropped, but it trips the abort on a fresh
    /// failure, so an unreachable coord stays bounded.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_heartbeat_network_failure_is_dropped_and_trips_the_abort() {
        let dir = tempfile::tempdir().unwrap();
        let outbox = build_outbox(dir.path());
        let (base, accepted) = spawn_dropping_coord().await;
        let coord = CoordSync::new_for_test(
            outbox.clone(),
            base,
            Duration::from_secs(3600),
            Duration::from_secs(3600),
        );
        let m = Uuid::new_v4();
        let s = Uuid::new_v4();
        let records: Vec<OutboxRecord> = (0..3)
            .map(|_| {
                outbox
                    .record(m, s, SessionEventKind::Heartbeat, json!({}))
                    .unwrap()
            })
            .collect();
        let first = (records[0].session_id, records[0].seq);

        let abort = Arc::new(TickStop::default());
        let outcome = push_chain_until(
            coord.inner.clone(),
            records,
            HashMap::new(),
            abort.clone(),
            true,
            None,
        )
        .await;

        assert!(outcome.had_transport_error);
        assert!(!outcome.acked_by_coord);
        assert!(outcome.blocked_on.is_none());
        assert_eq!(
            outcome.succeeded,
            vec![first],
            "the failed heartbeat is dropped"
        );
        assert!(
            abort.all.load(Ordering::Relaxed),
            "a fresh network-class heartbeat failure trips the abort flag"
        );
        assert_eq!(
            accepted.load(Ordering::SeqCst),
            1,
            "the tripped abort stops the chain after one request"
        );

        // A known-failing session (trip_abort = false) drops its heartbeats
        // without tripping anything.
        let records: Vec<OutboxRecord> = (0..2)
            .map(|_| {
                outbox
                    .record(m, s, SessionEventKind::Heartbeat, json!({}))
                    .unwrap()
            })
            .collect();
        let abort = Arc::new(TickStop::default());
        let outcome = push_chain_until(
            coord.inner.clone(),
            records,
            HashMap::new(),
            abort.clone(),
            false,
            None,
        )
        .await;
        assert_eq!(outcome.succeeded.len(), 2);
        assert!(outcome.blocked_on.is_none());
        assert!(!abort.all.load(Ordering::Relaxed));
    }

    /// Drain-level outage bound for heartbeats: 40 pending heartbeat sessions
    /// against an unreachable coord cost at most MAX_CONCURRENT_PUSH_CHAINS
    /// requests in the tick, the tick reads as an outage, and nothing counts
    /// as coord having taken a row.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_heartbeat_only_outage_is_bounded_and_reads_as_an_outage() {
        let _amb = crate::test_env::isolated_ambient();
        let dir = tempfile::tempdir().unwrap();
        let outbox = build_outbox(dir.path());
        let (base, accepted) = spawn_dropping_coord().await;
        let coord = CoordSync::new_for_test(
            outbox.clone(),
            base,
            Duration::from_secs(3600),
            Duration::from_secs(3600),
        );
        let m = Uuid::new_v4();
        let events: Vec<crate::session::local_store::OutboxEvent> = (0..40)
            .map(|_| {
                crate::session::local_store::OutboxEvent::new(
                    m,
                    Uuid::new_v4(),
                    SessionEventKind::Heartbeat,
                    json!({}),
                )
            })
            .collect();
        outbox.record_batch(events).unwrap();

        let mut state = DrainState::default();
        let tick = drain_tick(&coord.inner, &mut state).await;

        let issued = accepted.load(Ordering::SeqCst);
        assert!(issued >= 1);
        assert!(
            issued <= MAX_CONCURRENT_PUSH_CHAINS,
            "an unreachable coord must not fan out: {issued} requests for 40 heartbeats"
        );
        assert!(tick.outage, "an unreachable coord is an outage");
        assert!(state.last_ack.is_none(), "nothing was taken by coord");
        assert_eq!(state.ack_ticks, 0);
        assert!(state.quarantined.is_empty());
        assert!(
            state.retry.is_empty(),
            "a heartbeat never blocks its session"
        );
    }

    /// The incident shape: one session's heartbeat PATCH answers 502 while coord
    /// serves everyone else. That 502 must not abort the other sessions'
    /// chains: every healthy heartbeat goes out in the same tick.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn one_sessions_heartbeat_502_does_not_abort_other_sessions() {
        let _amb = crate::test_env::isolated_ambient();
        let dir = tempfile::tempdir().unwrap();
        let outbox = build_outbox(dir.path());
        let (base, rec) = spawn_fake_coord().await;
        let coord = CoordSync::new_for_test(
            outbox.clone(),
            base,
            Duration::from_secs(3600),
            Duration::from_secs(3600),
        );
        let m = Uuid::new_v4();
        // `pending()` sorts by (session_id, seq), so this id makes the failing
        // session's chain run FIRST — its 502 lands while most healthy chains
        // have not started, which is exactly where the old code's abort trip
        // stopped them. A random id could sort last and pass on the old code.
        let failing = Uuid::from_u128(1);
        rec.lock().await.poison_patch_ids.push(failing);
        // More healthy sessions than the concurrency bound, so some chains
        // start only after the failing one has already answered.
        let healthy: Vec<Uuid> = (0..3 * MAX_CONCURRENT_PUSH_CHAINS)
            .map(|_| Uuid::new_v4())
            .collect();
        let mut events = vec![crate::session::local_store::OutboxEvent::new(
            m,
            failing,
            SessionEventKind::Heartbeat,
            json!({}),
        )];
        events.extend(healthy.iter().map(|sid| {
            crate::session::local_store::OutboxEvent::new(
                m,
                *sid,
                SessionEventKind::Heartbeat,
                json!({}),
            )
        }));
        outbox.record_batch(events).unwrap();

        let mut state = DrainState::default();
        let tick = drain_tick(&coord.inner, &mut state).await;

        assert!(tick.ran_any);
        assert!(state.last_ack.is_some());
        let g = rec.lock().await;
        for sid in &healthy {
            assert_eq!(
                g.patches.iter().filter(|(id, _)| id == sid).count(),
                1,
                "every healthy session's heartbeat went out in the same tick"
            );
        }
        drop(g);
        assert!(
            outbox.pending().unwrap().is_empty(),
            "the failed heartbeat is dropped and every healthy one is taken"
        );
        assert!(!state.retry.contains_key(&failing));
        assert!(state.quarantined.is_empty());
    }

    /// A tick in which EVERY pending row is a heartbeat answered 5xx: coord's
    /// edge answered, so it is not an outage, the rows are dropped, and nothing
    /// counts as coord having taken a row.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_all_heartbeat_5xx_tick_is_not_an_outage() {
        let _amb = crate::test_env::isolated_ambient();
        let dir = tempfile::tempdir().unwrap();
        let outbox = build_outbox(dir.path());
        let (base, rec) = spawn_fake_coord().await;
        rec.lock().await.fail_all = true;
        let coord = CoordSync::new_for_test(
            outbox.clone(),
            base,
            Duration::from_secs(3600),
            Duration::from_secs(3600),
        );
        let m = Uuid::new_v4();
        for _ in 0..3 {
            outbox
                .record(m, Uuid::new_v4(), SessionEventKind::Heartbeat, json!({}))
                .unwrap();
        }

        let mut state = DrainState::default();
        let tick = drain_tick(&coord.inner, &mut state).await;

        assert!(!tick.outage, "a 5xx answer is not an unreachable coord");
        assert!(tick.ran_any);
        assert!(outbox.pending().unwrap().is_empty(), "all three dropped");
        assert!(state.last_ack.is_none(), "coord took nothing");
        assert!(state.retry.is_empty());
        assert_eq!(
            tick.heartbeats_dropped_on_failure, 3,
            "each 5xx-dropped heartbeat is counted as a failure drop"
        );
        assert_eq!(
            tick.heartbeats_dropped_on_failure_by_kind,
            BTreeMap::from([("server_error", 3)])
        );
        assert_eq!(tick.heartbeats_superseded, 0);
        // The tick's counts reached the process totals `/health` serves.
        assert_static_floor(
            &HEARTBEATS_DROPPED_ON_FAILURE,
            3,
            "heartbeatsDroppedOnFailure",
        );
        assert_static_floor(
            &HEARTBEATS_DROPPED_ON_FAILURE_BY_KIND[heartbeat_drop_kind_slot("server_error")],
            3,
            "heartbeatsDroppedOnFailureByKind.server_error",
        );
        // The `/health` cell the drain writes carries them. A floor read is
        // parallel-safe: only `snapshot_heartbeat_drops` writes these fields,
        // under the cell's mutex, from statics that never decrease, so a later
        // writer can only raise them.
        let served = session_outbox_health_json();
        assert!(served["heartbeatsDroppedOnFailure"]
            .as_u64()
            .is_some_and(|n| n >= 3));
        assert!(served["heartbeatsDroppedOnFailureByKind"]["server_error"]
            .as_u64()
            .is_some_and(|n| n >= 3));
        // Only non-zero kinds are served (so zero drops render `{}`); the
        // `conflict` slot is always 0, so dropping the filter fails here.
        let mut h = SessionOutboxHealth::default();
        snapshot_heartbeat_drops(&mut h);
        assert!(h
            .heartbeats_dropped_on_failure_by_kind
            .values()
            .all(|n| *n > 0));
    }

    /// Every kind [`classify_push_failure`] returns for today's status classes
    /// has its own slot in [`HEARTBEAT_DROP_KINDS`], so no heartbeat drop is
    /// folded into another kind's count. One sample per status class, plus the
    /// two no-status arms; a new classifier arm needs a new sample here.
    #[test]
    fn every_push_failure_kind_has_a_heartbeat_drop_slot() {
        let samples: [(&str, bool); 11] = [
            ("[timeout] no answer", false),
            ("connection refused", false),
            ("no status", true),
            ("503 Service Unavailable: x", false),
            ("429 Too Many Requests: x", true),
            ("409 Conflict: x", true),
            ("404 Not Found: x", true),
            ("401 Unauthorized: x", true),
            ("403 Forbidden: x", true),
            ("422 Unprocessable Entity: x", true),
            ("302 Found: x", false),
        ];
        let mut seen = std::collections::BTreeSet::new();
        for (msg, permanent) in samples {
            let (kind, _) = classify_push_failure(msg, permanent);
            assert!(
                HEARTBEAT_DROP_KINDS.contains(&kind),
                "{msg:?} classified as {kind:?}, which has no slot"
            );
            assert_eq!(HEARTBEAT_DROP_KINDS[heartbeat_drop_kind_slot(kind)], kind);
            seen.insert(kind);
        }
        // The samples reach the whole vocabulary, so a kind dropped from the
        // list (or one the classifier stops producing) fails here too.
        assert_eq!(seen.len(), HEARTBEAT_DROP_KINDS.len());
    }

    /// Reads a process-global heartbeat drop counter as a FLOOR, never as an
    /// exact value or a delta: tests run in parallel and other drain ticks add
    /// to the same static, but nothing ever subtracts. So after a tick that
    /// dropped `n` rows, the static is at least `n` if that tick's ACK block
    /// incremented it -- and a static nothing increments stays 0 for the whole
    /// process, whatever ran beside this test, so deleting an increment site
    /// fails the floor deterministically.
    fn assert_static_floor(static_value: &AtomicU64, n: u64, what: &str) {
        let seen = static_value.load(Ordering::Relaxed);
        assert!(seen >= n, "{what}: process total {seen} < this tick's {n}");
    }

    /// One heartbeat per session, pushed by one drain tick against `base`;
    /// returns the tick and the drain state after it. Helper for the
    /// failure-drop counter tests.
    async fn drain_one_heartbeat_each(base: String, sessions: usize) -> (TickResult, DrainState) {
        let dir = tempfile::tempdir().unwrap();
        let outbox = build_outbox(dir.path());
        let coord = CoordSync::new_for_test(
            outbox.clone(),
            base,
            Duration::from_secs(3600),
            Duration::from_secs(3600),
        );
        let m = Uuid::new_v4();
        for _ in 0..sessions {
            outbox
                .record(m, Uuid::new_v4(), SessionEventKind::Heartbeat, json!({}))
                .unwrap();
        }
        let mut state = DrainState::default();
        let tick = drain_tick(&coord.inner, &mut state).await;
        assert!(
            outbox.pending().unwrap().is_empty(),
            "every failed heartbeat is ACK-dropped"
        );
        (tick, state)
    }

    /// A heartbeat that got no HTTP answer at all is counted as a failure drop
    /// of kind `network` — the `Transport` arm's unreachable case.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_heartbeat_dropped_unreachable_is_counted_network() {
        let _amb = crate::test_env::isolated_ambient();
        let (base, _accepted) = spawn_dropping_coord().await;
        let (tick, _) = drain_one_heartbeat_each(base, 1).await;
        assert!(tick.outage, "precondition: an unreachable coord");
        assert_eq!(tick.heartbeats_dropped_on_failure, 1);
        assert_eq!(
            tick.heartbeats_dropped_on_failure_by_kind,
            BTreeMap::from([("network", 1)])
        );
        assert_eq!(tick.heartbeats_superseded, 0);
    }

    /// A heartbeat answered 403 is ACK-dropped by the `PermanentFailure` arm
    /// and counted as a failure drop of kind `unauthorized`.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_heartbeat_403_is_counted_unauthorized() {
        let _amb = crate::test_env::isolated_ambient();
        let (base, rec) = spawn_fake_coord().await;
        rec.lock().await.patch_forbidden = true;
        let (tick, _) = drain_one_heartbeat_each(base, 2).await;
        assert_eq!(tick.heartbeats_dropped_on_failure, 2);
        assert_eq!(
            tick.heartbeats_dropped_on_failure_by_kind,
            BTreeMap::from([("unauthorized", 2)])
        );
    }

    /// A heartbeat PATCH coord answers 404 (no row for the session served to
    /// this caller) is counted as `not_found`, apart from a malformed row's
    /// `rejected`.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_heartbeat_404_is_counted_not_found() {
        let _amb = crate::test_env::isolated_ambient();
        let (base, rec) = spawn_fake_coord().await;
        rec.lock().await.patch_returns_404 = true;
        let (tick, _) = drain_one_heartbeat_each(base, 1).await;
        assert_eq!(tick.heartbeats_dropped_on_failure, 1);
        assert_eq!(
            tick.heartbeats_dropped_on_failure_by_kind,
            BTreeMap::from([("not_found", 1)])
        );
    }

    /// A heartbeat 429 is not retried (`heartbeat` is not a lifecycle kind), so
    /// it lands in `PermanentFailure` and is counted as `rate_limited`.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_heartbeat_429_is_counted_rate_limited() {
        let _amb = crate::test_env::isolated_ambient();
        let (base, rec) = spawn_fake_coord().await;
        rec.lock().await.next_patch_429 = 1;
        let (tick, state) = drain_one_heartbeat_each(base, 1).await;
        assert_eq!(tick.heartbeats_dropped_on_failure, 1);
        assert_eq!(
            tick.heartbeats_dropped_on_failure_by_kind,
            BTreeMap::from([("rate_limited", 1)])
        );
        assert!(state.retry.is_empty(), "a heartbeat 429 is never retried");
        assert_eq!(rec.lock().await.next_patch_429, 0, "the 429 was served");
    }

    /// Only HEARTBEAT failure drops are counted: a `state_change` coord refuses
    /// with a 4xx is ACK-dropped by the same arm and moves no heartbeat counter.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_non_heartbeat_4xx_drop_is_not_a_heartbeat_drop() {
        let _amb = crate::test_env::isolated_ambient();
        let dir = tempfile::tempdir().unwrap();
        let outbox = build_outbox(dir.path());
        let (base, rec) = spawn_fake_coord().await;
        rec.lock().await.patch_status = Some(422);
        let coord = CoordSync::new_for_test(
            outbox.clone(),
            base,
            Duration::from_secs(3600),
            Duration::from_secs(3600),
        );
        outbox
            .record(
                Uuid::new_v4(),
                Uuid::new_v4(),
                SessionEventKind::StateChange,
                json!({ "state": "active" }),
            )
            .unwrap();
        let mut state = DrainState::default();
        let tick = drain_tick(&coord.inner, &mut state).await;
        assert!(
            outbox.pending().unwrap().is_empty(),
            "precondition: the 422 row was ACK-dropped"
        );
        assert_eq!(tick.heartbeats_dropped_on_failure, 0);
        assert!(tick.heartbeats_dropped_on_failure_by_kind.is_empty());
    }

    /// The `(seq, kind)` of every pending row of `session`, in seq order.
    fn pending_of(outbox: &OutboxWriter, session: Uuid) -> Vec<(i64, String)> {
        outbox
            .pending()
            .unwrap()
            .into_iter()
            .filter(|r| r.session_id == session)
            .map(|r| (r.seq, r.event_kind))
            .collect()
    }

    /// Supersession: a run of consecutive pending heartbeats collapses to its
    /// NEWEST row. Proven on the outbox itself: with the session sitting out its
    /// own backoff (so nothing is sent), the tick ACK-drops the older rows and
    /// the one left pending is the highest seq. The next tick sends exactly it.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_run_of_pending_heartbeats_collapses_to_its_newest() {
        let _amb = crate::test_env::isolated_ambient();
        let dir = tempfile::tempdir().unwrap();
        let outbox = build_outbox(dir.path());
        let (base, rec) = spawn_fake_coord().await;
        let coord = CoordSync::new_for_test(
            outbox.clone(),
            base,
            Duration::from_secs(3600),
            Duration::from_secs(3600),
        );
        let m = Uuid::new_v4();
        let s = Uuid::new_v4();
        // The backlog an outage leaves: a run of heartbeats.
        let seqs: Vec<i64> = (0..6)
            .map(|_| {
                outbox
                    .record(m, s, SessionEventKind::Heartbeat, json!({}))
                    .unwrap()
                    .seq
            })
            .collect();
        let newest = *seqs.iter().max().unwrap();

        let mut state = DrainState::default();
        state.retry.insert(
            s,
            SessionRetry {
                failures: 1,
                serving_failures: 0,
                next_attempt_at: Instant::now() + Duration::from_secs(3600),
                failed_at_ack_tick: 0,
                unconfirmed_finish: None,
            },
        );
        let tick = drain_tick(&coord.inner, &mut state).await;
        assert_eq!(
            pending_of(&outbox, s),
            vec![(newest, "heartbeat".to_string())],
            "only the NEWEST heartbeat of the run survives"
        );
        assert!(rec.lock().await.patches.is_empty(), "nothing was sent");
        assert_eq!(
            tick.heartbeats_superseded, 5,
            "the five superseded rows are counted once their ACK landed"
        );
        assert_eq!(
            tick.heartbeats_dropped_on_failure, 0,
            "nothing was pushed, so nothing failed"
        );

        state.retry.get_mut(&s).unwrap().next_attempt_at = Instant::now();
        drain_tick(&coord.inner, &mut state).await;
        assert_eq!(
            rec.lock()
                .await
                .patches
                .iter()
                .filter(|(id, _)| *id == s)
                .count(),
            1
        );
        assert!(outbox.pending().unwrap().is_empty());
    }

    /// A heartbeat is never superseded ACROSS a non-heartbeat row: in
    /// hb, hb, state_change, hb, hb the heartbeat before the `state_change` is
    /// still sent even though that `state_change` then fails and blocks the
    /// chain — liveness is not lost exactly when the session is stuck. Only
    /// each run collapses (to its newest), and the order is kept.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_heartbeat_is_never_superseded_across_a_state_change() {
        let _amb = crate::test_env::isolated_ambient();
        let dir = tempfile::tempdir().unwrap();
        let outbox = build_outbox(dir.path());
        let (base, rec) = spawn_fake_coord().await;
        let coord = CoordSync::new_for_test(
            outbox.clone(),
            base,
            Duration::from_secs(3600),
            Duration::from_secs(3600),
        );
        let m = Uuid::new_v4();
        let t = Uuid::new_v4();
        rec.lock().await.poison_state_patch_ids.push(t);
        let hb = |outbox: &OutboxWriter| {
            outbox
                .record(m, t, SessionEventKind::Heartbeat, json!({}))
                .unwrap()
                .seq
        };
        hb(&outbox);
        hb(&outbox);
        let change = outbox
            .record(
                m,
                t,
                SessionEventKind::StateChange,
                json!({ "state": "pending_resolution" }),
            )
            .unwrap()
            .seq;
        hb(&outbox);
        let last = hb(&outbox);

        let mut state = DrainState::default();
        drain_tick(&coord.inner, &mut state).await;
        {
            let g = rec.lock().await;
            let sent: Vec<&JsonValue> = g
                .patches
                .iter()
                .filter(|(id, _)| *id == t)
                .map(|(_, b)| b)
                .collect();
            assert_eq!(
                sent,
                vec![&json!({ "heartbeat": true })],
                "the heartbeat before the failing state_change still reached coord"
            );
        }
        assert_eq!(
            pending_of(&outbox, t),
            vec![
                (change, "state_change".to_string()),
                (last, "heartbeat".to_string()),
            ],
            "the blocked state_change heads the chain, the trailing run collapsed \
             to its newest"
        );

        // The state_change recovers: it and the newest heartbeat go out, in order.
        rec.lock().await.poison_state_patch_ids.clear();
        state.retry.get_mut(&t).unwrap().next_attempt_at = Instant::now();
        drain_tick(&coord.inner, &mut state).await;
        let g = rec.lock().await;
        let sent: Vec<&JsonValue> = g
            .patches
            .iter()
            .filter(|(id, _)| *id == t)
            .map(|(_, b)| b)
            .collect();
        assert_eq!(sent.len(), 3);
        assert_eq!(sent[1]["state"], "pending_resolution");
        assert_eq!(sent[2], &json!({ "heartbeat": true }));
        drop(g);
        assert!(outbox.pending().unwrap().is_empty());
    }

    /// Drive `failing`'s rows of `kind` through a gateway 502 while coord keeps
    /// taking another session's rows, for one more round than the quarantine
    /// threshold. Returns the drain state afterwards.
    async fn drive_502s_while_coord_serves_others(
        coord: &CoordSync,
        outbox: &OutboxWriter,
        machine: Uuid,
        failing: Uuid,
        kind: SessionEventKind,
        payload: JsonValue,
    ) -> DrainState {
        let mut state = DrainState::default();
        let other = Uuid::new_v4();
        record_started(outbox, machine, other);
        drain_tick(&coord.inner, &mut state).await;
        assert!(state.last_ack.is_some(), "coord is serving");
        for _ in 0..QUARANTINE_AFTER_SERVING_FAILURES + 2 {
            outbox
                .record(machine, failing, kind, payload.clone())
                .unwrap();
            outbox
                .record(machine, other, SessionEventKind::Heartbeat, json!({}))
                .unwrap();
            if let Some(r) = state.retry.get_mut(&failing) {
                r.next_attempt_at = Instant::now();
            }
            drain_tick(&coord.inner, &mut state).await;
        }
        state
    }

    /// Phase 2: a session whose heartbeat head answers 502 again and again
    /// while coord ACKs another session's rows is NOT quarantined, and its
    /// next `state_change` / `closed` still reach coord.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_heartbeat_502_storm_never_quarantines_its_session() {
        let _amb = crate::test_env::isolated_ambient();
        let dir = tempfile::tempdir().unwrap();
        let outbox = build_outbox(dir.path());
        let (base, rec) = spawn_fake_coord().await;
        let coord = CoordSync::new_for_test(
            outbox.clone(),
            base,
            Duration::from_secs(3600),
            Duration::from_secs(3600),
        );
        let machine = Uuid::new_v4();
        let failing = Uuid::new_v4();
        rec.lock().await.poison_patch_ids.push(failing);

        let mut state = drive_502s_while_coord_serves_others(
            &coord,
            &outbox,
            machine,
            failing,
            SessionEventKind::Heartbeat,
            json!({}),
        )
        .await;
        assert!(
            !state.quarantined.contains(&failing),
            "failing heartbeats quarantined their session"
        );
        assert!(
            !state.retry.contains_key(&failing),
            "a failing heartbeat must not put its session on a serving-failure count"
        );
        assert!(
            !outbox
                .pending()
                .unwrap()
                .iter()
                .any(|r| r.session_id == failing),
            "the failed heartbeats are dropped, not left to head-of-line-block"
        );

        // The gateway recovers: the session's lifecycle rows still reach coord.
        rec.lock().await.poison_patch_ids.clear();
        outbox
            .record(
                machine,
                failing,
                SessionEventKind::StateChange,
                json!({ "state": "pending_resolution" }),
            )
            .unwrap();
        outbox
            .record(machine, failing, SessionEventKind::Closed, json!({}))
            .unwrap();
        drain_tick(&coord.inner, &mut state).await;
        let g = rec.lock().await;
        let bodies: Vec<&JsonValue> = g
            .patches
            .iter()
            .filter(|(id, _)| *id == failing)
            .map(|(_, b)| b)
            .collect();
        assert!(
            bodies.iter().any(|b| b["state"] == "pending_resolution"),
            "the state_change reached coord: {bodies:?}"
        );
        assert!(
            bodies.iter().any(|b| b["state"] == "closed"),
            "the close reached coord: {bodies:?}"
        );
    }

    /// Phase 2's other half: a NON-heartbeat head row under the same sequence
    /// still quarantines — the poisoned-row guard is intact.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_non_heartbeat_head_under_a_502_storm_still_quarantines() {
        let _amb = crate::test_env::isolated_ambient();
        let dir = tempfile::tempdir().unwrap();
        let outbox = build_outbox(dir.path());
        let (base, rec) = spawn_fake_coord().await;
        let coord = CoordSync::new_for_test(
            outbox.clone(),
            base,
            Duration::from_secs(3600),
            Duration::from_secs(3600),
        );
        let machine = Uuid::new_v4();
        let failing = Uuid::new_v4();
        rec.lock().await.poison_patch_ids.push(failing);

        let state = drive_502s_while_coord_serves_others(
            &coord,
            &outbox,
            machine,
            failing,
            SessionEventKind::StateChange,
            json!({ "state": "active" }),
        )
        .await;
        assert!(
            state.quarantined.contains(&failing),
            "a state_change head coord keeps refusing must still quarantine"
        );
    }

    /// Quarantine a session on its `state_change` row (every state PATCH 502s
    /// while coord serves another session). Returns the drain state.
    async fn quarantined_on_state_change(
        coord: &CoordSync,
        outbox: &OutboxWriter,
        rec: &Arc<TokMutex<CoordRecorder>>,
        machine: Uuid,
        failing: Uuid,
    ) -> DrainState {
        rec.lock().await.poison_state_patch_ids.push(failing);
        let state = drive_502s_while_coord_serves_others(
            coord,
            outbox,
            machine,
            failing,
            SessionEventKind::StateChange,
            json!({ "state": "active" }),
        )
        .await;
        assert!(
            state.quarantined.contains(&failing),
            "precondition: quarantined"
        );
        state
    }

    fn make_due(state: &mut DrainState, session: Uuid) {
        if let Some(r) = state.retry.get_mut(&session) {
            r.next_attempt_at = Instant::now();
        }
    }

    /// A session quarantined by its `state_change` row still delivers its
    /// heartbeats: the newest pending one goes out at the FRONT of the
    /// session's chain (ahead of the stuck row — a heartbeat PATCH carries no
    /// state), the older ones are superseded, and the lifecycle rows stay in
    /// the outbox rather than going to the sidecar.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_quarantined_session_still_delivers_its_newest_heartbeat() {
        let _amb = crate::test_env::isolated_ambient();
        let dir = tempfile::tempdir().unwrap();
        let outbox = build_outbox(dir.path());
        let (base, rec) = spawn_fake_coord().await;
        let coord = CoordSync::new_for_test(
            outbox.clone(),
            base,
            Duration::from_secs(3600),
            Duration::from_secs(3600),
        );
        let machine = Uuid::new_v4();
        let failing = Uuid::new_v4();
        let mut state = quarantined_on_state_change(&coord, &outbox, &rec, machine, failing).await;
        // One more attempt at the stuck row pins its retry at MAX_BACKOFF; the
        // heartbeat below must go out INSIDE that window.
        drain_tick(&coord.inner, &mut state).await;
        assert!(
            state.retry.get(&failing).expect("retrying").next_attempt_at
                > Instant::now() + MAX_BACKOFF - Duration::from_secs(5),
            "precondition: the lifecycle retry is pinned"
        );
        let patches_before = rec
            .lock()
            .await
            .patches
            .iter()
            .filter(|(id, _)| *id == failing)
            .count();

        let hb = |outbox: &OutboxWriter| {
            outbox
                .record(machine, failing, SessionEventKind::Heartbeat, json!({}))
                .unwrap()
        };
        hb(&outbox);
        outbox
            .record(
                machine,
                failing,
                SessionEventKind::StateChange,
                json!({ "state": "pending_resolution" }),
            )
            .unwrap();
        hb(&outbox);
        hb(&outbox);

        let tick = drain_tick(&coord.inner, &mut state).await;

        let g = rec.lock().await;
        let sent: Vec<&JsonValue> = g
            .patches
            .iter()
            .filter(|(id, _)| *id == failing)
            .skip(patches_before)
            .map(|(_, b)| b)
            .collect();
        assert_eq!(
            sent,
            vec![&json!({ "heartbeat": true })],
            "exactly the newest heartbeat reached coord"
        );
        drop(g);
        let pending = pending_of(&outbox, failing);
        assert!(
            pending.iter().all(|(_, k)| k == "state_change"),
            "only the stuck lifecycle rows remain: {pending:?}"
        );
        assert!(
            pending.len() > 1,
            "the lifecycle rows were held, not sidecarred"
        );
        assert_eq!(
            tick.heartbeats_superseded, 2,
            "the two older heartbeats are counted as superseded"
        );
        assert_eq!(tick.heartbeats_dropped_on_failure, 0);
        assert!(
            !quarantine_path(&outbox).exists(),
            "no lifecycle row went to the sidecar"
        );
        assert!(
            state.quarantined.contains(&failing),
            "a delivered heartbeat does not lift the quarantine"
        );
    }

    /// D3: a quarantined session's `finished` row stays in the outbox and is
    /// retried once a minute, then delivered when coord takes it; its
    /// non-lifecycle rows still go to the sidecar.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_quarantined_sessions_finished_row_is_held_not_sidecarred() {
        let _amb = crate::test_env::isolated_ambient();
        let dir = tempfile::tempdir().unwrap();
        let outbox = build_outbox(dir.path());
        let (base, rec) = spawn_fake_coord().await;
        let coord = CoordSync::new_for_test(
            outbox.clone(),
            base,
            Duration::from_secs(3600),
            Duration::from_secs(3600),
        );
        let machine = Uuid::new_v4();
        let failing = Uuid::new_v4();
        let mut state = quarantined_on_state_change(&coord, &outbox, &rec, machine, failing).await;

        outbox
            .record(
                machine,
                failing,
                SessionEventKind::Finished,
                json!({ "claude_session_id": "csid", "finished_at": 1 }),
            )
            .unwrap();
        outbox
            .record(machine, failing, SessionEventKind::Progress, json!({}))
            .unwrap();
        make_due(&mut state, failing);
        drain_tick(&coord.inner, &mut state).await;

        let pending = pending_of(&outbox, failing);
        assert!(
            pending.iter().any(|(_, k)| k == "finished"),
            "the finished row is still in the outbox: {pending:?}"
        );
        assert!(
            pending.iter().all(|(_, k)| k != "progress"),
            "the non-lifecycle row left the outbox for the sidecar: {pending:?}"
        );
        let sidecar = std::fs::read_to_string(quarantine_path(&outbox)).unwrap();
        assert!(
            sidecar.contains("progress"),
            "the progress row is sidecarred"
        );
        assert!(
            !sidecar.contains("finished") && !sidecar.contains("state_change"),
            "no lifecycle row is in the sidecar: {sidecar}"
        );
        let wait = state
            .retry
            .get(&failing)
            .expect("still retrying")
            .next_attempt_at;
        assert!(
            wait > Instant::now() + MAX_BACKOFF - Duration::from_secs(5),
            "a quarantined session's lifecycle retry is pinned at MAX_BACKOFF"
        );

        // Coord takes the row again: the whole held chain, `finished` included.
        rec.lock().await.poison_state_patch_ids.clear();
        make_due(&mut state, failing);
        drain_tick(&coord.inner, &mut state).await;
        assert!(
            pending_of(&outbox, failing).is_empty(),
            "the held rows were delivered once coord took them"
        );
        assert!(
            rec.lock()
                .await
                .patches
                .iter()
                .any(|(id, b)| *id == failing && b.to_string().contains("finished")),
            "the finish reached coord"
        );
    }

    /// A quarantined session whose `started` row coord keeps refusing has no
    /// coord row. Its heartbeats stay in seq order BEHIND the `started` — never
    /// PATCHed into a 404, and not dropped: both go out, in order, once coord
    /// takes the `started`.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_quarantined_start_keeps_its_heartbeats_behind_it() {
        let _amb = crate::test_env::isolated_ambient();
        let dir = tempfile::tempdir().unwrap();
        let outbox = build_outbox(dir.path());
        let (base, rec) = spawn_fake_coord().await;
        let coord = CoordSync::new_for_test(
            outbox.clone(),
            base,
            Duration::from_secs(3600),
            Duration::from_secs(3600),
        );
        let machine = Uuid::new_v4();
        let stuck = Uuid::new_v4();
        rec.lock().await.poison_post_ids.push(stuck);

        let mut state = DrainState::default();
        let other = Uuid::new_v4();
        record_started(&outbox, machine, other);
        drain_tick(&coord.inner, &mut state).await;
        record_started(&outbox, machine, stuck);
        for _ in 0..QUARANTINE_AFTER_SERVING_FAILURES + 2 {
            outbox
                .record(machine, other, SessionEventKind::Heartbeat, json!({}))
                .unwrap();
            make_due(&mut state, stuck);
            drain_tick(&coord.inner, &mut state).await;
        }
        assert!(
            state.quarantined.contains(&stuck),
            "precondition: quarantined"
        );

        outbox
            .record(machine, stuck, SessionEventKind::Heartbeat, json!({}))
            .unwrap();
        make_due(&mut state, stuck);
        drain_tick(&coord.inner, &mut state).await;
        assert!(
            rec.lock().await.patches.iter().all(|(id, _)| *id != stuck),
            "no heartbeat PATCH for a session coord never created"
        );
        let pending = pending_of(&outbox, stuck);
        assert_eq!(
            pending.iter().map(|(_, k)| k.as_str()).collect::<Vec<_>>(),
            vec!["started", "heartbeat"],
            "the started row and its heartbeat are both held, in order"
        );
        assert!(
            !quarantine_path(&outbox).exists(),
            "the started row is not sidecarred"
        );

        rec.lock().await.poison_post_ids.clear();
        make_due(&mut state, stuck);
        drain_tick(&coord.inner, &mut state).await;
        assert!(pending_of(&outbox, stuck).is_empty());
        assert!(
            rec.lock().await.patches.iter().any(|(id, _)| *id == stuck),
            "the heartbeat followed the started row"
        );
    }

    /// At the cap the sidecar rotates to `.1` and the new row is written, not
    /// dropped; a second rotation replaces the `.1` generation.
    #[test]
    fn the_quarantine_sidecar_rotates_at_its_cap_instead_of_dropping() {
        let dir = tempfile::tempdir().unwrap();
        let outbox = build_outbox(dir.path());
        let machine = Uuid::new_v4();
        let coord = CoordSync::new_for_test(
            outbox.clone(),
            "http://127.0.0.1:1".to_string(),
            Duration::from_secs(3600),
            Duration::from_secs(3600),
        );
        let mut state = DrainState::default();
        let sidecar = quarantine_path(&outbox);
        let rotated = quarantine_rotated_path(&sidecar);
        assert!(rotated.to_string_lossy().ends_with(".quarantine.1.jsonl"));
        let before = QUARANTINE_ROTATIONS.load(Ordering::Relaxed);

        let row = || {
            let s = Uuid::new_v4();
            let r = outbox
                .record(machine, s, SessionEventKind::Progress, json!({}))
                .unwrap();
            (s, r)
        };
        // Fill the sidecar to its cap, then quarantine a row.
        std::fs::File::create(&sidecar)
            .unwrap()
            .set_len(QUARANTINE_MAX_BYTES)
            .unwrap();
        let (s1, r1) = row();
        let done = quarantine_rows(&coord.inner, &mut state, vec![r1]);
        assert_eq!(done.len(), 1, "the row was written, so it may be ACKed");
        assert_eq!(
            std::fs::metadata(&rotated).unwrap().len(),
            QUARANTINE_MAX_BYTES,
            "the full sidecar became the .1 generation"
        );
        assert!(std::fs::read_to_string(&sidecar)
            .unwrap()
            .contains(&s1.to_string()));

        // A second rotation replaces `.1`, and leaves only one generation.
        std::fs::OpenOptions::new()
            .write(true)
            .open(&sidecar)
            .unwrap()
            .set_len(QUARANTINE_MAX_BYTES)
            .unwrap();
        let (s2, r2) = row();
        quarantine_rows(&coord.inner, &mut state, vec![r2]);
        assert!(
            std::fs::read(&rotated)
                .unwrap()
                .windows(36)
                .any(|w| w == s1.to_string().as_bytes()),
            ".1 now holds the first generation's row"
        );
        assert!(std::fs::read_to_string(&sidecar)
            .unwrap()
            .contains(&s2.to_string()));
        let generations = std::fs::read_dir(dir.path())
            .unwrap()
            .filter(|e| {
                e.as_ref()
                    .unwrap()
                    .file_name()
                    .to_string_lossy()
                    .contains(".quarantine")
            })
            .count();
        assert_eq!(generations, 2, "the live sidecar and one .1 generation");
        assert!(QUARANTINE_ROTATIONS.load(Ordering::Relaxed) >= before + 2);
    }

    /// Record a `started` row for `session` straight into the outbox.
    fn record_started(outbox: &OutboxWriter, machine: Uuid, session: Uuid) -> OutboxRecord {
        outbox
            .record(
                machine,
                session,
                SessionEventKind::Started,
                json!({
                    "id": session,
                    "kind": "terminal_shell",
                    "intent": { "purpose": "poison test", "tenant_id": Uuid::nil() },
                }),
            )
            .unwrap()
    }

    /// Item 2 of the 2026-09-23 remediation: a session whose `started` row coord
    /// keeps answering 5xx must not block another session's POST — and, while
    /// coord keeps serving the others, is quarantined to the sidecar.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_stuck_session_does_not_block_another_sessions_post() {
        let _amb = crate::test_env::isolated_ambient();
        let dir = tempfile::tempdir().unwrap();
        let outbox = build_outbox(dir.path());
        let (base, rec) = spawn_fake_coord().await;
        let machine = Uuid::new_v4();
        let stuck = Uuid::new_v4();
        rec.lock().await.poison_post_ids.push(stuck);
        let coord = CoordSync::new_for_test(
            outbox.clone(),
            base,
            Duration::from_secs(3600),
            Duration::from_secs(3600),
        );
        let mut state = DrainState::default();

        // Coord is serving: an unrelated session's row goes through first.
        let other = Uuid::new_v4();
        record_started(&outbox, machine, other);
        drain_tick(&coord.inner, &mut state).await;
        assert!(state.last_ack.is_some());

        // The stuck row fails and its session goes on backoff.
        record_started(&outbox, machine, stuck);
        drain_tick(&coord.inner, &mut state).await;
        assert!(state.retry.contains_key(&stuck));

        // Coord keeps taking OTHER rows while the stuck one sits out its
        // backoff.
        outbox
            .record(machine, other, SessionEventKind::Heartbeat, json!({}))
            .unwrap();
        drain_tick(&coord.inner, &mut state).await;

        // A healthy session appears, with a tail behind its `started`. The
        // stuck one is due again, so both chains run in the same tick — and
        // the stuck one's retry must not abort the healthy chain.
        let healthy = Uuid::new_v4();
        record_started(&outbox, machine, healthy);
        // A two-row tail. Not two heartbeats: the drain sends only the newest
        // of a session's pending heartbeats.
        outbox
            .record(
                machine,
                healthy,
                SessionEventKind::StateChange,
                json!({ "state": "active" }),
            )
            .unwrap();
        outbox
            .record(machine, healthy, SessionEventKind::Heartbeat, json!({}))
            .unwrap();
        state.retry.get_mut(&stuck).unwrap().next_attempt_at = Instant::now();
        drain_tick(&coord.inner, &mut state).await;

        let g = rec.lock().await;
        assert!(
            g.posts
                .iter()
                .any(|b| b["id"].as_str() == Some(&healthy.to_string())),
            "the healthy session's POST /sessions must go out despite the stuck one"
        );
        assert_eq!(
            g.patches.iter().filter(|(id, _)| *id == healthy).count(),
            2,
            "and its whole tail with it — the stuck session must not abort the batch"
        );
        drop(g);
        let pending = outbox.pending().unwrap();
        assert!(pending.iter().all(|r| r.session_id == stuck));
        assert_eq!(pending.len(), 1, "only the stuck row stays queued");

        // Keep coord serving others while the stuck row keeps failing: it is
        // quarantined, moved to the sidecar, and leaves the outbox.
        for _ in 0..QUARANTINE_AFTER_SERVING_FAILURES + 1 {
            outbox
                .record(machine, other, SessionEventKind::Heartbeat, json!({}))
                .unwrap();
            if let Some(r) = state.retry.get_mut(&stuck) {
                r.next_attempt_at = Instant::now();
            }
            drain_tick(&coord.inner, &mut state).await;
        }
        assert!(
            state.quarantined.contains(&stuck),
            "the stuck session is quarantined"
        );
        // Phase 3 (D3): a quarantined session's `started` is a lifecycle row,
        // so it is HELD for a once-a-minute retry — never sidecarred — and it
        // no longer blocks anyone else's queue.
        drain_tick(&coord.inner, &mut state).await;
        let pending = outbox.pending().unwrap();
        assert_eq!(pending.len(), 1, "the stuck started row is held");
        assert!(pending.iter().all(|r| r.session_id == stuck));
        assert!(
            !quarantine_path(&outbox).exists(),
            "a lifecycle row never goes to the sidecar"
        );
    }

    /// Failures while NOTHING reaches coord are an outage: they back off but
    /// never count toward quarantine, so an outage cannot quarantine the fleet.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_outage_never_quarantines_a_session() {
        let _amb = crate::test_env::isolated_ambient();
        let dir = tempfile::tempdir().unwrap();
        let outbox = build_outbox(dir.path());
        let (base, rec) = spawn_fake_coord().await;
        let stuck = Uuid::new_v4();
        rec.lock().await.poison_post_ids.push(stuck);
        let coord = CoordSync::new_for_test(
            outbox.clone(),
            base,
            Duration::from_secs(3600),
            Duration::from_secs(3600),
        );
        record_started(&outbox, Uuid::new_v4(), stuck);
        let mut state = DrainState::default();
        for _ in 0..QUARANTINE_AFTER_SERVING_FAILURES + 2 {
            if let Some(r) = state.retry.get_mut(&stuck) {
                r.next_attempt_at = Instant::now();
            }
            drain_tick(&coord.inner, &mut state).await;
        }
        assert!(state.quarantined.is_empty());
        assert_eq!(state.retry[&stuck].serving_failures, 0);
        assert_eq!(
            outbox.pending().unwrap().len(),
            1,
            "the row is kept for later"
        );
    }

    /// Review finding 2: coord took rows, THEN went down — with a best-effort
    /// row in the queue whose spent budget ACK-drops it locally. That drop is
    /// not coord taking anything, so the failing session is never quarantined.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_outage_after_healthy_acks_never_quarantines_even_with_best_effort_drops() {
        let _amb = crate::test_env::isolated_ambient();
        let dir = tempfile::tempdir().unwrap();
        let outbox = build_outbox(dir.path());
        let (base, rec) = spawn_fake_coord().await;
        let coord = CoordSync::new_for_test(
            outbox.clone(),
            base,
            Duration::from_secs(3600),
            Duration::from_secs(3600),
        );
        let machine = Uuid::new_v4();
        let mut state = DrainState::default();
        record_started(&outbox, machine, Uuid::new_v4());
        drain_tick(&coord.inner, &mut state).await;
        assert!(state.last_ack.is_some(), "coord took the healthy row");

        rec.lock().await.fail_all = true;
        let failing = Uuid::new_v4();
        outbox
            .record(
                machine,
                failing,
                SessionEventKind::StateChange,
                json!({ "state": "active" }),
            )
            .unwrap();
        outbox
            .record(
                machine,
                Uuid::new_v4(),
                SessionEventKind::FindingPosted,
                json!({ "topic": "t", "summary": "s" }),
            )
            .unwrap();
        for _ in 0..QUARANTINE_AFTER_SERVING_FAILURES + 4 {
            if let Some(r) = state.retry.get_mut(&failing) {
                r.next_attempt_at = Instant::now();
            }
            drain_tick(&coord.inner, &mut state).await;
        }
        assert!(
            state.quarantined.is_empty(),
            "an outage quarantined a session"
        );
        assert!(
            state.retry[&failing].serving_failures <= 1,
            "only a failure with a coord-taken row around it may count"
        );
        assert!(
            outbox
                .pending()
                .unwrap()
                .iter()
                .any(|r| r.session_id == failing),
            "the failing row is kept for when coord is back"
        );
    }

    #[test]
    fn push_failures_are_typed_by_their_leading_status() {
        assert_eq!(
            classify_push_failure("500 Internal Server Error: {}", false),
            ("server_error", Some(500))
        );
        assert_eq!(
            classify_push_failure("429 Too Many Requests: x", false),
            ("rate_limited", Some(429))
        );
        assert_eq!(
            classify_push_failure(
                "401 Unauthorized: {\"error\":\"operator context missing; SSO required\"}",
                true
            ),
            ("unauthorized", Some(401))
        );
        assert_eq!(
            classify_push_failure("422 Unprocessable Entity: bad", true),
            ("rejected", Some(422))
        );
        assert_eq!(
            classify_push_failure("404 Not Found: {\"error\":\"session not found\"}", true),
            ("not_found", Some(404))
        );
        assert_eq!(
            classify_push_failure("error sending request for url (https://x/sessions)", false),
            ("network", None)
        );
    }

    /// A refused connect is tagged `[connect]` and carries its OS cause, not
    /// only reqwest's generic head.
    #[tokio::test]
    async fn a_transport_error_is_tagged_and_carries_its_source_chain() {
        // Bind then drop: the port is closed, so the connect is refused.
        let port = {
            let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            l.local_addr().unwrap().port()
        };
        let err = reqwest::Client::new()
            .get(format!("http://127.0.0.1:{port}/sessions"))
            .send()
            .await
            .expect_err("nothing listens there");
        let msg = transport_error(&err);
        assert!(msg.starts_with("[connect] "), "{msg}");
        assert!(
            msg.matches(": ").count() >= 1,
            "the source chain is rendered: {msg}"
        );
        assert_eq!(classify_push_failure(&msg, false), ("network", None));
        assert_eq!(
            classify_push_failure("[timeout] operation timed out", false),
            ("timeout", None)
        );
    }

    /// An OS connect timeout (`io::ErrorKind::TimedOut` in the source chain,
    /// with `reqwest::Error::is_timeout` false) is tagged `[timeout]` — it was
    /// `[connect]` before the one runner classifier — and so types as
    /// `timeout`, not `network`.
    #[test]
    fn an_os_connect_timeout_classifies_as_timeout() {
        #[derive(Debug)]
        struct Wrap(&'static str, std::io::Error);
        impl std::fmt::Display for Wrap {
            fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str(self.0)
            }
        }
        impl std::error::Error for Wrap {
            fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
                Some(&self.1)
            }
        }
        let err = Wrap(
            "client error (Connect)",
            std::io::Error::new(std::io::ErrorKind::TimedOut, "connection timed out"),
        );
        let kind = qontinui_runner_lib::outbound_net::chain_kind(&err)
            .expect("an io TimedOut in the chain is named");
        let msg = tagged_transport_error(kind, &err);
        assert!(msg.starts_with("[timeout] "), "{msg}");
        assert!(
            msg.contains("connection timed out"),
            "chain rendered: {msg}"
        );
        assert_eq!(classify_push_failure(&msg, false), ("timeout", None));
    }

    #[test]
    fn session_outbox_health_is_unknown_until_observed_and_camel_cased() {
        // The whole `/health` `sessionOutbox` key set, spelled out. Both
        // renders are compared against it EXACTLY: indexing an absent key
        // yields `Null`, so an `is_null()` check on a key the render no longer
        // emits passes forever. A renamed, added or deleted key must red here.
        const KEYS: [&str; 17] = [
            "pending",
            "oldestUnackedAt",
            "lastAckAt",
            "lastFailure",
            "retryingSessions",
            "quarantinedSessions",
            "heartbeatsSuperseded",
            "heartbeatsDroppedOnFailure",
            "heartbeatsDroppedOnFailureByKind",
            "quarantineRotations",
            "finishedUnconfirmed",
            "usageTotalsDropped4xx",
            "dispatchReportsPending",
            "oldestDispatchReportAt",
            "oldestUnattemptedAt",
            "tickBudgetStops",
            "observedAt",
        ];
        let expected_keys: std::collections::BTreeSet<String> =
            KEYS.iter().map(|k| k.to_string()).collect();
        let rendered_keys = |v: &JsonValue| -> std::collections::BTreeSet<String> {
            v.as_object()
                .expect("sessionOutbox renders as an object")
                .keys()
                .cloned()
                .collect()
        };

        let unobserved = render_session_outbox_health(&SessionOutboxHealth::default());
        assert_eq!(
            rendered_keys(&unobserved),
            expected_keys,
            "the unobserved sessionOutbox key set"
        );
        for key in KEYS.into_iter().filter(|k| *k != "usageTotalsDropped4xx") {
            // The counters are gated on `observed_at` (UNKNOWN, not zero,
            // before the first tick); the timestamps and `lastFailure` are
            // `None` in a default snapshot. Either way the render is null.
            assert!(
                unobserved[key].is_null(),
                "sessionOutbox.{key} renders null in a never-observed snapshot"
            );
        }

        // Every field carries a DISTINCT value, so a render that cross-wires
        // two fields (one counter rendered from another's source) reds.
        let observed_at = Utc::now();
        let oldest_unacked_at = observed_at - chrono::Duration::seconds(30);
        let last_ack_at = observed_at - chrono::Duration::seconds(20);
        let failed_at = observed_at - chrono::Duration::seconds(10);
        let oldest_dispatch_report_at = observed_at - chrono::Duration::seconds(25);
        let oldest_unattempted_at = observed_at - chrono::Duration::seconds(15);
        let observed = render_session_outbox_health(&SessionOutboxHealth {
            observed_at: Some(observed_at),
            pending: 3,
            oldest_unacked_at: Some(oldest_unacked_at),
            last_ack_at: Some(last_ack_at),
            last_failure: Some(OutboxFailure {
                kind: "server_error",
                status: Some(503),
                at: failed_at,
            }),
            retrying_sessions: 4,
            quarantined_sessions: 5,
            heartbeats_superseded: 2,
            heartbeats_dropped_on_failure: 6,
            heartbeats_dropped_on_failure_by_kind: BTreeMap::from([
                ("server_error", 4),
                ("not_found", 2),
            ]),
            quarantine_rotations: 7,
            finished_unconfirmed: 8,
            usage_totals_dropped_4xx: 9,
            dispatch_reports_pending: 10,
            oldest_dispatch_report_at: Some(oldest_dispatch_report_at),
            oldest_unattempted_at: Some(oldest_unattempted_at),
            tick_budget_stops: 11,
        });
        assert_eq!(
            rendered_keys(&observed),
            expected_keys,
            "the observed sessionOutbox key set"
        );
        assert_eq!(observed["pending"], 3);
        assert_eq!(observed["oldestUnackedAt"], json!(oldest_unacked_at));
        assert_eq!(observed["lastAckAt"], json!(last_ack_at));
        assert_eq!(observed["retryingSessions"], 4);
        assert_eq!(observed["quarantinedSessions"], 5);
        assert_eq!(observed["heartbeatsSuperseded"], 2);
        assert_eq!(observed["heartbeatsDroppedOnFailure"], 6);
        assert_eq!(
            observed["heartbeatsDroppedOnFailureByKind"],
            json!({ "server_error": 4, "not_found": 2 })
        );
        assert_eq!(observed["quarantineRotations"], 7);
        assert_eq!(observed["finishedUnconfirmed"], 8);
        assert_eq!(observed["dispatchReportsPending"], 10);
        assert_eq!(observed["tickBudgetStops"], 11);
        assert_eq!(
            observed["oldestDispatchReportAt"],
            json!(oldest_dispatch_report_at)
        );
        assert_eq!(
            observed["oldestUnattemptedAt"],
            json!(oldest_unattempted_at)
        );
        assert_eq!(observed["observedAt"], json!(observed_at));
        assert_eq!(
            observed["lastFailure"],
            json!({ "kind": "server_error", "status": 503, "at": failed_at }),
            "lastFailure's whole object, so an added or renamed key reds too"
        );

        // Observed with nothing counted: every counter is 0 and the per-kind
        // map is an empty object, never null; the unset timestamps and
        // `lastFailure` stay null.
        let quiet = render_session_outbox_health(&SessionOutboxHealth {
            observed_at: Some(observed_at),
            ..SessionOutboxHealth::default()
        });
        assert_eq!(rendered_keys(&quiet), expected_keys, "the quiet key set");
        for key in [
            "pending",
            "retryingSessions",
            "quarantinedSessions",
            "heartbeatsSuperseded",
            "heartbeatsDroppedOnFailure",
            "quarantineRotations",
            "finishedUnconfirmed",
            "dispatchReportsPending",
            "tickBudgetStops",
        ] {
            assert_eq!(
                quiet[key], 0,
                "an observed sessionOutbox.{key} is 0, not null"
            );
        }
        assert_eq!(quiet["heartbeatsDroppedOnFailureByKind"], json!({}));
        for key in [
            "oldestUnackedAt",
            "lastAckAt",
            "lastFailure",
            "oldestDispatchReportAt",
            "oldestUnattemptedAt",
        ] {
            assert!(quiet[key].is_null(), "an unset sessionOutbox.{key} is null");
        }
        assert_eq!(quiet["observedAt"], json!(observed_at));
        // A process counter, not a drain observation: 0 is a real zero even
        // before the first tick, and it renders from its own field.
        assert_eq!(observed["usageTotalsDropped4xx"], 9);
        assert_eq!(unobserved["usageTotalsDropped4xx"], 0);
        assert_eq!(quiet["usageTotalsDropped4xx"], 0);
    }

    /// Item 1: a confirmed registration — coord 2xx → the id is returned, the
    /// `started` row is ACKed, and the drain never POSTs it a second time.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn confirmed_registration_returns_the_id_only_after_coord_2xx() {
        let _amb = crate::test_env::isolated_ambient();
        let dir = tempfile::tempdir().unwrap();
        let outbox = build_outbox(dir.path());
        let (base, rec) = spawn_fake_coord().await;
        let coord = CoordSync::new_for_test(
            outbox.clone(),
            base,
            Duration::from_secs(3600),
            Duration::from_secs(3600),
        );
        let registry = build_registry(coord.clone());
        let _drain = coord.start_drain_task();

        let id = registry
            .register_external_confirmed(make_test_intent(), None, None, Duration::from_secs(5))
            .await
            .expect("coord 2xx confirms the registration");
        assert_eq!(
            rec.lock().await.posts.len(),
            1,
            "one POST /sessions, before returning"
        );
        assert!(
            outbox
                .pending()
                .unwrap()
                .iter()
                .all(|r| !(r.session_id == id && r.event_kind == "started")),
            "the confirmed started row is ACKed"
        );
        // Let the drain run a couple of ticks: it must not re-create the row.
        tokio::time::sleep(Duration::from_millis(1500)).await;
        assert_eq!(
            rec.lock().await.posts.len(),
            1,
            "no double-create by the drain"
        );
        assert!(matches!(
            registry.describe_by_id(id).unwrap().state,
            SessionState::Active
        ));
    }

    /// Item 1: coord 5xx → typed failure, the session is closed locally, and the
    /// unconfirmed `started` row is never delivered afterwards.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn unconfirmed_registration_fails_typed_and_is_never_created_later() {
        let _amb = crate::test_env::isolated_ambient();
        let dir = tempfile::tempdir().unwrap();
        let outbox = build_outbox(dir.path());
        let (base, rec) = spawn_fake_coord().await;
        rec.lock().await.next_post_5xx = 1;
        let coord = CoordSync::new_for_test(
            outbox.clone(),
            base,
            Duration::from_secs(3600),
            Duration::from_secs(3600),
        );
        let registry = build_registry(coord.clone());
        let _drain = coord.start_drain_task();

        let err = registry
            .register_external_confirmed(make_test_intent(), None, None, Duration::from_secs(5))
            .await
            .expect_err("a 5xx is not a confirmation");
        assert_eq!(err.kind, "server_error");
        assert_eq!(err.status, Some(500));
        assert!(
            registry.snapshot().is_empty(),
            "the unconfirmed session is removed locally"
        );
        tokio::time::sleep(Duration::from_millis(1500)).await;
        assert!(
            rec.lock().await.posts.is_empty(),
            "the drain must never create a row the caller was told does not exist"
        );
    }

    /// The merytshost shape (2026-09-23, the PRIMARY fix): an UNPINNED device
    /// (no `machine.json` active tenant) holding THREE bindings with default T.
    /// The session must be owned by T — T in the `POST /sessions` body and T's
    /// device-JWT slot as the bearer — instead of an Unresolved scope that on a
    /// multi-bound device goes out unauthenticated and lands under whatever
    /// tenant coord's device row names.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_unpinned_multi_bound_device_registers_under_its_default_binding() {
        let amb = crate::test_env::isolated_ambient();
        amb.write_machine_json("{\"device_id\":\"fixture-device\"}");
        let storage = std::path::PathBuf::from(
            std::env::var("QONTINUI_SECURE_STORAGE_DIR")
                .expect("the ambient fixture pins the secure-storage dir"),
        );
        std::fs::create_dir_all(&storage).unwrap();
        let t = Uuid::now_v7();
        let (b, c) = (Uuid::now_v7(), Uuid::now_v7());
        std::fs::write(
            storage.join("paired_user.json"),
            json!({
                "default_tenant_id": t,
                "bindings": [{ "tenant_id": t }, { "tenant_id": b }, { "tenant_id": c }],
            })
            .to_string(),
        )
        .unwrap();
        assert_eq!(crate::auth::device_binding_count(), 3);
        assert_eq!(
            crate::session::tenant_pin::resolve_tenant_pin(),
            crate::session::tenant_pin::TenantPin::Unpinned,
            "the fixture machine is unpinned"
        );
        // Review finding 3: an UNRESOLVABLE machine must not borrow the
        // default binding — it fails closed with no tenant at all.
        assert_eq!(
            crate::session::tenant_for_new_session(
                crate::session::tenant_pin::TenantPin::Unresolvable
            ),
            None
        );
        let t_jwt = device_jwt_for(&t);
        crate::auth::AuthManager::new()
            .store_tenant_device_jwt(&t, &t_jwt)
            .expect("T's own credential slot");

        let dir = tempfile::tempdir().unwrap();
        let outbox = build_outbox(dir.path());
        let (base, rec) = spawn_fake_coord().await;
        let coord = CoordSync::new_for_test(
            outbox,
            base,
            Duration::from_secs(3600),
            Duration::from_secs(3600),
        );
        let registry = build_registry(coord.clone());
        let id = registry
            .register_external_confirmed(make_test_intent(), None, None, Duration::from_secs(5))
            .await
            .expect("coord 2xx");

        assert_eq!(
            registry.describe_by_id(id).unwrap().intent.tenant_id,
            Some(t)
        );
        assert_eq!(coord.session_tenant(id), TenantScope::Owned(t));
        let g = rec.lock().await;
        assert_eq!(
            g.posts[0]["tenant_id"],
            t.to_string(),
            "T in the create body"
        );
        assert_eq!(
            g.post_auth[0],
            Some(format!("Bearer {t_jwt}")),
            "T's credential on the create, not an unauthenticated push"
        );
    }

    /// Phase 3 coord review: coord scopes a PATCH-into-closed to the caller's
    /// device AND the token's tenant (404 for another tenant's token). So the
    /// `closed` PATCH must present the SESSION's own tenant slot — the same
    /// selection its `state_change` gets — and never the device's default
    /// binding. Fixture: a multi-bound device whose default is T, a session
    /// owned by the NON-default binding B, distinct JWTs in both slots.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn the_close_patch_presents_the_sessions_own_tenant_credential() {
        let amb = crate::test_env::isolated_ambient();
        amb.write_machine_json("{\"device_id\":\"fixture-device\"}");
        let storage = std::path::PathBuf::from(
            std::env::var("QONTINUI_SECURE_STORAGE_DIR")
                .expect("the ambient fixture pins the secure-storage dir"),
        );
        std::fs::create_dir_all(&storage).unwrap();
        let (t, b) = (Uuid::now_v7(), Uuid::now_v7());
        std::fs::write(
            storage.join("paired_user.json"),
            json!({
                "default_tenant_id": t,
                "bindings": [{ "tenant_id": t }, { "tenant_id": b }],
            })
            .to_string(),
        )
        .unwrap();
        let (t_jwt, b_jwt) = (device_jwt_for(&t), device_jwt_for(&b));
        let auth = crate::auth::AuthManager::new();
        auth.store_tenant_device_jwt(&t, &t_jwt).expect("T slot");
        auth.store_tenant_device_jwt(&b, &b_jwt).expect("B slot");

        let dir = tempfile::tempdir().unwrap();
        let outbox = build_outbox(dir.path());
        let (base, rec) = spawn_fake_coord().await;
        let coord = CoordSync::new_for_test(
            outbox.clone(),
            base,
            Duration::from_secs(3600),
            Duration::from_secs(3600),
        );
        let registry = build_registry(coord.clone());
        let mut intent = make_test_intent();
        intent.tenant_id = Some(b);
        let handle = registry.start(intent).unwrap();
        let id = handle.id();
        // A state_change whose payload carries no tenant (the registry arm
        // resolves it), then the registry's own close row — the same shape
        // every production close takes.
        outbox
            .record(
                Uuid::new_v4(),
                id,
                SessionEventKind::StateChange,
                json!({ "id": id, "state": "active" }),
            )
            .unwrap();
        registry.close_by_id(id).unwrap();

        for row in outbox.pending().unwrap().into_iter().filter(|r| {
            r.event_kind == SessionEventKind::StateChange.as_str()
                || r.event_kind == SessionEventKind::Closed.as_str()
        }) {
            let outcome = push_record(&coord.inner, &row).await;
            assert!(
                matches!(outcome, PushOutcome::Acked),
                "{}: {outcome:?}",
                row.event_kind
            );
        }

        let g = rec.lock().await;
        assert_eq!(g.patches.len(), 2, "{:?}", g.patches);
        assert_eq!(
            g.patches[1].1,
            json!({ "state": "closed" }),
            "close is last"
        );
        let want = Some(format!("Bearer {b_jwt}"));
        assert_eq!(
            g.patch_auth[0], want,
            "state_change: the session's own B slot"
        );
        assert_eq!(
            g.patch_auth[1], g.patch_auth[0],
            "the close must use the SAME credential selection as the session's \
             state_change — never the default binding T"
        );
    }

    /// Phase 3 coord review: a 403 on the close (coord's
    /// `close_requires_device_identity` — a non-paired-device token or no
    /// bearer) is a credential mismatch, not a transient. It must be classified
    /// `unauthorized` (so `/health` `sessionOutbox.lastFailure` names it) and
    /// take the `PermanentFailure` arm, which logs at `error!` with the status
    /// and body — never a silent drop.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_403_on_the_close_is_a_loud_permanent_failure() {
        let _amb = crate::test_env::isolated_ambient();
        let dir = tempfile::tempdir().unwrap();
        let outbox = build_outbox(dir.path());
        let (base, rec) = spawn_fake_coord().await;
        rec.lock().await.patch_forbidden = true;
        let coord = CoordSync::new_for_test(
            outbox.clone(),
            base,
            Duration::from_secs(3600),
            Duration::from_secs(3600),
        );
        let s = Uuid::new_v4();
        let row = outbox
            .record(
                Uuid::new_v4(),
                s,
                SessionEventKind::Closed,
                json!({ "id": s }),
            )
            .unwrap();
        match push_record(&coord.inner, &row).await {
            PushOutcome::PermanentFailure(msg) => {
                assert_eq!(
                    classify_push_failure(&msg, true),
                    ("unauthorized", Some(403)),
                    "{msg}"
                );
                assert!(
                    msg.contains("close_requires_device_identity"),
                    "the refusal body reaches the error! line: {msg}"
                );
            }
            other => panic!("a 403 close must be a PermanentFailure, got {other:?}"),
        }
    }

    /// Review finding 1: the caller's future is DROPPED mid-confirmation (a
    /// relay reconnect or shutdown). The spawned confirmation still finishes
    /// its cleanup: the session is removed, the unconfirmed `started` row is
    /// gone from the outbox, the hold is released, and nothing ever POSTs it.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_dropped_caller_still_gets_the_unconfirmed_session_cleaned_up() {
        let _amb = crate::test_env::isolated_ambient();
        let dir = tempfile::tempdir().unwrap();
        let outbox = build_outbox(dir.path());
        let (base, rec) = spawn_fake_coord().await;
        {
            let mut g = rec.lock().await;
            g.next_post_5xx = 1;
            g.post_delay_ms = 400;
        }
        let coord = CoordSync::new_for_test(
            outbox.clone(),
            base,
            Duration::from_secs(3600),
            Duration::from_secs(3600),
        );
        let registry = build_registry(coord.clone());
        let _drain = coord.start_drain_task();

        let dropped = tokio::time::timeout(
            Duration::from_millis(100),
            registry.register_external_confirmed(
                make_test_intent(),
                None,
                None,
                Duration::from_secs(5),
            ),
        )
        .await;
        assert!(dropped.is_err(), "the caller gave up mid-confirmation");

        wait_until(Duration::from_secs(5), || {
            registry.snapshot().is_empty()
                && coord
                    .inner
                    .held
                    .lock()
                    .map(|h| h.is_empty())
                    .unwrap_or(false)
        })
        .await;
        assert!(
            outbox
                .pending()
                .unwrap()
                .iter()
                .all(|r| r.event_kind != "started"),
            "the unconfirmed started row is discarded"
        );
        tokio::time::sleep(Duration::from_millis(1500)).await;
        assert!(
            rec.lock().await.posts.is_empty(),
            "nothing may create the abandoned session later"
        );
    }

    /// Review finding 4: with the drain ticking as hard as it can, confirmed
    /// registrations are never POSTed twice (a second POST would 409 and flip
    /// the session to PendingResolution).
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_busy_drain_never_reposts_a_confirmed_started_row() {
        let _amb = crate::test_env::isolated_ambient();
        let dir = tempfile::tempdir().unwrap();
        let outbox = build_outbox(dir.path());
        let (base, rec) = spawn_fake_coord().await;
        let coord = CoordSync::new_for_test(
            outbox.clone(),
            base,
            Duration::from_secs(3600),
            Duration::from_secs(3600),
        );
        let registry = build_registry(coord.clone());
        let stop = Arc::new(AtomicBool::new(false));
        let spinner = {
            let inner = coord.inner.clone();
            let stop = stop.clone();
            tokio::spawn(async move {
                let mut state = DrainState::default();
                while !stop.load(Ordering::Relaxed) {
                    drain_tick(&inner, &mut state).await;
                    tokio::task::yield_now().await;
                }
            })
        };
        const N: usize = 30;
        let mut ids = Vec::with_capacity(N);
        for _ in 0..N {
            ids.push(
                registry
                    .register_external_confirmed(
                        make_test_intent(),
                        None,
                        None,
                        Duration::from_secs(5),
                    )
                    .await
                    .expect("coord 2xx"),
            );
        }
        tokio::time::sleep(Duration::from_millis(300)).await;
        stop.store(true, Ordering::Relaxed);
        spinner.await.unwrap();

        assert_eq!(
            rec.lock().await.posts.len(),
            N,
            "exactly one POST per session"
        );
        for id in ids {
            assert!(matches!(
                registry.describe_by_id(id).unwrap().state,
                SessionState::Active
            ));
        }
    }

    /// Round-2 finding 2: the heartbeat loop runs FAST during a confirmation
    /// that fails. The session was never in the registry, so no heartbeat row
    /// is ever queued for it — nothing outlives the failure.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_failed_confirmation_leaves_no_heartbeat_rows_behind() {
        let _amb = crate::test_env::isolated_ambient();
        let dir = tempfile::tempdir().unwrap();
        let outbox = build_outbox(dir.path());
        let (base, rec) = spawn_fake_coord().await;
        {
            let mut g = rec.lock().await;
            g.next_post_5xx = 1;
            g.post_delay_ms = 500;
        }
        let coord = CoordSync::new_for_test(
            outbox.clone(),
            base,
            Duration::from_millis(20),
            Duration::from_secs(60),
        );
        let registry = build_registry(coord.clone());
        let _hb = coord.start_heartbeat_task();

        registry
            .register_external_confirmed(make_test_intent(), None, None, Duration::from_secs(5))
            .await
            .expect_err("a 5xx is not a confirmation");
        tokio::time::sleep(Duration::from_millis(200)).await;
        let pending = outbox.pending().unwrap();
        assert!(
            pending.is_empty(),
            "no row may outlive a failed confirmation: {:?}",
            pending.iter().map(|r| &r.event_kind).collect::<Vec<_>>()
        );
        assert!(registry.snapshot().is_empty());
    }

    /// Round-2 finding 3: one session failing on its own row while coord takes
    /// everything else is not an outage — the tick must not report one (which
    /// would push the whole loop into the 60 s backoff).
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_lone_failing_session_is_not_an_outage() {
        let _amb = crate::test_env::isolated_ambient();
        let dir = tempfile::tempdir().unwrap();
        let outbox = build_outbox(dir.path());
        let (base, rec) = spawn_fake_coord().await;
        let stuck = Uuid::new_v4();
        rec.lock().await.poison_post_ids.push(stuck);
        let coord = CoordSync::new_for_test(
            outbox.clone(),
            base,
            Duration::from_secs(3600),
            Duration::from_secs(3600),
        );
        let machine = Uuid::new_v4();
        let other = Uuid::new_v4();
        let mut state = DrainState::default();
        record_started(&outbox, machine, other);
        drain_tick(&coord.inner, &mut state).await;
        record_started(&outbox, machine, stuck);
        drain_tick(&coord.inner, &mut state).await;
        outbox
            .record(machine, other, SessionEventKind::Heartbeat, json!({}))
            .unwrap();
        drain_tick(&coord.inner, &mut state).await;

        // Only the known-failing session is due; coord took a row since its
        // failure, so its retry trips nothing and is not an outage.
        state.retry.get_mut(&stuck).unwrap().next_attempt_at = Instant::now();
        let tick = drain_tick(&coord.inner, &mut state).await;
        assert!(tick.ran_any);
        assert!(
            !tick.outage,
            "a lone poisoned row must not back off the whole loop"
        );

        // Whereas a FRESH failure with nothing taken is. (A `state_change`, not
        // a heartbeat: a heartbeat answered with an HTTP 5xx is dropped and is
        // deliberately not outage evidence.)
        rec.lock().await.fail_all = true;
        outbox
            .record(
                machine,
                Uuid::new_v4(),
                SessionEventKind::StateChange,
                json!({ "state": "active" }),
            )
            .unwrap();
        let tick = drain_tick(&coord.inner, &mut state).await;
        assert!(tick.outage);
    }

    /// The merytshost shape (2026-09-23): an unauthenticated push answered
    /// 401 is unconfirmed, and the error carries coord's stated cause.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_401_is_unconfirmed_and_names_coords_cause() {
        let _amb = crate::test_env::isolated_ambient();
        let dir = tempfile::tempdir().unwrap();
        let outbox = build_outbox(dir.path());
        let (base, rec) = spawn_fake_coord().await;
        rec.lock().await.post_unauthorized = true;
        let coord = CoordSync::new_for_test(
            outbox.clone(),
            base,
            Duration::from_secs(3600),
            Duration::from_secs(3600),
        );
        let registry = build_registry(coord.clone());
        let err = registry
            .register_external_confirmed(make_test_intent(), None, None, Duration::from_secs(5))
            .await
            .expect_err("a 401 is not a confirmation");
        assert_eq!(err.kind, "unauthorized");
        assert_eq!(err.status, Some(401));
        assert!(err.detail.contains("operator context missing"), "{err}");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn heartbeat_emits_outbox_rows_for_active_sessions() {
        let _amb = crate::test_env::isolated_ambient();
        let dir = tempfile::tempdir().unwrap();
        let outbox = build_outbox(dir.path());
        let (base, _rec) = spawn_fake_coord().await;
        // Heartbeat every 100ms so the test completes quickly. No
        // drain task — we want to see the outbox row before it gets
        // ACKed.
        let coord = CoordSync::new_for_test(
            outbox.clone(),
            base,
            Duration::from_millis(100),
            Duration::from_secs(60),
        );
        let registry = build_registry(coord.clone());
        // Session before the heartbeat loop, consistent with the drain
        // tests (establish state before starting background loops).
        let handle = registry.start(make_test_intent()).unwrap();
        let id = handle.id();
        let _hb = coord.start_heartbeat_task();

        // Wait for at least one heartbeat outbox row to land.
        wait_until(Duration::from_secs(5), || {
            outbox
                .pending()
                .map(|p| {
                    p.iter()
                        .any(|r| r.event_kind == "heartbeat" && r.session_id == id)
                })
                .unwrap_or(false)
        })
        .await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn heartbeat_records_patch_to_coord() {
        let _amb = crate::test_env::isolated_ambient();
        let dir = tempfile::tempdir().unwrap();
        let outbox = build_outbox(dir.path());
        let (base, rec) = spawn_fake_coord().await;
        let coord = CoordSync::new_for_test(
            outbox.clone(),
            base,
            Duration::from_millis(100),
            Duration::from_secs(60),
        );
        let registry = build_registry(coord.clone());
        // Session before the loops (see drain_pushes).
        let _h = registry.start(make_test_intent()).unwrap();
        let _drain = coord.start_drain_task();
        let _hb = coord.start_heartbeat_task();

        // Wait for at least one PATCH carrying heartbeat=true.
        wait_until(Duration::from_secs(10), || {
            let r = rec.try_lock();
            r.map(|g| g.patches.iter().any(|(_, b)| b["heartbeat"] == true))
                .unwrap_or(false)
        })
        .await;
    }

    /// The round trip the source-text guards above cannot observe: a `finished`
    /// row enqueued in the outbox drains to the path-addressed PATCH, and
    /// coord's 2xx ACK reaches the observer with the row's `claude_session_id`
    /// (plan `2026-09-01-session-finished-marker-and-unfinished-resume` §5.2).
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn finished_row_drains_to_patch_and_its_ack_reaches_the_observer() {
        let dir = tempfile::tempdir().unwrap();
        let outbox = build_outbox(dir.path());
        let (base, rec) = spawn_fake_coord().await;
        let coord = CoordSync::new_for_test(
            outbox.clone(),
            base,
            Duration::from_millis(100),
            Duration::from_secs(60),
        );
        let acked: Arc<std::sync::Mutex<Vec<(String, Option<i64>)>>> = Default::default();
        {
            let acked = acked.clone();
            coord.attach_finished_ack_observer(move |csid, at| {
                acked.lock().unwrap().push((csid.to_string(), at))
            });
        }
        let session_id = Uuid::new_v4();
        outbox
            .record(
                Uuid::new_v4(),
                session_id,
                SessionEventKind::Finished,
                json!({ "id": session_id, "claude_session_id": "csid-1", "finished_at": 42 }),
            )
            .unwrap();
        let _drain = coord.start_drain_task();

        wait_until(Duration::from_secs(10), || {
            acked
                .lock()
                .unwrap()
                .iter()
                .any(|a| *a == ("csid-1".to_string(), Some(42)))
        })
        .await;
        let g = rec.lock().await;
        let patch = g
            .patches
            .iter()
            .find(|(id, b)| *id == session_id && b["progress"]["session_status"] == "finished")
            .unwrap_or_else(|| {
                panic!(
                    "the marker must reach coord as PATCH /sessions/:id: {:?}",
                    g.patches
                )
            });
        assert_eq!(
            patch.1["progress"]["last_progress_at"], "1970-01-01T00:00:00.042Z",
            "the PATCH carries the mark's own time, so coord dates the finish at \
             the declaration rather than at the drain: {:?}",
            patch.1
        );
    }

    /// A refused `finished` write is ACK-dropped from the outbox so the queue
    /// moves, but it must NOT stamp `finish_synced` — coord never took it.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_refused_finished_row_never_reaches_the_ack_observer() {
        let dir = tempfile::tempdir().unwrap();
        let outbox = build_outbox(dir.path());
        let (base, rec) = spawn_fake_coord().await;
        rec.lock().await.patch_returns_404 = true;
        let coord = CoordSync::new_for_test(
            outbox.clone(),
            base,
            Duration::from_millis(100),
            Duration::from_secs(60),
        );
        let acked: Arc<std::sync::Mutex<Vec<(String, Option<i64>)>>> = Default::default();
        {
            let acked = acked.clone();
            coord.attach_finished_ack_observer(move |csid, at| {
                acked.lock().unwrap().push((csid.to_string(), at))
            });
        }
        let session_id = Uuid::new_v4();
        outbox
            .record(
                Uuid::new_v4(),
                session_id,
                SessionEventKind::Finished,
                json!({ "id": session_id, "claude_session_id": "csid-404" }),
            )
            .unwrap();
        let _drain = coord.start_drain_task();

        wait_until(Duration::from_secs(10), || {
            outbox.pending().map(|p| p.is_empty()).unwrap_or(false)
        })
        .await;
        assert!(
            !rec.lock().await.patches.is_empty(),
            "the PATCH was attempted"
        );
        assert!(
            acked.lock().unwrap().is_empty(),
            "a 404-refused marker is dropped, never reported as synced"
        );
    }

    /// Plan A3 — an ABANDONED session (heartbeats ceased) must NOT
    /// self-delete. The runner leaves it for coord's own watcher to age;
    /// the sweep only flips local state to Stale (a UI affordance) and keeps
    /// emitting heartbeats. It must never emit a `closed` (a PATCH into
    /// `closed`, or the retired DELETE).
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn abandoned_session_goes_stale_but_never_self_deletes() {
        let _amb = crate::test_env::isolated_ambient();
        let dir = tempfile::tempdir().unwrap();
        let outbox = build_outbox(dir.path());
        let (base, rec) = spawn_fake_coord().await;
        // Heartbeat every 50ms; stale at 60ms. There is no autoclose
        // threshold any longer — abandonment is coord's job to reap.
        let coord = CoordSync::new_for_test(
            outbox.clone(),
            base,
            Duration::from_millis(50),
            Duration::from_millis(60),
        );
        let registry = build_registry(coord.clone());

        // Start the session and shove its last_heartbeat 10s into the past —
        // well beyond the OLD 180s/120ms autoclose window — so we prove that
        // even a long-abandoned session is never self-DELETEd.
        let handle = registry.start(make_test_intent()).unwrap();
        let id = handle.id();
        registry.force_heartbeat_to_for_test(id, Utc::now() - chrono::Duration::seconds(10));

        let _drain = coord.start_drain_task();
        let _hb = coord.start_heartbeat_task();

        // The sweep should flip the session to Stale locally.
        wait_until(Duration::from_secs(5), || {
            registry
                .describe_by_id(id)
                .map(|d| d.state == SessionState::Stale)
                .unwrap_or(false)
        })
        .await;

        // Give the loops several more ticks to (NOT) self-delete.
        tokio::time::sleep(Duration::from_millis(400)).await;

        let g = rec.lock().await;
        assert!(
            !g.deletes.contains(&id),
            "abandoned session must NOT be self-DELETEd by the runner — coord reaps it"
        );
        assert!(
            !g.patches
                .iter()
                .any(|(pid, body)| *pid == id && body.get("state") == Some(&json!("closed"))),
            "abandoned session must NOT be self-closed by the runner — coord reaps it"
        );
        drop(g);

        // Local state stays Stale (never Closed) — only an explicit close
        // would flip it to Closed + emit a `closed` row (PATCH into closed).
        let desc = registry.describe_by_id(id).unwrap();
        assert_eq!(desc.state, SessionState::Stale);
    }

    /// Smoke test: rebuild_create_body honors the payload's intent +
    /// kind so the wire body matches coord's `CreateSessionRequest`.
    #[test]
    fn rebuild_create_body_threads_kind_intent() {
        let rec = OutboxRecord {
            machine_id: Uuid::nil(),
            session_id: Uuid::nil(),
            seq: 1,
            event_kind: "started".into(),
            payload: json!({
                "id": Uuid::nil(),
                "kind": "terminal_claude",
                "intent": {
                    "kind": "terminal_claude",
                    "purpose": "p",
                    "tenant_id": "11111111-1111-1111-1111-111111111111"
                },
                "state": "active"
            }),
            recorded_at: Utc::now(),
            acked_at: None,
        };
        let body = rebuild_create_body(&rec);
        assert_eq!(body["session_kind"], "terminal_claude");
        assert_eq!(body["intent"]["purpose"], "p");
        assert_eq!(body["tenant_id"], "11111111-1111-1111-1111-111111111111");
    }

    /// rebuild_create_body forwards the ambient Claude Code session id as a
    /// first-class field when present, and omits it entirely when absent —
    /// so coord can join session rows to commit `Session-Id` trailers.
    #[test]
    fn rebuild_create_body_forwards_claude_code_session_id() {
        let _amb = crate::test_env::isolated_ambient();
        let with = OutboxRecord {
            machine_id: Uuid::nil(),
            session_id: Uuid::nil(),
            seq: 1,
            event_kind: "started".into(),
            payload: json!({
                "id": Uuid::nil(),
                "kind": "terminal_claude",
                "intent": { "kind": "terminal_claude", "purpose": "p" },
                "claude_code_session_id": "7e0b5d6a-9b8e-4f2c-a3d1-c1d9f0e7a2b4"
            }),
            recorded_at: Utc::now(),
            acked_at: None,
        };
        let body = rebuild_create_body(&with);
        assert_eq!(
            body["claude_code_session_id"],
            "7e0b5d6a-9b8e-4f2c-a3d1-c1d9f0e7a2b4"
        );

        // Absent (manual launch / CI) → key omitted, not null.
        let without = OutboxRecord {
            payload: json!({
                "id": Uuid::nil(),
                "kind": "terminal_shell",
                "intent": { "kind": "terminal_shell", "purpose": "p" }
            }),
            ..with
        };
        let body = rebuild_create_body(&without);
        assert!(body.get("claude_code_session_id").is_none());
    }

    /// Unfinished-resume Phase 1 — the resume parameters ride the create body
    /// when the Started payload carries them, and are omitted (not null) when
    /// it does not.
    #[test]
    fn rebuild_create_body_forwards_account_label_and_config_dir() {
        let _amb = crate::test_env::isolated_ambient();
        let with = OutboxRecord {
            machine_id: Uuid::nil(),
            session_id: Uuid::nil(),
            seq: 1,
            event_kind: "started".into(),
            payload: json!({
                "id": Uuid::nil(),
                "kind": "terminal_claude",
                "intent": { "kind": "terminal_claude", "purpose": "p" },
                "account_label": ".claude-gmail",
                "config_dir": "/home/u/.claude-gmail"
            }),
            recorded_at: Utc::now(),
            acked_at: None,
        };
        let body = rebuild_create_body(&with);
        assert_eq!(body["account_label"], ".claude-gmail");
        assert_eq!(body["config_dir"], "/home/u/.claude-gmail");

        let without = OutboxRecord {
            payload: json!({
                "id": Uuid::nil(),
                "kind": "terminal_claude",
                "intent": { "kind": "terminal_claude", "purpose": "p" },
                "account_label": null
            }),
            ..with
        };
        let body = rebuild_create_body(&without);
        assert!(body.get("account_label").is_none());
        assert!(body.get("config_dir").is_none());
    }

    /// Session-automation Phase 0 — `rebuild_create_body` forwards the
    /// `task_run_id` from a Started payload into the `POST /sessions` body so
    /// coord persists `coord.sessions.task_run_id`; absent → key omitted.
    #[test]
    fn rebuild_create_body_forwards_task_run_id() {
        let _amb = crate::test_env::isolated_ambient();
        let with = OutboxRecord {
            machine_id: Uuid::nil(),
            session_id: Uuid::nil(),
            seq: 1,
            event_kind: "started".into(),
            payload: json!({
                "id": Uuid::nil(),
                "kind": "agentic",
                "intent": { "purpose": "ai session" },
                "task_run_id": "11111111-2222-3333-4444-555555555555"
            }),
            recorded_at: Utc::now(),
            acked_at: None,
        };
        let body = rebuild_create_body(&with);
        assert_eq!(body["task_run_id"], "11111111-2222-3333-4444-555555555555");
        assert_eq!(body["session_kind"], "agentic");

        // Absent (terminal pane / peer mirror) → key omitted, not null.
        let without = OutboxRecord {
            payload: json!({
                "id": Uuid::nil(),
                "kind": "terminal_shell",
                "intent": { "kind": "terminal_shell", "purpose": "p" }
            }),
            ..with
        };
        let body = rebuild_create_body(&without);
        assert!(body.get("task_run_id").is_none());
    }

    /// state_change_body forwards only the known coord fields and
    /// always sets `heartbeat: true`.
    #[test]
    fn state_change_body_strips_to_known_fields() {
        let payload = json!({
            "state": "pending_resolution",
            "repo": "qontinui-runner",
            "branch": "main",
            "unrelated": "ignored",
        });
        let body = state_change_body(&payload);
        assert_eq!(body["state"], "pending_resolution");
        assert_eq!(body["repo"], "qontinui-runner");
        assert_eq!(body["branch"], "main");
        assert_eq!(body["heartbeat"], true);
        assert!(body.get("unrelated").is_none());
        assert!(
            body.get("claude_code_session_id").is_none(),
            "a state change that did not confirm an id must not send the key at all"
        );
    }

    /// An adopted row's resume parameters ride a PATCH that stamps NO liveness.
    #[test]
    fn state_change_body_forwards_resume_params_without_a_heartbeat() {
        let body = state_change_body(&json!({
            "account_label": ".claude-gmail",
            "config_dir": "/home/u/.claude-gmail",
            "no_heartbeat": true,
        }));
        assert_eq!(body["account_label"], ".claude-gmail");
        assert_eq!(body["config_dir"], "/home/u/.claude-gmail");
        assert!(body.get("heartbeat").is_none());
        assert!(body.get("no_heartbeat").is_none());
    }

    /// Phase 2b of plan
    /// `2026-09-02-coord-report-status-unscoped-write-hits-a-peer-session`: the
    /// confirmation event's own field reaches coord's `UpdateSessionRequest`.
    /// It rides ALONE (plus the heartbeat every state change carries) because
    /// coord refuses the whole PATCH when the id is already bound elsewhere —
    /// folding it into an unrelated state change would make that refusal cost
    /// the other fields too.
    #[test]
    fn state_change_body_forwards_a_confirmed_claude_code_session_id() {
        let confirmed = Uuid::new_v4();
        let body = state_change_body(&json!({
            "id": Uuid::nil(),
            "claude_code_session_id": confirmed.to_string(),
        }));
        assert_eq!(body["claude_code_session_id"], confirmed.to_string());
        assert_eq!(body["heartbeat"], true);
        assert!(body.get("state").is_none());
        assert!(body.get("repo").is_none());
        assert!(body.get("branch").is_none());
        assert!(body.get("intent_updates").is_none());
    }

    #[test]
    fn finished_body_carries_a_reason_only_when_there_is_one() {
        assert_eq!(
            finished_body(&json!({"finish_reason": "dismissed"}))["progress"]["finish_reason"],
            json!("dismissed")
        );
        for payload in [
            json!({}),
            json!({"finish_reason": null}),
            json!({"finish_reason": "   "}),
        ] {
            assert!(
                finished_body(&payload)["progress"]
                    .get("finish_reason")
                    .is_none(),
                "{payload}"
            );
        }
    }

    /// A `finished` row's PATCH carries the mark's own `finished_at` as an
    /// RFC 3339 `last_progress_at`, and omits it when the payload has no usable
    /// time.
    #[test]
    fn finished_body_carries_the_marks_own_time_as_last_progress_at() {
        // 2026-09-13T10:00:00.123Z — the mark's `finished_at`, unix millis.
        let body = finished_body(&json!({
            "id": Uuid::new_v4(),
            "claude_session_id": "csid",
            "finished_at": 1_789_293_600_123_i64,
        }));
        assert_eq!(
            body,
            json!({ "progress": {
                "session_status": "finished",
                "last_progress_at": "2026-09-13T10:00:00.123Z",
            } }),
            "coord deserializes `last_progress_at` as a DateTime<Utc> and uses it \
             as the write instant, so `since` is the declared finish time"
        );
        // Only the two progress fields: routing keys are not forwarded.
        assert!(body["progress"].get("claude_session_id").is_none());
        assert!(body["progress"].get("finished_at").is_none());

        // No usable time (an older row, a null, a non-integer): omitted, so
        // coord stamps now() exactly as before.
        for payload in [
            json!({ "claude_session_id": "csid" }),
            json!({ "claude_session_id": "csid", "finished_at": null }),
            json!({ "claude_session_id": "csid", "finished_at": "yesterday" }),
        ] {
            assert_eq!(
                finished_body(&payload),
                json!({ "progress": { "session_status": "finished" } }),
                "{payload}"
            );
        }
    }

    /// `progress` body nests the flat work-progress fields under `progress`
    /// (coord's `UpdateSessionRequest` shape) and drops unknown keys. A minimal
    /// payload yields a `{progress:{session_status}}` body — coord stamps
    /// last_progress_at=now() when the body omits it.
    #[test]
    fn progress_body_nests_known_fields_under_progress() {
        let minimal = json!({ "id": Uuid::new_v4(), "session_status": "working" });
        let body = progress_body(&minimal);
        assert_eq!(body["progress"]["session_status"], "working");
        // `id` is the outbox routing key, not a progress field — not forwarded.
        assert!(body["progress"].get("id").is_none());
        assert!(body["progress"].get("last_progress_at").is_none());

        let full = json!({
            "session_status": "blocked",
            "last_progress_at": "2026-06-28T10:30:00Z",
            "progress_detail": { "step": "tests", "pct": 60 },
            "unrelated": "ignored",
        });
        let body = progress_body(&full);
        assert_eq!(body["progress"]["session_status"], "blocked");
        assert_eq!(body["progress"]["last_progress_at"], "2026-06-28T10:30:00Z");
        assert_eq!(body["progress"]["progress_detail"]["pct"], 60);
        assert!(body["progress"].get("unrelated").is_none());
    }

    /// Tool-grain half (plan `2026-08-11-coord-hook-sourced-agent-status`):
    /// `tool_name` / `tool_input_digest` / `model` pass through into the nested
    /// `progress` object ALONGSIDE the pre-existing three, which must keep
    /// behaving exactly as before.
    #[test]
    fn progress_body_passes_tool_grain_fields_through() {
        let payload = json!({
            "session_status": "working",
            "tool_name": "Bash",
            "tool_input_digest": "9f86d081884c7d65",
            "model": "opus",
        });
        let body = progress_body(&payload);
        assert_eq!(body["progress"]["session_status"], "working");
        assert_eq!(body["progress"]["tool_name"], "Bash");
        assert_eq!(body["progress"]["tool_input_digest"], "9f86d081884c7d65");
        assert_eq!(body["progress"]["model"], "opus");

        // Absent tool-grain fields are omitted, not nulled — a `progress`
        // report from the older writers is byte-identical to what it was.
        let legacy = json!({
            "session_status": "blocked",
            "last_progress_at": "2026-06-28T10:30:00Z",
            "progress_detail": { "step": "tests" },
        });
        let body = progress_body(&legacy);
        assert_eq!(
            body,
            json!({ "progress": {
                "session_status": "blocked",
                "last_progress_at": "2026-06-28T10:30:00Z",
                "progress_detail": { "step": "tests" },
            }})
        );
    }

    /// `claim_stolen` body carries `reason` + the runner's machine_id.
    #[test]
    fn steal_body_carries_reason_and_machine() {
        let m = Uuid::new_v4();
        let s = Uuid::new_v4();
        let rec = OutboxRecord {
            machine_id: m,
            session_id: s,
            seq: 7,
            event_kind: "claim_stolen".into(),
            payload: json!({"reason": "Need this for the hotfix, releasing in 30"}),
            recorded_at: Utc::now(),
            acked_at: None,
        };
        let body = steal_body(&rec);
        assert_eq!(body["reason"], "Need this for the hotfix, releasing in 30");
        assert_eq!(body["machine_id"], m.to_string());
    }

    /// Belt-and-suspenders: env_u64 falls back on bad input.
    #[test]
    fn env_u64_falls_back_on_unparseable() {
        let _env_lock = env_lock();
        let var = "__COORD_SYNC_TEST_ENV_U64";
        std::env::set_var(var, "not-a-number");
        assert_eq!(env_u64(var, 42), 42);
        std::env::remove_var(var);
    }

    // -----------------------------------------------------------------
    // R2 — probe_resume + resume_external (PATCH-vs-POST + 404 fallback)
    // -----------------------------------------------------------------

    /// `probe_resume` against an existing row returns `Found` and the
    /// probe itself issues the re-activating PATCH (state=active +
    /// heartbeat).
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn probe_resume_found_emits_activating_patch() {
        let _amb = crate::test_env::isolated_ambient();
        let dir = tempfile::tempdir().unwrap();
        let outbox = build_outbox(dir.path());
        let (base, rec) = spawn_fake_coord().await;
        let coord = CoordSync::new_for_test(
            outbox,
            base,
            Duration::from_millis(50),
            Duration::from_secs(10),
        );
        let id = Uuid::new_v4();
        // `None` = the default binding, which is what an unpaired test box
        // holds; the tenant argument is the caller's to supply now.
        let probe = coord.probe_resume(id, None).await;
        // The fake answers `{"id": …}` with no tenant_id: Found, unobserved.
        assert_eq!(probe, ResumeProbe::Found(None));
        let g = rec.lock().await;
        assert_eq!(g.patches.len(), 1, "probe issues exactly one PATCH");
        let (patched_id, body) = &g.patches[0];
        assert_eq!(*patched_id, id);
        assert_eq!(body["state"], "active");
        assert_eq!(body["heartbeat"], true);
    }

    /// `probe_resume` maps a 404 to `NotFound` (drives the fresh-register
    /// fallback).
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn probe_resume_404_is_not_found() {
        let _amb = crate::test_env::isolated_ambient();
        let dir = tempfile::tempdir().unwrap();
        let outbox = build_outbox(dir.path());
        let (base, rec) = spawn_fake_coord().await;
        rec.lock().await.patch_returns_404 = true;
        let coord = CoordSync::new_for_test(
            outbox,
            base,
            Duration::from_millis(50),
            Duration::from_secs(10),
        );
        let probe = coord.probe_resume(Uuid::new_v4(), None).await;
        assert_eq!(probe, ResumeProbe::NotFound);
    }

    /// `probe_resume` maps an unreachable coord (connection refused) to
    /// `Unreachable` (drives the optimistic-resume path).
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn probe_resume_transport_error_is_unreachable() {
        let _amb = crate::test_env::isolated_ambient();
        let dir = tempfile::tempdir().unwrap();
        let outbox = build_outbox(dir.path());
        // Port 1 is reserved/unbindable — connection refused.
        let coord = CoordSync::new_for_test(
            outbox,
            "http://127.0.0.1:1".to_string(),
            Duration::from_millis(50),
            Duration::from_secs(10),
        );
        let probe = coord.probe_resume(Uuid::new_v4(), None).await;
        assert_eq!(probe, ResumeProbe::Unreachable);
    }

    /// `probe_resume` maps a 401 / 403 to `Refused` — a distinct outcome from
    /// `Unreachable` — and `resume_external` still resumes under the persisted
    /// id, but marks the record tenant-UNOBSERVED.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn probe_resume_401_403_is_refused_not_unreachable() {
        let _amb = crate::test_env::isolated_ambient();
        for code in [401u16, 403] {
            let dir = tempfile::tempdir().unwrap();
            let outbox = build_outbox(dir.path());
            let (base, rec) = spawn_fake_coord().await;
            rec.lock().await.patch_status = Some(code);
            let coord = CoordSync::new_for_test(
                outbox,
                base,
                Duration::from_millis(50),
                Duration::from_secs(10),
            );
            assert_eq!(
                coord.probe_resume(Uuid::new_v4(), None).await,
                ResumeProbe::Refused(code)
            );
            let registry = build_registry(coord.clone());
            let persisted = Uuid::new_v4();
            let resumed = registry
                .resume_external(persisted, make_test_intent(), None)
                .await
                .unwrap();
            assert_eq!(resumed, persisted, "a refusal does not change resumption");
            assert_eq!(
                registry.row_tenant_of(persisted),
                Some(RowTenant::Unobserved)
            );
        }
    }

    /// `probe_resume` reads the row's `tenant_id` from coord's 2xx answer, and
    /// tolerates its absence or an unparseable value (Found, no tenant).
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn probe_resume_parses_the_row_tenant_from_the_2xx_answer() {
        let _amb = crate::test_env::isolated_ambient();
        let row_tenant = Uuid::new_v4();
        let cases = [
            (Some(json!(row_tenant.to_string())), Some(row_tenant)),
            (None, None),
            (Some(json!("not-a-uuid")), None),
            (Some(json!(42)), None),
            (Some(serde_json::Value::Null), None),
        ];
        for (field, expected) in cases {
            let dir = tempfile::tempdir().unwrap();
            let (base, rec) = spawn_fake_coord().await;
            rec.lock().await.patch_tenant = field.clone();
            let coord = CoordSync::new_for_test(
                build_outbox(dir.path()),
                base,
                Duration::from_millis(50),
                Duration::from_secs(10),
            );
            assert_eq!(
                coord.probe_resume(Uuid::new_v4(), None).await,
                ResumeProbe::Found(expected),
                "tenant_id field {field:?}"
            );
        }
        let probed = Uuid::new_v4();
        assert_eq!(resume_answer_tenant("", probed), None);
        assert_eq!(resume_answer_tenant("<html>", probed), None);
        assert_eq!(
            resume_answer_tenant(
                &format!(r#"{{"id":"{probed}","tenant_id":" {row_tenant} "}}"#),
                probed
            ),
            Some(row_tenant)
        );
        // An answer about another row (coord's self-registration arm) or one
        // naming no row is not an observation of THIS row's tenant.
        assert_eq!(
            resume_answer_tenant(
                &format!(
                    r#"{{"id":"{}","tenant_id":"{row_tenant}"}}"#,
                    Uuid::new_v4()
                ),
                probed
            ),
            None
        );
        assert_eq!(
            resume_answer_tenant(&format!(r#"{{"tenant_id":"{row_tenant}"}}"#), probed),
            None
        );
    }

    /// A resumed record's row tenant is coord's answer, and the stamp is NOT
    /// re-written from it: a row created under A resumed while B resolves keeps
    /// the stamp B (the data plane's credential) and records Observed(A).
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn resume_external_records_the_row_tenant_coord_answered() {
        let _amb = crate::test_env::isolated_ambient();
        let created_under = Uuid::new_v4();
        let dir = tempfile::tempdir().unwrap();
        let (base, rec) = spawn_fake_coord().await;
        rec.lock().await.patch_tenant = Some(json!(created_under.to_string()));
        let coord = CoordSync::new_for_test(
            build_outbox(dir.path()),
            base,
            Duration::from_millis(50),
            Duration::from_secs(10),
        );
        let registry = build_registry(coord);
        let persisted = Uuid::new_v4();
        let resumed = registry
            .resume_external(persisted, make_test_intent(), None)
            .await
            .unwrap();
        assert_eq!(resumed, persisted);
        assert_eq!(
            registry.row_tenant_of(persisted),
            Some(RowTenant::Observed(created_under))
        );
        // The stamp is the current resolution, untouched by the row's tenant.
        assert_ne!(
            registry.tenant_scope_of_with(persisted, &|_| true),
            crate::auth::TenantScope::Owned(created_under)
        );
    }

    /// A FRESH registration AUTHORS its row's tenant; a resume whose 2xx answer
    /// names no tenant, and an optimistic one, leave it unobserved; the 404
    /// fallback's fresh row is authored.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn resume_external_marks_the_row_tenant_authored_only_for_a_fresh_row() {
        let _amb = crate::test_env::isolated_ambient();
        // Found.
        let dir = tempfile::tempdir().unwrap();
        let (base, rec) = spawn_fake_coord().await;
        let coord = CoordSync::new_for_test(
            build_outbox(dir.path()),
            base,
            Duration::from_millis(50),
            Duration::from_secs(10),
        );
        let registry = build_registry(coord.clone());
        let persisted = Uuid::new_v4();
        registry
            .resume_external(persisted, make_test_intent(), None)
            .await
            .unwrap();
        assert_eq!(
            registry.row_tenant_of(persisted),
            Some(RowTenant::Unobserved)
        );
        // A fresh register on the same registry: authored.
        let fresh = registry
            .register_external_with_lineage(make_test_intent(), None, None)
            .unwrap();
        assert_eq!(registry.row_tenant_of(fresh), Some(RowTenant::Authored));
        // 404 fallback: the NEW row is fresh, so observed.
        rec.lock().await.patch_returns_404 = true;
        let gone = Uuid::new_v4();
        let replacement = registry
            .resume_external(gone, make_test_intent(), None)
            .await
            .unwrap();
        assert_ne!(replacement, gone);
        assert_eq!(
            registry.row_tenant_of(replacement),
            Some(RowTenant::Authored)
        );
        assert_eq!(registry.row_tenant_of(gone), None);
        // Unreachable: optimistic, unobserved.
        let dir2 = tempfile::tempdir().unwrap();
        let down = CoordSync::new_for_test(
            build_outbox(dir2.path()),
            "http://127.0.0.1:1".to_string(),
            Duration::from_millis(50),
            Duration::from_secs(10),
        );
        let registry2 = build_registry(down);
        let optimistic = Uuid::new_v4();
        registry2
            .resume_external(optimistic, make_test_intent(), None)
            .await
            .unwrap();
        assert_eq!(
            registry2.row_tenant_of(optimistic),
            Some(RowTenant::Unobserved)
        );
    }

    /// `resume_external` on an existing row REUSES the persisted id (no new
    /// id, no `Started` POST) and emits a `state_change` outbox row.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn resume_external_reuses_id_when_row_exists() {
        let _amb = crate::test_env::isolated_ambient();
        let dir = tempfile::tempdir().unwrap();
        let outbox = build_outbox(dir.path());
        let (base, _rec) = spawn_fake_coord().await;
        let coord = CoordSync::new_for_test(
            outbox.clone(),
            base,
            Duration::from_millis(50),
            Duration::from_secs(10),
        );
        let registry = build_registry(coord.clone());

        let persisted = Uuid::new_v4();
        let resumed = registry
            .resume_external(persisted, make_test_intent(), None)
            .await
            .unwrap();
        assert_eq!(resumed, persisted, "resume must reuse the persisted id");

        // The in-memory mirror exists under the persisted id.
        let desc = registry.describe_by_id(persisted).unwrap();
        assert_eq!(desc.state, SessionState::Active);
        assert_eq!(desc.transport_handle_kind, "external");

        // A state_change (NOT started) row is queued for the drain loop.
        let pending = outbox.pending().unwrap();
        assert_eq!(pending.len(), 1);
        assert_eq!(
            pending[0].event_kind,
            SessionEventKind::StateChange.as_str()
        );
        assert_eq!(pending[0].session_id, persisted);
    }

    /// `resume_external` on a GC'd row (PATCH 404) falls back to a fresh
    /// `register_external_with_lineage`: a NEW id + a `Started` POST row.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn resume_external_falls_back_to_fresh_on_404() {
        let _amb = crate::test_env::isolated_ambient();
        let dir = tempfile::tempdir().unwrap();
        let outbox = build_outbox(dir.path());
        let (base, rec) = spawn_fake_coord().await;
        rec.lock().await.patch_returns_404 = true;
        let coord = CoordSync::new_for_test(
            outbox.clone(),
            base,
            Duration::from_millis(50),
            Duration::from_secs(10),
        );
        let registry = build_registry(coord.clone());

        let persisted = Uuid::new_v4();
        let fresh = registry
            .resume_external(persisted, make_test_intent(), None)
            .await
            .unwrap();
        assert_ne!(fresh, persisted, "404 fallback mints a NEW id");

        // The fresh id has a mirror; the stale persisted id does not.
        assert!(registry.describe_by_id(fresh).is_ok());
        assert!(registry.describe_by_id(persisted).is_err());

        // A `started` row (fresh register), keyed by the new id.
        let pending = outbox.pending().unwrap();
        assert_eq!(pending.len(), 1);
        assert_eq!(pending[0].event_kind, SessionEventKind::Started.as_str());
        assert_eq!(pending[0].session_id, fresh);
    }

    /// `resume_external` against an unreachable coord resumes optimistically
    /// under the persisted id (idempotent reconnect; a fresh POST would
    /// fail identically while coord is down).
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn resume_external_optimistic_when_unreachable() {
        let _amb = crate::test_env::isolated_ambient();
        let dir = tempfile::tempdir().unwrap();
        let outbox = build_outbox(dir.path());
        let coord = CoordSync::new_for_test(
            outbox.clone(),
            "http://127.0.0.1:1".to_string(),
            Duration::from_millis(50),
            Duration::from_secs(10),
        );
        let registry = build_registry(coord.clone());

        let persisted = Uuid::new_v4();
        let resumed = registry
            .resume_external(persisted, make_test_intent(), None)
            .await
            .unwrap();
        assert_eq!(resumed, persisted);
        assert!(registry.describe_by_id(persisted).is_ok());
        // Still emits a state_change for the drain loop to retry.
        let pending = outbox.pending().unwrap();
        assert_eq!(pending.len(), 1);
        assert_eq!(
            pending[0].event_kind,
            SessionEventKind::StateChange.as_str()
        );
    }

    /// `resume_external` rejects an invalid intent up front (before any
    /// network probe).
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn resume_external_rejects_invalid_intent() {
        let dir = tempfile::tempdir().unwrap();
        let outbox = build_outbox(dir.path());
        let coord = CoordSync::new_for_test(
            outbox,
            "http://127.0.0.1:1".to_string(),
            Duration::from_millis(50),
            Duration::from_secs(10),
        );
        let registry = build_registry(coord.clone());
        let mut intent = make_test_intent();
        intent.purpose = "x".into();
        let err = registry
            .resume_external(Uuid::new_v4(), intent, None)
            .await
            .unwrap_err();
        assert!(matches!(err, crate::session::SessionError::Intent(_)));
    }

    // -----------------------------------------------------------------
    // Closeout kinds — plan
    // 2026-08-28-closeout-has-no-durable-store-when-the-runner-is-offline,
    // Phase 2.
    // -----------------------------------------------------------------

    fn gate_payload() -> JsonValue {
        json!({
            "work_unit_slug": "2026-08-28-closeout-store",
            "predicate": {
                "kind": "pr_merged",
                "repo": "qontinui/qontinui-runner",
                "pr_number": 1266,
            },
            "phase_name": "Phase 2",
            "clearance_audience": "agent",
            "expires_at": "2026-12-01T00:00:00Z",
            "gate_class": "closeout",
            "work_unit_upsert": {
                "title": "Closeout has no durable store",
                "status": "in_progress",
            },
            // The author the write forwarder resolved when it spooled the row.
            "caller_session": "0199a1b2-c3d4-7e5f-8a9b-0c1d2e3f4a5b",
        })
    }

    /// A `gate_registration` row drains to
    /// `POST /coord/work-units/:slug/register-gate` — the slug in the PATH,
    /// the register-gate fields in the BODY, and neither runner-side field
    /// (`work_unit_slug` / `work_unit_upsert`) on the wire.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn drain_pushes_gate_registration_to_register_gate_endpoint() {
        let dir = tempfile::tempdir().unwrap();
        let outbox = build_outbox(dir.path());
        let (base, rec) = spawn_fake_coord().await;
        let coord = CoordSync::new_for_test(
            outbox.clone(),
            base,
            Duration::from_millis(50),
            Duration::from_secs(10),
        );
        let _registry = build_registry(coord.clone());

        outbox
            .record(
                Uuid::new_v4(),
                Uuid::new_v4(),
                SessionEventKind::GateRegistration,
                gate_payload(),
            )
            .unwrap();
        let _drain = coord.start_drain_task();

        wait_until(Duration::from_secs(5), || {
            rec.try_lock().map(|g| !g.gates.is_empty()).unwrap_or(false)
        })
        .await;

        let g = rec.lock().await;
        assert_eq!(g.gates.len(), 1, "exactly one register-gate POST");
        let (slug, body) = &g.gates[0];
        assert_eq!(slug, "2026-08-28-closeout-store", "slug rides the PATH");
        assert_eq!(body["predicate"]["kind"], json!("pr_merged"));
        assert_eq!(body["predicate"]["pr_number"], json!(1266));
        assert_eq!(body["phase_name"], json!("Phase 2"));
        assert_eq!(body["clearance_audience"], json!("agent"));
        assert_eq!(body["expires_at"], json!("2026-12-01T00:00:00Z"));
        assert_eq!(body["gate_class"], json!("closeout"));
        // The two runner-side fields never reach coord.
        assert!(body.get("work_unit_slug").is_none());
        assert!(body.get("work_unit_upsert").is_none());
        // The spooled author rides as the HEADER coord stamps the gate's
        // session from — never in the body.
        assert!(body.get("caller_session").is_none());
        assert_eq!(
            g.gate_callers,
            vec![Some("0199a1b2-c3d4-7e5f-8a9b-0c1d2e3f4a5b".to_string())],
            "the replay carries the spooled author as X-Coord-Caller-Session"
        );
        // No bootstrap upsert fires when the work unit already exists.
        assert!(g.unit_upserts.is_empty());
        drop(g);

        wait_until(Duration::from_secs(3), || {
            outbox.pending().map(|p| p.is_empty()).unwrap_or(false)
        })
        .await;
    }

    // ── agent_notification (plan
    // 2026-09-18-notifications-are-agent-actions-and-alerts-are-agent-work,
    // Phase 9) ──────────────────────────────────────────────────────────────

    fn force_push_notification() -> JsonValue {
        json!({
            "action": "force_push",
            "artifact": "feat/x",
            "reversible": "restore",
            "repo": "qontinui/qontinui-runner",
            "undo": "1a2b3c4",
        })
    }

    /// Record one `agent_notification` row, drain it against the fake coord,
    /// and wait until the outbox is empty (acked or dropped).
    async fn drain_one_notification(
        payload: JsonValue,
        reject_undo: bool,
    ) -> Arc<TokMutex<CoordRecorder>> {
        let dir = tempfile::tempdir().unwrap();
        let outbox = build_outbox(dir.path());
        let (base, rec) = spawn_fake_coord().await;
        rec.lock().await.notifications_reject_undo = reject_undo;
        let coord = CoordSync::new_for_test(
            outbox.clone(),
            base,
            Duration::from_millis(50),
            Duration::from_secs(10),
        );
        let _registry = build_registry(coord.clone());
        outbox
            .record(
                Uuid::new_v4(),
                Uuid::new_v4(),
                SessionEventKind::AgentNotification,
                payload,
            )
            .unwrap();
        let _drain = coord.start_drain_task();
        wait_until(Duration::from_secs(5), || {
            outbox.pending().map(|p| p.is_empty()).unwrap_or(false)
        })
        .await;
        rec
    }

    /// The row drains to `POST /coord/agent-notifications` with the payload
    /// forwarded VERBATIM — `undo` included — against a coord that serves it.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn drain_pushes_agent_notification_verbatim() {
        let payload = force_push_notification();
        let rec = drain_one_notification(payload.clone(), false).await;
        let g = rec.lock().await;
        assert_eq!(g.notification_attempts, 1, "one POST, no retry");
        assert_eq!(g.notifications, vec![payload], "body forwarded verbatim");
    }

    /// A coord predating the `undo` field 400s on it; the drain retries ONCE
    /// without `undo`, so the notification still lands.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn drain_retries_agent_notification_without_undo_on_an_old_coord() {
        let payload = force_push_notification();
        let rec = drain_one_notification(payload.clone(), true).await;
        let g = rec.lock().await;
        assert_eq!(g.notification_attempts, 2, "the refusal, then one retry");
        let mut expected = payload;
        expected.as_object_mut().unwrap().remove("undo");
        assert_eq!(
            g.notifications,
            vec![expected],
            "the retry carries every field but `undo`"
        );
    }

    /// Any OTHER 400 is a body the queue cannot fix: no retry, and the row is
    /// dropped rather than wedging the lane.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn drain_does_not_retry_an_agent_notification_refused_for_another_reason() {
        let mut payload = force_push_notification();
        payload["action"] = json!("bogus");
        let rec = drain_one_notification(payload, false).await;
        let g = rec.lock().await;
        assert!(g.notifications.is_empty(), "nothing stored");
        assert_eq!(
            g.notification_attempts, 1,
            "a non-undo 400 is never retried"
        );
    }

    /// The undo retry happens at most ONCE per push: a retried body refused
    /// for another reason is dropped, not retried again.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn the_undo_retry_fires_once_then_the_row_drops() {
        let mut payload = force_push_notification();
        payload["action"] = json!("bogus");
        let rec = drain_one_notification(payload, true).await;
        let g = rec.lock().await;
        assert!(g.notifications.is_empty(), "nothing stored");
        assert_eq!(
            g.notification_attempts, 2,
            "the undo refusal, one retry without undo, then the drop"
        );
    }

    #[test]
    fn unknown_undo_refusal_is_recognised_only_for_undo() {
        assert!(rejects_unknown_undo_field(
            r#"{"error":"invalid_body","detail":"Failed to deserialize the JSON body into the target type: unknown field `undo`, expected one of `action`"}"#
        ));
        assert!(rejects_unknown_undo_field(
            "Failed to deserialize: unknown field `undo`, expected one of"
        ));
        assert!(!rejects_unknown_undo_field(
            r#"{"error":"invalid_body","detail":"unknown field `kind`, expected one of `action`"}"#
        ));
        assert!(!rejects_unknown_undo_field(r#"{"error":"unknown_action"}"#));
        // A newer coord's accepted-fields MESSAGE may name `undo` without it
        // being the refusal — only `detail`'s unknown-field text counts.
        assert!(!rejects_unknown_undo_field(
            r#"{"error":"invalid_body","detail":"missing field `artifact`","message":"accepted: action, artifact, unknown field `undo`"}"#
        ));
    }

    /// A `finding_posted` row drains to `POST /coord/agent-findings` with the
    /// payload forwarded VERBATIM (coord's body is `deny_unknown_fields`, so
    /// there is nothing to reshape and nothing may be added).
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn drain_pushes_finding_to_agent_findings_endpoint() {
        let dir = tempfile::tempdir().unwrap();
        let outbox = build_outbox(dir.path());
        let (base, rec) = spawn_fake_coord().await;
        let coord = CoordSync::new_for_test(
            outbox.clone(),
            base,
            Duration::from_millis(50),
            Duration::from_secs(10),
        );
        let _registry = build_registry(coord.clone());

        let payload = json!({
            "title": "coord unreachable at closeout",
            "body": "spooled to the session outbox; replayed by the drain",
            "kind": "investigation",
            "scope": "tenant",
            "topic": "coord",
            "resource_keys": ["qontinui-runner"],
        });
        outbox
            .record(
                Uuid::new_v4(),
                Uuid::new_v4(),
                SessionEventKind::FindingPosted,
                payload.clone(),
            )
            .unwrap();
        let _drain = coord.start_drain_task();

        wait_until(Duration::from_secs(5), || {
            rec.try_lock()
                .map(|g| !g.findings.is_empty())
                .unwrap_or(false)
        })
        .await;

        let g = rec.lock().await;
        assert_eq!(
            g.findings.len(),
            1,
            "exactly one POST /coord/agent-findings"
        );
        assert_eq!(g.findings[0], payload, "body forwarded verbatim");
        drop(g);

        wait_until(Duration::from_secs(3), || {
            outbox.pending().map(|p| p.is_empty()).unwrap_or(false)
        })
        .await;
    }

    /// A replayed closeout gate whose work unit coord has never seen gets the
    /// 404 `work_unit_not_found`, and the drain recovers it LAZILY: upsert the
    /// recorded bootstrap, then register once more. The upsert carries the
    /// record's own slug and only the columns the producer recorded.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn gate_registration_404_bootstraps_the_work_unit_then_registers() {
        let dir = tempfile::tempdir().unwrap();
        let outbox = build_outbox(dir.path());
        let (base, rec) = spawn_fake_coord().await;
        rec.lock().await.gate_needs_work_unit = true;
        let coord = CoordSync::new_for_test(
            outbox.clone(),
            base,
            Duration::from_millis(50),
            Duration::from_secs(10),
        );
        let _registry = build_registry(coord.clone());

        outbox
            .record(
                Uuid::new_v4(),
                Uuid::new_v4(),
                SessionEventKind::GateRegistration,
                gate_payload(),
            )
            .unwrap();
        let _drain = coord.start_drain_task();

        wait_until(Duration::from_secs(5), || {
            rec.try_lock().map(|g| !g.gates.is_empty()).unwrap_or(false)
        })
        .await;

        let g = rec.lock().await;
        assert_eq!(g.unit_upserts.len(), 1, "exactly one bootstrap upsert");
        let upsert = &g.unit_upserts[0];
        assert_eq!(upsert["slug"], json!("2026-08-28-closeout-store"));
        assert_eq!(upsert["title"], json!("Closeout has no durable store"));
        assert_eq!(upsert["status"], json!("in_progress"));
        // The gate landed on the second attempt, at the same slug.
        assert_eq!(g.gates.len(), 1);
        assert_eq!(g.gates[0].0, "2026-08-28-closeout-store");
        // …and that second POST still carries the spooled author. This is the
        // offline case the bootstrap exists for, so a header on the first
        // POST only would land exactly the gates that need it authorless.
        assert_eq!(
            g.gate_callers,
            vec![Some("0199a1b2-c3d4-7e5f-8a9b-0c1d2e3f4a5b".to_string())],
            "the post-bootstrap register-gate carries X-Coord-Caller-Session"
        );
        drop(g);

        wait_until(Duration::from_secs(3), || {
            outbox.pending().map(|p| p.is_empty()).unwrap_or(false)
        })
        .await;
    }

    /// A 404 with NO recorded bootstrap can never succeed on retry, so the row
    /// is Ack-dropped rather than left to wedge the queue behind it.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn gate_registration_404_without_bootstrap_is_dropped() {
        let dir = tempfile::tempdir().unwrap();
        let outbox = build_outbox(dir.path());
        let (base, rec) = spawn_fake_coord().await;
        rec.lock().await.gate_needs_work_unit = true;
        let coord = CoordSync::new_for_test(
            outbox.clone(),
            base,
            Duration::from_millis(50),
            Duration::from_secs(10),
        );
        let _registry = build_registry(coord.clone());

        let mut payload = gate_payload();
        payload.as_object_mut().unwrap().remove("work_unit_upsert");
        outbox
            .record(
                Uuid::new_v4(),
                Uuid::new_v4(),
                SessionEventKind::GateRegistration,
                payload,
            )
            .unwrap();
        // A session lifecycle row queued behind it must still drain.
        let session_id = Uuid::new_v4();
        outbox
            .record(
                Uuid::new_v4(),
                session_id,
                SessionEventKind::Heartbeat,
                json!({"id": session_id}),
            )
            .unwrap();
        let _drain = coord.start_drain_task();

        wait_until(Duration::from_secs(5), || {
            outbox.pending().map(|p| p.is_empty()).unwrap_or(false)
        })
        .await;

        let g = rec.lock().await;
        assert!(g.gates.is_empty(), "the gate never registered");
        assert!(g.unit_upserts.is_empty(), "and nothing was upserted");
        assert_eq!(g.patches.len(), 1, "the heartbeat behind it still drained");
    }

    /// A payload whose slug cannot be a URL path segment can never succeed, so
    /// the drain fails it permanently WITHOUT issuing a request.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn gate_registration_with_unusable_slug_is_dropped_unsent() {
        let dir = tempfile::tempdir().unwrap();
        let outbox = build_outbox(dir.path());
        let (base, rec) = spawn_fake_coord().await;
        let coord = CoordSync::new_for_test(
            outbox.clone(),
            base,
            Duration::from_millis(50),
            Duration::from_secs(10),
        );
        let _registry = build_registry(coord.clone());

        let mut payload = gate_payload();
        payload["work_unit_slug"] = json!("has/a/separator");
        outbox
            .record(
                Uuid::new_v4(),
                Uuid::new_v4(),
                SessionEventKind::GateRegistration,
                payload,
            )
            .unwrap();
        let _drain = coord.start_drain_task();

        wait_until(Duration::from_secs(5), || {
            outbox.pending().map(|p| p.is_empty()).unwrap_or(false)
        })
        .await;

        let g = rec.lock().await;
        assert!(g.gates.is_empty());
        assert!(g.unit_upserts.is_empty());
    }

    /// `gate_registration_body` forwards exactly coord's `UnitGateRequest`
    /// fields — dropping the two runner-side ones and every null, so coord's
    /// `#[serde(default)]` / `default_clearance_audience` apply rather than a
    /// literal `null` failing to deserialize.
    #[test]
    fn gate_registration_body_forwards_only_the_wire_fields() {
        let body = gate_registration_body(&gate_payload());
        assert_eq!(body["phase_name"], json!("Phase 2"));
        assert_eq!(body["predicate"]["kind"], json!("pr_merged"));
        assert_eq!(body["clearance_audience"], json!("agent"));
        assert_eq!(body["gate_class"], json!("closeout"));
        assert!(body.get("work_unit_slug").is_none());
        assert!(body.get("work_unit_upsert").is_none());
        assert!(body.get("caller_session").is_none());
        assert!(body.get("continuation_spawn").is_none());

        let nulled = gate_registration_body(&json!({
            "predicate": {"kind": "unit_ready"},
            "phase_name": "P1",
            "continuation_spawn": null,
            "clearance_audience": null,
            "expires_at": null,
            "gate_class": null,
        }));
        assert_eq!(
            nulled,
            json!({"predicate": {"kind": "unit_ready"}, "phase_name": "P1"}),
            "nulls are dropped, not forwarded"
        );

        // A spooled gate keeps its deadline across the replay: coord's
        // `UnitGateRequest` declares `expires_at`, and the orphan reconciler
        // reaps a gate past it only if the replayed body carries it.
        assert_eq!(
            gate_registration_body(&gate_payload())["expires_at"],
            json!("2026-12-01T00:00:00Z"),
            "expires_at survives the replay"
        );
    }

    /// The slug must be usable as a single URL path segment — the runner has
    /// no percent-encoder here, so anything else is refused.
    #[test]
    fn gate_registration_slug_accepts_only_a_path_segment() {
        assert_eq!(
            gate_registration_slug(&json!({"work_unit_slug": "  a-slug-2026  "})),
            Some("a-slug-2026".to_string()),
            "trimmed"
        );
        for bad in [
            json!({}),
            json!({"work_unit_slug": ""}),
            json!({"work_unit_slug": "   "}),
            json!({"work_unit_slug": 7}),
            json!({"work_unit_slug": "a/b"}),
            json!({"work_unit_slug": "a?b"}),
            json!({"work_unit_slug": "a#b"}),
            json!({"work_unit_slug": "a b"}),
        ] {
            assert_eq!(gate_registration_slug(&bad), None, "rejected: {bad}");
        }
    }

    /// The spooled author replays only as a strict UUID; anything else (or
    /// nothing) replays headerless rather than sending a value coord can only
    /// refuse.
    #[test]
    fn gate_registration_caller_session_is_a_strict_uuid_or_nothing() {
        let sid = Uuid::parse_str("0199a1b2-c3d4-7e5f-8a9b-0c1d2e3f4a5b").unwrap();
        assert_eq!(gate_registration_caller_session(&gate_payload()), Some(sid));
        assert_eq!(
            gate_registration_caller_session(&json!({
                "caller_session": " 0199a1b2-c3d4-7e5f-8a9b-0c1d2e3f4a5b "
            })),
            Some(sid),
            "trimmed"
        );
        for absent in [
            json!({}),
            json!({"caller_session": null}),
            json!({"caller_session": 7}),
            json!({"caller_session": ""}),
            json!({"caller_session": "not-a-uuid"}),
        ] {
            assert_eq!(
                gate_registration_caller_session(&absent),
                None,
                "replays headerless: {absent}"
            );
        }
    }

    /// The bootstrap body always takes its slug from the record, never from
    /// the bootstrap object, and drops nulls so an upsert cannot blank a
    /// column it was not asked to set. No bootstrap recorded → `None`.
    #[test]
    fn gate_registration_upsert_body_is_slug_pinned_and_null_free() {
        let body = gate_registration_upsert_body(&gate_payload()).unwrap();
        assert_eq!(
            body,
            json!({
                "slug": "2026-08-28-closeout-store",
                "title": "Closeout has no durable store",
                "status": "in_progress",
            })
        );

        // A bootstrap that names a different slug does not get to use it.
        let pinned = gate_registration_upsert_body(&json!({
            "work_unit_slug": "real-slug",
            "work_unit_upsert": {"slug": "other-slug", "status": null},
        }))
        .unwrap();
        assert_eq!(pinned, json!({"slug": "real-slug"}));

        assert!(gate_registration_upsert_body(&json!({"work_unit_slug": "s"})).is_none());
        assert!(gate_registration_upsert_body(&gate_registration_no_slug()).is_none());
    }

    fn gate_registration_no_slug() -> JsonValue {
        json!({"work_unit_upsert": {"title": "t"}})
    }

    /// Coord's degraded findings answer is a **200** carrying
    /// `{"posted": false}`. Retrying cannot apply a migration, so the row is
    /// dropped rather than left to wedge the queue — and the drain says so
    /// instead of reporting the finding as delivered.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn finding_degraded_200_is_dropped_not_retried() {
        let dir = tempfile::tempdir().unwrap();
        let outbox = build_outbox(dir.path());
        let (base, rec) = spawn_fake_coord().await;
        rec.lock().await.findings_degraded = true;
        let coord = CoordSync::new_for_test(
            outbox.clone(),
            base,
            Duration::from_millis(50),
            Duration::from_secs(10),
        );
        let _registry = build_registry(coord.clone());

        outbox
            .record(
                Uuid::new_v4(),
                Uuid::new_v4(),
                SessionEventKind::FindingPosted,
                // `topic` included: it is one of coord's three required
                // fields, so a fixture without it would be pinning a body the
                // producer refuses to spool in the first place.
                json!({"title": "t", "body": "b", "topic": "coord"}),
            )
            .unwrap();
        let _drain = coord.start_drain_task();

        wait_until(Duration::from_secs(5), || {
            outbox.pending().map(|p| p.is_empty()).unwrap_or(false)
        })
        .await;

        // Nothing was stored coord-side, and nothing is left to retry.
        assert!(rec.lock().await.findings.is_empty());
    }

    // ========================================================================
    // `usage_totals` — plan 2026-10-09-kpi-telemetry-and-dashboards, Phase 1.
    // ========================================================================

    fn usage_payload(csid: Uuid, output_tokens: i64) -> JsonValue {
        json!({
            "claude_code_session_id": csid.to_string(),
            "tenant_id": Uuid::new_v4(),
            "models": [{
                "model": "claude-opus-5-5",
                "input_tokens": 1,
                "output_tokens": output_tokens,
                "cache_creation_input_tokens": 2,
                "cache_read_input_tokens": 3,
                "cost_usd": null,
                "cost_source": null,
                "first_turn_at": "2026-10-09T10:00:00Z",
                "last_turn_at": "2026-10-09T10:05:00Z",
                "turn_count": 2
            }]
        })
    }

    #[test]
    fn usage_totals_request_addresses_the_claude_session_and_sends_only_models() {
        let csid = Uuid::new_v4();
        let (path_id, body) = usage_totals_request(&usage_payload(csid, 7)).unwrap();
        assert_eq!(path_id, csid);
        assert_eq!(
            body.as_object().unwrap().len(),
            1,
            "tenant_id never reaches coord"
        );
        assert_eq!(body["models"][0]["output_tokens"], json!(7));
        assert!(body["models"][0]["cost_usd"].is_null());

        assert!(usage_totals_request(&json!({"models": []})).is_err());
        assert!(
            usage_totals_request(&json!({"claude_code_session_id": "agent-x", "models": []}))
                .is_err()
        );
        assert!(
            usage_totals_request(&json!({"claude_code_session_id": csid.to_string()})).is_err()
        );
    }

    #[test]
    fn usage_totals_backoff_doubles_and_caps() {
        assert_eq!(usage_totals_backoff(1), Duration::from_secs(15));
        assert_eq!(usage_totals_backoff(2), Duration::from_secs(30));
        assert_eq!(usage_totals_backoff(5), Duration::from_secs(240));
        assert_eq!(usage_totals_backoff(50), USAGE_TOTALS_RETRY_CAP);
        assert!(!is_best_effort_kind(SessionEventKind::UsageTotals.as_str()));
        assert!(!is_lifecycle_kind(SessionEventKind::UsageTotals.as_str()));
    }

    /// The wire mapping: the row reaches `POST /coord/sessions/{csid}/usage`
    /// keyed on the CLAUDE CODE session id, not the outbox lane, and only the
    /// newest pending row of a session is sent — older ones are superseded.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn usage_totals_posts_the_newest_row_to_the_claude_session_usage_route() {
        let _amb = crate::test_env::isolated_ambient();
        let dir = tempfile::tempdir().unwrap();
        let outbox = build_outbox(dir.path());
        let (base, rec) = spawn_fake_coord().await;
        let coord = CoordSync::new_for_test(
            outbox.clone(),
            base,
            Duration::from_secs(3600),
            Duration::from_secs(3600),
        );
        let machine = Uuid::new_v4();
        let lane = Uuid::new_v4();
        let csid = Uuid::new_v4();
        for out in [5, 9, 12] {
            outbox
                .record(
                    machine,
                    lane,
                    SessionEventKind::UsageTotals,
                    usage_payload(csid, out),
                )
                .unwrap();
        }
        let mut state = DrainState::default();
        drain_tick(&coord.inner, &mut state).await;

        let g = rec.lock().await;
        assert_eq!(g.usage_attempts, 1, "superseded rows are never sent");
        assert_eq!(g.usage_posts.len(), 1);
        let (path_id, body) = &g.usage_posts[0];
        assert_eq!(*path_id, csid, "the path key is the Claude Code session id");
        assert_ne!(*path_id, lane);
        assert_eq!(body["models"][0]["output_tokens"], json!(12));
        assert!(body.get("tenant_id").is_none());
        drop(g);
        assert!(outbox.pending().unwrap().is_empty(), "all three rows ACKed");
    }

    /// A 503 (coord's usage table not migrated) keeps the row pending on its
    /// own backoff — not dropped, not retried every tick — and never blocks
    /// the same session's other rows.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn usage_totals_503_is_retried_on_backoff_without_blocking_the_session() {
        let _amb = crate::test_env::isolated_ambient();
        let dir = tempfile::tempdir().unwrap();
        let outbox = build_outbox(dir.path());
        let (base, rec) = spawn_fake_coord().await;
        rec.lock().await.usage_status = Some(503);
        let coord = CoordSync::new_for_test(
            outbox.clone(),
            base,
            Duration::from_secs(3600),
            Duration::from_secs(3600),
        );
        let machine = Uuid::new_v4();
        let lane = Uuid::new_v4();
        let csid = Uuid::new_v4();
        outbox
            .record(
                machine,
                lane,
                SessionEventKind::UsageTotals,
                usage_payload(csid, 1),
            )
            .unwrap();
        outbox
            .record(machine, lane, SessionEventKind::Heartbeat, json!({}))
            .unwrap();
        let mut state = DrainState::default();
        drain_tick(&coord.inner, &mut state).await;
        {
            let g = rec.lock().await;
            assert_eq!(g.usage_attempts, 1);
            assert_eq!(g.patches.len(), 1, "the heartbeat behind it still went out");
        }
        let pending = outbox.pending().unwrap();
        assert_eq!(pending.len(), 1, "the usage row is kept, not dropped");
        assert_eq!(pending[0].event_kind, "usage_totals");
        assert!(
            !state.retry.contains_key(&lane),
            "the session is not blocked"
        );
        assert!(state.quarantined.is_empty());

        // Inside its backoff: the next tick does not ask again — not even for
        // a newer row that supersedes it (it inherits the backoff).
        drain_tick(&coord.inner, &mut state).await;
        outbox
            .record(
                machine,
                lane,
                SessionEventKind::UsageTotals,
                usage_payload(csid, 2),
            )
            .unwrap();
        drain_tick(&coord.inner, &mut state).await;
        assert_eq!(rec.lock().await.usage_attempts, 1, "no tight loop");
        assert_eq!(
            outbox.pending().unwrap().len(),
            1,
            "the older row was superseded"
        );

        // Backoff elapsed and coord migrated: delivered.
        rec.lock().await.usage_status = None;
        for r in state.usage_retry.values_mut() {
            r.next_attempt_at = Instant::now();
        }
        drain_tick(&coord.inner, &mut state).await;
        {
            let g = rec.lock().await;
            assert_eq!(g.usage_posts.len(), 1);
            assert_eq!(g.usage_posts[0].1["models"][0]["output_tokens"], json!(2));
        }
        assert!(outbox.pending().unwrap().is_empty());
        assert!(state.usage_retry.is_empty());
    }

    /// A coord without the usage route (404) ACK-drops the row quietly — the
    /// next row re-sends the cumulative totals.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn usage_totals_404_is_ack_dropped() {
        let _amb = crate::test_env::isolated_ambient();
        let dir = tempfile::tempdir().unwrap();
        let outbox = build_outbox(dir.path());
        let (base, rec) = spawn_fake_coord().await;
        rec.lock().await.usage_status = Some(404);
        let coord = CoordSync::new_for_test(
            outbox.clone(),
            base,
            Duration::from_secs(3600),
            Duration::from_secs(3600),
        );
        outbox
            .record(
                Uuid::new_v4(),
                Uuid::new_v4(),
                SessionEventKind::UsageTotals,
                usage_payload(Uuid::new_v4(), 1),
            )
            .unwrap();
        let mut state = DrainState::default();
        drain_tick(&coord.inner, &mut state).await;
        assert_eq!(rec.lock().await.usage_attempts, 1);
        assert!(outbox.pending().unwrap().is_empty());
        assert!(state.usage_retry.is_empty());
    }

    /// N1: only a 404 (coord does not know the session yet) asks for a
    /// re-send; a 400/405/422 refusal is dropped and never re-sent.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn usage_totals_only_a_404_requests_a_resend() {
        let _amb = crate::test_env::isolated_ambient();
        let dir = tempfile::tempdir().unwrap();
        let outbox = build_outbox(dir.path());
        let (base, rec) = spawn_fake_coord().await;
        let coord = CoordSync::new_for_test(
            outbox.clone(),
            base,
            Duration::from_secs(3600),
            Duration::from_secs(3600),
        );
        let mut state = DrainState::default();
        let mut by_status = Vec::new();
        for code in [404u16, 400, 405, 422] {
            rec.lock().await.usage_status = Some(code);
            let csid = Uuid::new_v4();
            outbox
                .record(
                    Uuid::new_v4(),
                    Uuid::new_v4(),
                    SessionEventKind::UsageTotals,
                    usage_payload(csid, 1),
                )
                .unwrap();
            drain_tick(&coord.inner, &mut state).await;
            assert!(outbox.pending().unwrap().is_empty(), "{code}: ACK-dropped");
            by_status.push((code, csid.to_string()));
        }
        // Other tests share the process-wide queue: assert on these ids only.
        let queued = take_usage_resend_requests();
        for (code, csid) in by_status {
            assert_eq!(queued.contains(&csid), code == 404, "status {code}");
        }
    }

    /// The best-effort posture covers the two closeout kinds as well as helper
    /// tasks — and does NOT cover session lifecycle events, which must break
    /// the batch so their seq order survives a reconnect.
    #[test]
    fn best_effort_posture_covers_the_closeout_kinds() {
        for kind in [
            SessionEventKind::HelperTaskCreated,
            SessionEventKind::GateRegistration,
            SessionEventKind::FindingPosted,
            SessionEventKind::OperatorTouch,
            SessionEventKind::OperatorInput,
            SessionEventKind::OperatorTouchClose,
        ] {
            assert!(is_best_effort_kind(kind.as_str()), "{kind:?}");
        }
        for kind in [
            SessionEventKind::Started,
            SessionEventKind::Heartbeat,
            SessionEventKind::Closed,
            SessionEventKind::StateChange,
            SessionEventKind::OutputChunk,
            // Coord counts a close by the order in which these arrive.
            SessionEventKind::LifecycleEvent,
        ] {
            assert!(!is_best_effort_kind(kind.as_str()), "{kind:?}");
        }
        // The one record of a claim-error consume: never budget-dropped.
        assert!(!is_best_effort_kind("gate_continuation_outcome"));
    }

    /// Source guard for the boot path's coord-sync spawn block in `main.rs`
    /// (plan `2026-11-20-coord-native-sessions-phase-9-reverified-cleanup`
    /// Phase 2). `.setup()` cannot be driven from a unit test (it needs a live
    /// Tauri app), so this reads source text and fails on either of two
    /// edits: any change to the pinned set of `start_*` calls in that block,
    /// or any builder of a tenant-policy URL anywhere in `src`. The last one,
    /// the transcript-sync licence read in `transcript_autobind.rs`, was
    /// removed on main by plan
    /// `2026-11-26-the-transcript-adoption-licence-reads-a-tenant-policy-field-coord-retired-so-no-transcript-binds`,
    /// so the runner reads `/tenant-policy` nowhere and a revived poll is a
    /// new builder (plan
    /// `2026-12-02-boot-path-tenant-policy-census-is-stale-against-main`).
    /// Comment lines are skipped in both scans, so prose that names a loop or
    /// spells the URL cannot trip (or satisfy) it. Known blind spots of the
    /// line scan: the needle inside a `/* */` block still counts (a false
    /// red), and a URL split across `concat!`/`format!` pieces does not (a
    /// false green). Do not re-add an allow-list entry here: a new reader of
    /// `/tenant-policy` is exactly what this guard exists to catch.
    #[test]
    fn the_boot_path_registers_no_tenant_policy_flag_poll() {
        let main_src = include_str!("../main.rs");
        let anchor = "let loop_registry = registry.clone();";
        assert_eq!(
            main_src.matches(anchor).count(),
            1,
            "the coord-sync loop spawn block must be unique in main.rs"
        );
        let (_, after) = main_src.split_once(anchor).unwrap();
        let block = after
            .split_once("app.manage(registry);")
            .expect("the spawn block ends before the registry is managed")
            .0;
        let mut started: Vec<&str> = block
            .lines()
            .filter(|line| !line.trim_start().starts_with("//"))
            .flat_map(|line| line.split(|c: char| !(c.is_ascii_alphanumeric() || c == '_')))
            .filter(|ident| ident.starts_with("start_"))
            .collect();
        started.sort_unstable();
        assert_eq!(
            started,
            [
                "start_drain_task",
                "start_heartbeat_task",
                "start_poll_task",
                "start_poll_task",
                "start_receiver_task",
            ],
            "the boot path's coord-sync spawn block started an unexpected set of loops"
        );

        // Assembled so this test's own source does not match.
        let needle = format!("{}-policy", "/tenant");
        let root = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("src");
        let mut builders = Vec::new();
        let mut stack = vec![root.clone()];
        while let Some(dir) = stack.pop() {
            for entry in std::fs::read_dir(&dir).unwrap().flatten() {
                let path = entry.path();
                if path.is_dir() {
                    stack.push(path);
                } else if path.extension().is_some_and(|e| e == "rs")
                    && std::fs::read_to_string(&path)
                        .map(|s| {
                            s.lines().any(|line| {
                                !line.trim_start().starts_with("//") && line.contains(&needle)
                            })
                        })
                        .unwrap_or(false)
                {
                    let rel = path.strip_prefix(&root).unwrap().to_string_lossy();
                    builders.push(rel.replace('\\', "/"));
                }
            }
        }
        builders.sort();
        assert_eq!(
            builders,
            Vec::<String>::new(),
            "no runner source may build a tenant-policy URL"
        );
    }

    /// A device JWT of the shape coord issues — the `tenant_id` claim plus a
    /// live `exp`, which is what `slot_jwt_is_usable` requires for a slot to
    /// be a HIT rather than `PresentButDead`.
    fn device_jwt_for(tenant: &Uuid) -> String {
        use base64::Engine as _;
        let header = base64::engine::general_purpose::URL_SAFE_NO_PAD
            .encode(br#"{"alg":"none","typ":"JWT"}"#);
        let exp = chrono::Utc::now().timestamp() + 3 * 60 * 60;
        let payload = base64::engine::general_purpose::URL_SAFE_NO_PAD
            .encode(format!(r#"{{"tenant_id":"{tenant}","exp":{exp}}}"#).as_bytes());
        format!("{header}.{payload}.sig")
    }

    // ── Plan 2026-10-23-a-hookless-resume-…: the re-key seam against coord ──

    mod coord_rekeys {
        use super::*;
        use crate::session::coord_identity::{
            apply_reconcile_tick, confirm_for_session, rekey_rung2_binds, RekeyOutcome,
            RekeySource, SourceCounts,
        };
        use crate::session::reconcile::{
            run_reconcile, BindOrigin, LivePty, PrescannedTranscriptIndex, ReconcileAction,
            TranscriptCandidate, TranscriptIndex,
        };
        use crate::session::session_lifecycle_store::SessionLifecycleStore;
        use crate::session::ResumePin;

        const PIN: &str = "2711c738-0000-4000-8000-000000000001";
        const LIVE: &str = "44348633-0000-4000-8000-000000000002";
        const PREV_BOOT: &str = "3c37caf2-0000-4000-8000-000000000003";

        fn rung2(terminal: &str, id: &str) -> Vec<ReconcileAction> {
            vec![ReconcileAction::Bind {
                terminal_id: terminal.into(),
                session_id: id.into(),
                config_dir: String::new(),
                origin: BindOrigin::Authoritative,
                confirmed: false,
            }]
        }

        fn rekey_rows(outbox: &OutboxWriter, session: Uuid) -> Vec<JsonValue> {
            outbox
                .pending()
                .unwrap()
                .into_iter()
                .filter(|r| {
                    r.session_id == session
                        && r.event_kind == "state_change"
                        && r.payload.get("claude_code_session_id").is_some()
                })
                .map(|r| r.payload)
                .collect()
        }

        fn local_id(reg: &SessionRegistry, id: Uuid) -> Option<String> {
            reg.describe_by_id(id).unwrap().claude_code_session_id
        }

        async fn harness() -> (
            Arc<SessionRegistry>,
            CoordSync,
            Arc<OutboxWriter>,
            Arc<TokMutex<CoordRecorder>>,
            tempfile::TempDir,
        ) {
            let dir = tempfile::tempdir().unwrap();
            let outbox = build_outbox(dir.path());
            let (base, rec) = spawn_fake_coord().await;
            let coord = CoordSync::new_for_test(
                outbox.clone(),
                base,
                Duration::from_secs(3600),
                Duration::from_secs(3600),
            );
            let reg = build_registry(coord.clone());
            (reg, coord, outbox, rec, dir)
        }

        /// A transcript for `id` on disk, which is what makes a rung-2 bind
        /// CONFIRMED, and so one-shot: the next pass answers `LeaveAlone`.
        struct TranscriptOnDisk(&'static str);
        impl TranscriptIndex for TranscriptOnDisk {
            fn candidates_for(&self, _working_dir: &str) -> Vec<TranscriptCandidate> {
                vec![TranscriptCandidate {
                    session_id: self.0.to_string(),
                    config_dir: "/config".into(),
                    started_at_unix: Some(1_000),
                }]
            }
            fn transcript_exists(&self, _session_id: &str, _working_dir: Option<&str>) -> bool {
                true
            }
        }

        fn live_pane() -> Vec<LivePty> {
            vec![LivePty {
                terminal_id: "pane-1".into(),
                pid: Some(1),
                working_dir: "/repo".into(),
                page_id: "p".into(),
                title: "t".into(),
                ai_pid: Some(31524),
                ai_start_unix: Some(1_000),
            }]
        }

        fn coord_rekey_patches(g: &CoordRecorder, row: Uuid) -> usize {
            g.patches
                .iter()
                .filter(|(id, b)| *id == row && b.get("claude_code_session_id").is_some())
                .count()
        }

        /// 409 `harness_session_already_bound` → `refused` +1 (never `landed`),
        /// the row leaves the queue, the next tick restores the local id and
        /// HOLDS the pair (no re-queue while the hold runs); once the hold ends
        /// and the competing row has lapsed, the retry's 2xx gives `landed` +1
        /// and the tick after that queues nothing.
        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn a_refused_rekey_is_counted_restored_held_and_lands_after_the_hold() {
            let _amb = crate::test_env::isolated_ambient();
            let (reg, coord, outbox, rec, _dir) = harness().await;
            rec.lock().await.rekey_conflict_ids = vec![LIVE.to_string()];
            let row = reg
                .register_external_with_lineage(make_test_intent(), None, Some(PIN.into()))
                .unwrap();
            let lookup = |t: &str| (t == "t1").then_some(row);

            let tick1 = apply_reconcile_tick(&reg, &rung2("t1", LIVE), lookup);
            assert_eq!(tick1, vec![("t1".to_string(), RekeyOutcome::Queued)]);
            coord.drain_once_for_test().await;

            let ledger = coord.rekeys();
            assert_eq!(
                ledger.counts(RekeySource::Rung2),
                SourceCounts {
                    queued: 1,
                    refused: 1,
                    ..SourceCounts::default()
                }
            );
            assert!(
                outbox.pending().unwrap().is_empty(),
                "a refusal is never left queued"
            );
            assert_eq!(ledger.last_landed(row), None);

            // Next tick: restored to what coord holds, and the same evidence
            // is held, not re-queued.
            let tick2 = apply_reconcile_tick(&reg, &rung2("t1", LIVE), lookup);
            assert_eq!(
                tick2,
                vec![("t1".to_string(), RekeyOutcome::BoundElsewhere)]
            );
            assert!(rekey_rows(&outbox, row).is_empty(), "held, not re-sent");
            assert_eq!(local_id(&reg, row).as_deref(), Some(PIN));

            // The hold ends and the competing row has lapsed: coord accepts.
            ledger.end_cooldowns_for_test();
            rec.lock().await.rekey_conflict_ids.clear();
            let tick3 = apply_reconcile_tick(&reg, &rung2("t1", LIVE), lookup);
            assert_eq!(tick3, vec![("t1".to_string(), RekeyOutcome::Queued)]);
            let rows = rekey_rows(&outbox, row);
            assert_eq!(rows.len(), 1, "one re-key per tick: {rows:?}");
            assert_eq!(
                rows[0]["rekey_previous"],
                json!(PIN),
                "local id restored before the re-queue"
            );
            coord.drain_once_for_test().await;
            assert_eq!(
                ledger.counts(RekeySource::Rung2),
                SourceCounts {
                    queued: 2,
                    landed: 1,
                    refused: 1,
                    rejected: 0,
                }
            );
            assert_eq!(ledger.last_landed(row).as_deref(), Some(LIVE));

            let tick4 = apply_reconcile_tick(&reg, &rung2("t1", LIVE), lookup);
            assert_eq!(
                tick4,
                vec![("t1".to_string(), RekeyOutcome::AlreadyCurrent)]
            );
            assert!(rekey_rows(&outbox, row).is_empty());
        }

        /// A refused HOOK re-key has no per-tick evidence to re-supply it, so
        /// the settle step keeps it: held (deferred) while the hold runs, and
        /// re-queued by the tick once the hold ends.
        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn a_refused_hook_rekey_is_requeued_once_its_hold_ends() {
            let _amb = crate::test_env::isolated_ambient();
            let (reg, coord, outbox, rec, _dir) = harness().await;
            rec.lock().await.rekey_conflict_ids = vec![LIVE.to_string()];
            let row = reg
                .register_external_with_lineage(make_test_intent(), None, Some(PIN.into()))
                .unwrap();
            assert_eq!(
                confirm_for_session(&reg, row, LIVE, RekeySource::Hook),
                RekeyOutcome::Queued
            );
            coord.drain_once_for_test().await;
            assert_eq!(coord.rekeys().counts(RekeySource::Hook).refused, 1);

            apply_reconcile_tick(&reg, &[], |_| None);
            assert!(rekey_rows(&outbox, row).is_empty(), "held, not re-sent");
            // Not restored to the register-time pin: the hook named the id the
            // process runs NOW, and nothing running-observed ever landed the
            // pin (`restore_target`).
            assert_eq!(local_id(&reg, row), None);
            apply_reconcile_tick(&reg, &[], |_| None);
            assert!(rekey_rows(&outbox, row).is_empty(), "still held");

            coord.rekeys().end_cooldowns_for_test();
            apply_reconcile_tick(&reg, &[], |_| None);
            let rows = rekey_rows(&outbox, row);
            assert_eq!(rows.len(), 1, "{rows:?}");
            assert_eq!(rows[0]["claude_code_session_id"], json!(LIVE));
            assert_eq!(rows[0]["rekey_source"], json!("hook"));
            assert_eq!(rows[0]["rekey_previous"], JsonValue::Null);
            assert_eq!(local_id(&reg, row).as_deref(), Some(LIVE));
        }

        /// A plain-state 409 (row gone / already in target state) stays the
        /// idempotent `Acked`. A re-key 409 carrying any OTHER code keeps the ack
        /// too, but coord did not apply it, so the ledger hears `rejected`.
        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn a_plain_state_409_stays_acked() {
            let _amb = crate::test_env::isolated_ambient();
            let (_reg, coord, outbox, rec, _dir) = harness().await;
            rec.lock().await.patch_status = Some(409);
            let s = Uuid::new_v4();
            let plain = outbox
                .record(
                    Uuid::new_v4(),
                    s,
                    SessionEventKind::StateChange,
                    json!({"id": s, "state": "active"}),
                )
                .unwrap();
            assert!(matches!(
                push_record(&coord.inner, &plain).await,
                PushOutcome::Acked
            ));
            let other_code = outbox
                .record(
                    Uuid::new_v4(),
                    s,
                    SessionEventKind::StateChange,
                    json!({"id": s, "claude_code_session_id": LIVE, "rekey_source": "rung2"}),
                )
                .unwrap();
            assert!(matches!(
                push_record(&coord.inner, &other_code).await,
                PushOutcome::Acked
            ));
            assert_eq!(
                coord.rekeys().counts(RekeySource::Rung2),
                SourceCounts {
                    rejected: 1,
                    ..SourceCounts::default()
                }
            );
        }

        /// Any other 4xx voids a re-key without a 409: `rejected` +1 (never
        /// `landed`), the record goes back to what coord holds, and the next tick
        /// re-queues it, so the id does not read "already current" for good.
        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn a_rejected_rekey_is_restored_and_requeued_until_it_lands() {
            let _amb = crate::test_env::isolated_ambient();
            let (reg, coord, outbox, rec, _dir) = harness().await;
            rec.lock().await.patch_status = Some(403);
            let row = reg
                .register_external_with_lineage(make_test_intent(), None, Some(PIN.into()))
                .unwrap();
            assert_eq!(
                confirm_for_session(&reg, row, LIVE, RekeySource::Hook),
                RekeyOutcome::Queued
            );
            coord.drain_once_for_test().await;
            assert_eq!(
                coord.rekeys().counts(RekeySource::Hook),
                SourceCounts {
                    queued: 1,
                    rejected: 1,
                    ..SourceCounts::default()
                }
            );
            assert!(outbox.pending().unwrap().is_empty());

            apply_reconcile_tick(&reg, &[], |_| None);
            let rows = rekey_rows(&outbox, row);
            assert_eq!(rows.len(), 1, "{rows:?}");
            // Restored to no id, not the unconfirmed register-time pin.
            assert_eq!(rows[0]["rekey_previous"], JsonValue::Null);

            rec.lock().await.patch_status = None;
            coord.drain_once_for_test().await;
            assert_eq!(coord.rekeys().counts(RekeySource::Hook).landed, 1);
            assert_eq!(coord.rekeys().last_landed(row).as_deref(), Some(LIVE));
        }

        /// Through the seam and the tick: once coord has rejected an id
        /// `REJECTED_RETRY_LIMIT` times, a tick during the cooldown queues
        /// nothing (the evidence is deferred), and the first tick after the
        /// cooldown re-queues the deferred evidence, which then lands.
        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn a_rejected_rekey_waits_out_its_cooldown_then_lands() {
            use crate::session::coord_identity::REJECTED_RETRY_LIMIT;
            let _amb = crate::test_env::isolated_ambient();
            let (reg, coord, outbox, rec, _dir) = harness().await;
            rec.lock().await.patch_status = Some(403);
            let row = reg
                .register_external_with_lineage(make_test_intent(), None, Some(PIN.into()))
                .unwrap();
            assert_eq!(
                confirm_for_session(&reg, row, LIVE, RekeySource::Hook),
                RekeyOutcome::Queued
            );
            coord.drain_once_for_test().await;
            for _ in 1..REJECTED_RETRY_LIMIT {
                apply_reconcile_tick(&reg, &[], |_| None);
                assert_eq!(rekey_rows(&outbox, row).len(), 1);
                coord.drain_once_for_test().await;
            }
            assert_eq!(
                coord.rekeys().counts(RekeySource::Hook).rejected,
                u64::from(REJECTED_RETRY_LIMIT)
            );

            // In the cooldown: the tick's retry is deferred and queues nothing.
            apply_reconcile_tick(&reg, &[], |_| None);
            assert!(rekey_rows(&outbox, row).is_empty());
            assert_eq!(local_id(&reg, row), None);
            assert_eq!(
                confirm_for_session(&reg, row, LIVE, RekeySource::Hook),
                RekeyOutcome::CoolingDown
            );
            apply_reconcile_tick(&reg, &[], |_| None);
            assert!(rekey_rows(&outbox, row).is_empty());
            assert_eq!(
                coord.rekeys().counts(RekeySource::Hook).queued,
                u64::from(REJECTED_RETRY_LIMIT)
            );

            // The cooldown ends: the deferred evidence is the only retry left.
            coord.rekeys().end_cooldowns_for_test();
            rec.lock().await.patch_status = None;
            apply_reconcile_tick(&reg, &[], |_| None);
            let rows = rekey_rows(&outbox, row);
            assert_eq!(rows.len(), 1, "{rows:?}");
            assert_eq!(rows[0]["claude_code_session_id"], json!(LIVE));
            coord.drain_once_for_test().await;
            assert_eq!(coord.rekeys().counts(RekeySource::Hook).landed, 1);
            assert_eq!(coord.rekeys().last_landed(row).as_deref(), Some(LIVE));
        }

        /// A refusal on a session that has since closed restores the record and
        /// queues nothing: there is no re-key to chase behind a `closed` row.
        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn a_refused_rekey_is_not_retried_on_a_closed_session() {
            let _amb = crate::test_env::isolated_ambient();
            let (reg, coord, outbox, rec, _dir) = harness().await;
            rec.lock().await.rekey_conflict_ids = vec![LIVE.to_string()];
            let row = reg
                .register_external_with_lineage(make_test_intent(), None, Some(PIN.into()))
                .unwrap();
            confirm_for_session(&reg, row, LIVE, RekeySource::Hook);
            coord.drain_once_for_test().await;
            assert_eq!(coord.rekeys().counts(RekeySource::Hook).refused, 1);

            reg.close_by_id(row).unwrap();
            apply_reconcile_tick(&reg, &[], |_| None);
            assert!(rekey_rows(&outbox, row).is_empty());
            assert_eq!(local_id(&reg, row), None);
        }

        /// A tick that has both a refusal to retry and newer evidence for the
        /// same row sends only the newer evidence.
        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn a_tick_queues_one_rekey_per_row_and_newer_evidence_wins() {
            let _amb = crate::test_env::isolated_ambient();
            let (reg, coord, outbox, rec, _dir) = harness().await;
            rec.lock().await.rekey_conflict_ids = vec![LIVE.to_string()];
            let row = reg
                .register_external_with_lineage(make_test_intent(), None, Some(PIN.into()))
                .unwrap();
            confirm_for_session(&reg, row, LIVE, RekeySource::Hook);
            coord.drain_once_for_test().await;

            let tick = apply_reconcile_tick(&reg, &rung2("t1", PREV_BOOT), |t| {
                (t == "t1").then_some(row)
            });
            assert_eq!(tick, vec![("t1".to_string(), RekeyOutcome::Queued)]);
            let rows = rekey_rows(&outbox, row);
            assert_eq!(rows.len(), 1, "{rows:?}");
            assert_eq!(rows[0]["claude_code_session_id"], json!(PREV_BOOT));
        }

        /// Phase 2: a `Found` resume of a persisted row last keyed X queues the
        /// re-activation and THEN its own re-key to the pane's CONFIRMED pin P; the probe
        /// body stays `{state, heartbeat}`; the re-key lands on drain.
        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn a_found_resume_rekeys_the_row_to_the_panes_pin() {
            let _amb = crate::test_env::isolated_ambient();
            let (reg, coord, outbox, rec, _dir) = harness().await;
            let persisted = Uuid::new_v4();
            let resumed = reg
                .resume_external(
                    persisted,
                    make_test_intent(),
                    Some(ResumePin::Confirmed(LIVE.into())),
                )
                .await
                .unwrap();
            assert_eq!(resumed, persisted);

            {
                let g = rec.lock().await;
                assert_eq!(g.patches.len(), 1, "only the probe so far");
                assert_eq!(
                    g.patches[0].1,
                    json!({"state": "active", "heartbeat": true})
                );
            }
            let pending: Vec<JsonValue> = outbox
                .pending()
                .unwrap()
                .into_iter()
                .filter(|r| r.session_id == persisted)
                .map(|r| r.payload)
                .collect();
            assert_eq!(pending.len(), 2, "{pending:?}");
            assert_eq!(pending[0]["state"], json!("active"));
            assert!(pending[0].get("claude_code_session_id").is_none());
            assert_eq!(pending[1]["claude_code_session_id"], json!(LIVE));
            assert_eq!(pending[1]["rekey_source"], json!("r2_resume"));
            assert_eq!(coord.rekeys().counts(RekeySource::R2Resume).queued, 1);
            assert_eq!(local_id(&reg, persisted).as_deref(), Some(LIVE));

            coord.drain_once_for_test().await;
            let g = rec.lock().await;
            assert_eq!(
                g.patches.last().unwrap().1,
                json!({"claude_code_session_id": LIVE, "heartbeat": true})
            );
            drop(g);
            assert_eq!(coord.rekeys().counts(RekeySource::R2Resume).landed, 1);
        }

        /// 2026-12-12 (terminals `5c76baf4` / `ab3dddf7`): a `Found` resume
        /// whose pin is UNCONFIRMED — a shell pane the restore then types
        /// `claude --resume <id>` into — re-activates the row but queues NO
        /// re-key to the pin: the harness runs `<id>`, and the pin is a phantom
        /// the lifecycle store evicts. The row's re-key is left to the hook /
        /// provider registry, which name the id the harness runs.
        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn a_found_resume_never_rekeys_the_row_to_an_unconfirmed_pin() {
            let _amb = crate::test_env::isolated_ambient();
            let (reg, coord, outbox, _rec, _dir) = harness().await;
            let persisted = Uuid::new_v4();
            let resumed = reg
                .resume_external(
                    persisted,
                    make_test_intent(),
                    Some(ResumePin::Unconfirmed(PIN.into())),
                )
                .await
                .unwrap();
            assert_eq!(resumed, persisted);
            assert!(rekey_rows(&outbox, persisted).is_empty());
            assert_eq!(coord.rekeys().counts(RekeySource::R2Resume).queued, 0);
            assert_ne!(local_id(&reg, persisted).as_deref(), Some(PIN));

            // The harness's own evidence (the resumed id) is what re-keys it.
            assert_eq!(
                confirm_for_session(&reg, persisted, LIVE, RekeySource::ProviderRegistry),
                RekeyOutcome::Queued
            );
            let rows = rekey_rows(&outbox, persisted);
            assert_eq!(rows.len(), 1, "{rows:?}");
            assert_eq!(rows[0]["claude_code_session_id"], json!(LIVE));
        }

        /// Phase 2: the 404 fallback's fresh `Started` row carries the pin, so
        /// no second re-key is queued.
        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn a_not_found_resume_registers_fresh_with_the_pin() {
            let _amb = crate::test_env::isolated_ambient();
            let (reg, coord, outbox, rec, _dir) = harness().await;
            rec.lock().await.patch_returns_404 = true;
            let gone = Uuid::new_v4();
            let fresh = reg
                .resume_external(
                    gone,
                    make_test_intent(),
                    Some(ResumePin::Unconfirmed(PREV_BOOT.into())),
                )
                .await
                .unwrap();
            assert_ne!(fresh, gone);
            let pending = outbox.pending().unwrap();
            let started = pending
                .iter()
                .find(|r| r.session_id == fresh && r.event_kind == "started")
                .expect("started row");
            assert_eq!(started.payload["claude_code_session_id"], json!(PREV_BOOT));
            assert!(rekey_rows(&outbox, fresh).is_empty());
            assert_eq!(coord.rekeys().counts(RekeySource::R2Resume).queued, 0);
        }

        /// Phase 2: with coord unreachable the resume is optimistic and still
        /// queues the `r2_resume` re-key to a CONFIRMED pin.
        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn an_unreachable_resume_probe_still_queues_the_rekey() {
            let _amb = crate::test_env::isolated_ambient();
            let dir = tempfile::tempdir().unwrap();
            let outbox = build_outbox(dir.path());
            let coord = CoordSync::new_for_test(
                outbox.clone(),
                "http://127.0.0.1:1".to_string(),
                Duration::from_millis(50),
                Duration::from_secs(10),
            );
            let reg = build_registry(coord.clone());
            let persisted = Uuid::new_v4();
            let resumed = reg
                .resume_external(
                    persisted,
                    make_test_intent(),
                    Some(ResumePin::Confirmed(LIVE.into())),
                )
                .await
                .unwrap();
            assert_eq!(resumed, persisted);
            let rows = rekey_rows(&outbox, persisted);
            assert_eq!(rows.len(), 1, "{rows:?}");
            assert_eq!(rows[0]["rekey_source"], json!("r2_resume"));
            assert_eq!(coord.rekeys().counts(RekeySource::R2Resume).queued, 1);
            assert_eq!(local_id(&reg, persisted).as_deref(), Some(LIVE));
        }

        /// Phase 2: a probe coord REFUSED (401/403) resumes optimistically and
        /// still queues the `r2_resume` re-key to a CONFIRMED pin.
        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn a_refused_resume_probe_still_queues_the_rekey() {
            let _amb = crate::test_env::isolated_ambient();
            let (reg, coord, outbox, rec, _dir) = harness().await;
            rec.lock().await.patch_status = Some(401);
            let persisted = Uuid::new_v4();
            reg.resume_external(
                persisted,
                make_test_intent(),
                Some(ResumePin::Confirmed(LIVE.into())),
            )
            .await
            .unwrap();
            let rows = rekey_rows(&outbox, persisted);
            assert_eq!(rows.len(), 1, "{rows:?}");
            assert_eq!(rows[0]["rekey_source"], json!("r2_resume"));
            assert_eq!(coord.rekeys().counts(RekeySource::R2Resume).queued, 1);
        }

        /// ARMING: drive the tick composition end to end — a live PTY whose
        /// claude argv names LIVE (rung 2), its pane row registered under the
        /// stale pin — and assert on the PATCH coord received and on the
        /// counted outcome, not on the seam's return value.
        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn arming_the_tick_composition_lands_a_rung2_rekey_in_coord() {
            let _amb = crate::test_env::isolated_ambient();
            let (reg, coord, _outbox, rec, dir) = harness().await;
            let store = SessionLifecycleStore::open(dir.path().join("s.json")).unwrap();
            let row = reg
                .register_external_with_lineage(make_test_intent(), None, Some(PIN.into()))
                .unwrap();
            let live = vec![LivePty {
                terminal_id: "pane-1".into(),
                pid: Some(1),
                working_dir: "/repo".into(),
                page_id: "p".into(),
                title: "t".into(),
                ai_pid: Some(31524),
                ai_start_unix: Some(1_000),
            }];
            let cmdlines: HashMap<u32, String> = [(31524u32, LIVE.to_string())].into();
            let actions = run_reconcile(
                &store,
                &live,
                &crate::process_capture::process_tree::ProcessSnapshot::default(),
                &PrescannedTranscriptIndex::default(),
                &cmdlines,
            );
            apply_reconcile_tick(&reg, &actions, |t| (t == "pane-1").then_some(row));
            coord.drain_once_for_test().await;

            {
                let g = rec.lock().await;
                let rekeys: Vec<&JsonValue> = g
                    .patches
                    .iter()
                    .filter(|(id, b)| *id == row && b.get("claude_code_session_id").is_some())
                    .map(|(_, b)| b)
                    .collect();
                assert_eq!(
                    rekeys,
                    vec![&json!({"claude_code_session_id": LIVE, "heartbeat": true})],
                    "coord must receive exactly one re-key PATCH, with no runner-only fields"
                );
            }
            assert_eq!(coord.rekeys().counts(RekeySource::Rung2).landed, 1);
            assert_eq!(coord.rekeys().last_landed(row).as_deref(), Some(LIVE));

            // The next tick (the lifecycle record is still unconfirmed, so the
            // pass re-emits the rung-2 bind) sends nothing more.
            let again = run_reconcile(
                &store,
                &live,
                &crate::process_capture::process_tree::ProcessSnapshot::default(),
                &PrescannedTranscriptIndex::default(),
                &cmdlines,
            );
            apply_reconcile_tick(&reg, &again, |t| (t == "pane-1").then_some(row));
            coord.drain_once_for_test().await;
            let n = rec
                .lock()
                .await
                .patches
                .iter()
                .filter(|(id, b)| *id == row && b.get("claude_code_session_id").is_some())
                .count();
            assert_eq!(n, 1, "no second re-key PATCH");
        }

        /// ARMING (Phase 1b): the tick composition with the provider-registry
        /// source. A live PTY whose argv names LIVE (rung 2) but whose provider
        /// file — read from disk through the real validity rule — says the
        /// process now runs PREV_BOOT. Asserts on the PATCH coord received and
        /// on the counted `provider_registry` outcome.
        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn arming_the_tick_composition_lands_a_provider_registry_rekey_in_coord() {
            use crate::session::coord_identity::apply_reconcile_tick_with;
            use crate::session::reconcile::compute_provider_rows_blocking;
            let _amb = crate::test_env::isolated_ambient();
            let (reg, coord, _outbox, rec, dir) = harness().await;
            let store = SessionLifecycleStore::open(dir.path().join("s.json")).unwrap();
            let row = reg
                .register_external_with_lineage(make_test_intent(), None, Some(PIN.into()))
                .unwrap();
            // The fake provider index: <cfg>/sessions/31524.json, win32 domain.
            let created: i64 = 1_790_000_000;
            let ft = ((created + 11_644_473_600) as u64) * 10_000_000;
            let cfg = tempfile::tempdir().unwrap();
            std::fs::create_dir_all(cfg.path().join("sessions")).unwrap();
            std::fs::write(
                cfg.path().join("sessions").join("31524.json"),
                format!(
                    r#"{{"pid":31524,"sessionId":"{PREV_BOOT}","procStart":"{ft}","pidDomain":"win32:{ft}","status":"idle"}}"#
                ),
            )
            .unwrap();
            let snap = crate::process_capture::process_tree::ProcessSnapshot {
                stale: false,
                parent_map: HashMap::from([(1, vec![31524])]),
                creation_times: HashMap::from([(31524, created)]),
                // A win32 row is compared with the exact FILETIME.
                creation_filetimes: HashMap::from([(31524, ft)]),
                ..Default::default()
            };
            let live = vec![LivePty {
                terminal_id: "pane-1".into(),
                pid: Some(1),
                working_dir: "/repo".into(),
                page_id: "p".into(),
                title: "t".into(),
                ai_pid: Some(31524),
                ai_start_unix: Some(created),
            }];
            let cmdlines: HashMap<u32, String> = [(31524u32, LIVE.to_string())].into();
            let tick = |store: &SessionLifecycleStore| {
                let rows = compute_provider_rows_blocking(
                    &live,
                    &crate::terminal::graceful_exit::PaneLook::image_only(&snap),
                    || vec![cfg.path().to_path_buf()],
                );
                let actions = run_reconcile(
                    store,
                    &live,
                    &snap,
                    &PrescannedTranscriptIndex::default(),
                    &cmdlines,
                );
                apply_reconcile_tick_with(&reg, &actions, &rows, |t| {
                    (t == "pane-1").then_some(row)
                });
            };
            tick(&store);
            coord.drain_once_for_test().await;
            {
                let g = rec.lock().await;
                let rekeys: Vec<&JsonValue> = g
                    .patches
                    .iter()
                    .filter(|(id, b)| *id == row && b.get("claude_code_session_id").is_some())
                    .map(|(_, b)| b)
                    .collect();
                assert_eq!(
                    rekeys,
                    vec![&json!({"claude_code_session_id": PREV_BOOT, "heartbeat": true})],
                    "coord must receive exactly one re-key PATCH, to the provider's id"
                );
            }
            assert_eq!(
                coord.rekeys().counts(RekeySource::ProviderRegistry).landed,
                1
            );
            assert_eq!(coord.rekeys().counts(RekeySource::Rung2).queued, 0);
            assert_eq!(coord.rekeys().last_landed(row).as_deref(), Some(PREV_BOOT));

            tick(&store);
            coord.drain_once_for_test().await;
            let n = rec
                .lock()
                .await
                .patches
                .iter()
                .filter(|(id, b)| *id == row && b.get("claude_code_session_id").is_some())
                .count();
            assert_eq!(n, 1, "no second re-key PATCH");
        }

        /// ARMING, the CONFIRMED arm: a transcript for the argv's id is on disk,
        /// so the first pass binds confirmed and every later pass answers
        /// `LeaveAlone`. No bind will ever re-supply the id, so a refusal has to
        /// be retried by the tick itself, or the row stays stale for the
        /// runner's life. Asserted on what coord received.
        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn arming_a_confirmed_rung2_rekey_refused_once_lands_when_the_conflict_clears() {
            let _amb = crate::test_env::isolated_ambient();
            let (reg, coord, _outbox, rec, dir) = harness().await;
            rec.lock().await.rekey_conflict_ids = vec![LIVE.to_string()];
            let store = SessionLifecycleStore::open(dir.path().join("s.json")).unwrap();
            let row = reg
                .register_external_with_lineage(make_test_intent(), None, Some(PIN.into()))
                .unwrap();
            let live = live_pane();
            let cmdlines: HashMap<u32, String> = [(31524u32, LIVE.to_string())].into();
            let index = TranscriptOnDisk(LIVE);
            let snapshot = crate::process_capture::process_tree::ProcessSnapshot::default();
            let lookup = |t: &str| (t == "pane-1").then_some(row);

            let first = run_reconcile(&store, &live, &snapshot, &index, &cmdlines);
            assert!(
                first.iter().any(|a| matches!(
                    a,
                    ReconcileAction::Bind {
                        confirmed: true,
                        ..
                    }
                )),
                "{first:?}"
            );
            apply_reconcile_tick(&reg, &first, lookup);
            coord.drain_once_for_test().await;
            assert_eq!(coord.rekeys().counts(RekeySource::Rung2).refused, 1);
            assert_eq!(coord_rekey_patches(&*rec.lock().await, row), 1);

            let second = run_reconcile(&store, &live, &snapshot, &index, &cmdlines);
            assert!(
                second
                    .iter()
                    .all(|a| matches!(a, ReconcileAction::LeaveAlone { .. })),
                "a confirmed record is never re-bound: {second:?}"
            );
            // The refusal is held: the tick restores the record and keeps the
            // evidence, but sends nothing while the hold runs.
            apply_reconcile_tick(&reg, &second, lookup);
            coord.drain_once_for_test().await;
            assert_eq!(coord.rekeys().counts(RekeySource::Rung2).refused, 1);
            assert_eq!(coord_rekey_patches(&*rec.lock().await, row), 1);

            coord.rekeys().end_cooldowns_for_test();
            rec.lock().await.rekey_conflict_ids.clear();
            apply_reconcile_tick(&reg, &second, lookup);
            coord.drain_once_for_test().await;
            assert_eq!(coord.rekeys().counts(RekeySource::Rung2).landed, 1);
            assert_eq!(coord.rekeys().last_landed(row).as_deref(), Some(LIVE));
            assert_eq!(
                rec.lock()
                    .await
                    .patches
                    .iter()
                    .rfind(|(id, b)| *id == row && b.get("claude_code_session_id").is_some())
                    .map(|(_, b)| b.clone()),
                Some(json!({"claude_code_session_id": LIVE, "heartbeat": true}))
            );

            apply_reconcile_tick(&reg, &second, lookup);
            coord.drain_once_for_test().await;
            assert_eq!(
                coord_rekey_patches(&*rec.lock().await, row),
                2,
                "nothing more once it landed"
            );
        }

        /// ARMING, the confirmed bind that arrives before the pane has a coord
        /// row (the boot pass, or the `resume_external` probe's window): it is
        /// spent on that tick, so the tick has to remember it.
        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn arming_a_confirmed_rung2_bind_before_the_row_exists_lands_once_it_does() {
            let _amb = crate::test_env::isolated_ambient();
            let (reg, coord, _outbox, rec, dir) = harness().await;
            let store = SessionLifecycleStore::open(dir.path().join("s.json")).unwrap();
            let row = reg
                .register_external_with_lineage(make_test_intent(), None, Some(PIN.into()))
                .unwrap();
            let live = live_pane();
            let cmdlines: HashMap<u32, String> = [(31524u32, LIVE.to_string())].into();
            let index = TranscriptOnDisk(LIVE);
            let snapshot = crate::process_capture::process_tree::ProcessSnapshot::default();

            let first = run_reconcile(&store, &live, &snapshot, &index, &cmdlines);
            let outcome = apply_reconcile_tick(&reg, &first, |_| None);
            assert_eq!(
                outcome,
                vec![("pane-1".to_string(), RekeyOutcome::NoCoordRow)]
            );

            let second = run_reconcile(&store, &live, &snapshot, &index, &cmdlines);
            apply_reconcile_tick(&reg, &second, |t| (t == "pane-1").then_some(row));
            coord.drain_once_for_test().await;
            assert_eq!(coord.rekeys().counts(RekeySource::Rung2).landed, 1);
            assert_eq!(coord_rekey_patches(&*rec.lock().await, row), 1);
        }
    }
}

/// The drain as the last line of the egress switches (plan
/// `2026-10-10-spec-front-end-phase-9-generic-boundary`, Phase 7): a queued
/// output chunk whose switch is off is ACKed and dropped without a single
/// request reaching coord. The transcript pair is transcript sync's registered
/// flow test (`crate::egress::FLOW_TESTS`).
#[cfg(test)]
pub(crate) mod egress_tests {
    use super::*;
    use crate::egress::test_support::{pin, ConnCounter};
    use crate::egress::{Flow, Level};

    /// One output-chunk record on `stream`, read back from a real outbox.
    fn chunk_record(dir: &std::path::Path, stream: &str) -> OutboxRecord {
        let outbox = OutboxWriter::open(dir.join("outbox.jsonl")).unwrap();
        outbox
            .record(
                Uuid::new_v4(),
                Uuid::new_v4(),
                SessionEventKind::OutputChunk,
                json!({"stream": stream, "chunk_offset": 0, "payload_b64": "aGVsbG8="}),
            )
            .unwrap();
        outbox.pending().unwrap().pop().expect("the record")
    }

    fn coord_at(dir: &std::path::Path, base: String) -> CoordSync {
        let outbox = Arc::new(OutboxWriter::open(dir.join("drain.jsonl")).unwrap());
        CoordSync::new_for_test(
            outbox,
            base,
            Duration::from_secs(60),
            Duration::from_secs(60),
        )
    }

    async fn drive(stream: &str, level: Level, flow: Flow) -> (bool, usize, u64) {
        let dir = tempfile::tempdir().unwrap();
        let counter = ConnCounter::start();
        let coord = coord_at(dir.path(), counter.http_base());
        let rec = chunk_record(dir.path(), stream);
        let _pin = pin(flow, level);
        let before = OUTPUT_CHUNKS_DROPPED_EGRESS_OFF.load(Ordering::Relaxed);
        let outcome = push_record(&coord.inner, &rec).await;
        let dropped = OUTPUT_CHUNKS_DROPPED_EGRESS_OFF.load(Ordering::Relaxed) - before;
        let acked = matches!(outcome, PushOutcome::Acked);
        (
            acked,
            counter.wait_for(1, Duration::from_millis(300)),
            dropped,
        )
    }

    #[tokio::test]
    pub(crate) async fn transcript_chunk_pinned_off_makes_zero_requests() {
        let (acked, connects, dropped) =
            drive("transcript", Level::Off, Flow::TranscriptSync).await;
        assert!(
            acked,
            "a refused chunk is ACKed, never held for a later flip"
        );
        assert_eq!(connects, 0, "nothing may reach coord with the switch off");
        assert!(dropped >= 1, "the drop is counted");
    }

    #[tokio::test]
    pub(crate) async fn transcript_chunk_pinned_on_makes_a_request() {
        // The user's consent half reads settings.json — isolated, default on.
        let _amb = crate::test_env::isolated_ambient();
        let (acked, connects, _) = drive("transcript", Level::On, Flow::TranscriptSync).await;
        assert!(connects >= 1, "with the switch on the chunk is posted");
        assert!(!acked, "the fake answers 503, so the row is kept for retry");
    }

    #[tokio::test]
    async fn pty_chunk_pinned_off_makes_zero_requests() {
        let (acked, connects, dropped) = drive("pty", Level::Off, Flow::TerminalStream).await;
        assert!(acked);
        assert_eq!(connects, 0);
        assert!(dropped >= 1);
    }

    #[tokio::test]
    async fn pty_chunk_pinned_on_makes_a_request() {
        let _amb = crate::test_env::isolated_ambient();
        let (_, connects, _) = drive("pty", Level::On, Flow::TerminalStream).await;
        assert!(connects >= 1);
    }

    /// The streams follow their OWN switches: terminal off does not stop a
    /// transcript chunk, and transcript off does not stop a pty chunk.
    #[tokio::test]
    async fn each_stream_follows_its_own_switch() {
        let _amb = crate::test_env::isolated_ambient();
        let _t = pin(Flow::TerminalStream, Level::Off);
        let (_, connects, _) = drive("transcript", Level::On, Flow::TranscriptSync).await;
        assert!(
            connects >= 1,
            "transcript must not obey the terminal switch"
        );
        drop(_t);
        let _x = pin(Flow::TranscriptSync, Level::Off);
        let (_, connects, _) = drive("pty", Level::On, Flow::TerminalStream).await;
        assert!(connects >= 1, "pty must not obey the transcript switch");
    }

    /// A non-output kind is never touched by the egress check.
    #[test]
    fn only_output_chunks_are_subject_to_the_drain_check() {
        let _t = pin(Flow::TranscriptSync, Level::Off);
        let _p = pin(Flow::TerminalStream, Level::Off);
        assert_eq!(
            output_chunk_egress_refusal(
                &json!({"stream": "pty"}),
                crate::egress::SessionScope::DeviceDefault
            ),
            Some(Flow::TerminalStream)
        );
        assert_eq!(
            output_chunk_egress_refusal(&json!({}), crate::egress::SessionScope::DeviceDefault),
            Some(Flow::TranscriptSync),
            "an absent stream is a transcript chunk"
        );
        let src = include_str!("coord_sync.rs");
        let body = src.split_once("async fn push_record(").unwrap().1;
        let check = body
            .find("output_chunk_egress_refusal(&rec.payload, scope.into())")
            .unwrap();
        // The FIRST `let scope = ` after the signature is push_record's own
        // head binding — robust to how the scope is composed (it now routes
        // through `push_credential_scope`), and found before this test's own
        // literals, which sit much later in the file.
        let scope = body.find("let scope = ").unwrap();
        assert!(
            scope < check,
            "the owning session's tenant is resolved before the check"
        );
        let dispatch = body.find("let result = match kind").unwrap();
        assert!(
            check < dispatch,
            "the check must run before any request is built"
        );
        // ...and only for output chunks: the check sits inside the
        // `if kind == "output_chunk"` block, the nearest `if` above it.
        let head = body.get(..check).expect("check index is a char boundary");
        let gate = head
            .rfind("if kind == \"output_chunk\" {")
            .expect("the egress check must be gated on the output_chunk kind");
        let gated = head.get(gate..).expect("gate index is a char boundary");
        assert!(
            !gated.contains("\n    }\n"),
            "the egress check must sit INSIDE the output_chunk block, not after it"
        );
        assert_eq!(
            gated.matches("if ").count(),
            2,
            "the output_chunk `if` must be the gate enclosing the check (it and \
             the `if let Some(flow)` around the call, nothing else)"
        );
    }
}

/// Every response path on the shared coord client reads its body to the end
/// (lifecycle plan Phase 85). Each test fails if the drain at its site is
/// removed — see [`super::drain_probe`].
#[cfg(test)]
mod drain_tests {
    use super::*;
    use crate::session::drain_probe::{DrainProbe, Fixed};

    fn coord_at(base: &str) -> (CoordSync, tempfile::TempDir) {
        let dir = tempfile::tempdir().unwrap();
        let outbox = Arc::new(OutboxWriter::open(dir.path().join("outbox.jsonl")).unwrap());
        let coord = CoordSync::new_for_test(
            outbox,
            base.to_string(),
            Duration::from_secs(3600),
            Duration::from_secs(3600),
        );
        (coord, dir)
    }

    fn rec(kind: &str, payload: JsonValue) -> OutboxRecord {
        OutboxRecord {
            machine_id: Uuid::new_v4(),
            session_id: Uuid::new_v4(),
            seq: 1,
            event_kind: kind.to_string(),
            payload,
            recorded_at: Utc::now(),
            acked_at: None,
        }
    }

    async fn push(status: u16, kind: &str) -> (PushOutcome, DrainProbe) {
        let probe = DrainProbe::spawn(status).await;
        let (coord, _dir) = coord_at(&probe.base);
        let out = push_record(&coord.inner, &rec(kind, json!({}))).await;
        (out, probe)
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn push_2xx_reads_the_body() {
        let _amb = crate::test_env::isolated_ambient();
        let (out, probe) = push(200, "heartbeat").await;
        assert!(matches!(out, PushOutcome::Acked));
        probe.assert_all_drained().await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn push_mirror_404_405_reads_the_body() {
        let _amb = crate::test_env::isolated_ambient();
        for (status, kind) in [(404, "restore-record"), (405, "coord-transport-rung")] {
            let (out, probe) = push(status, kind).await;
            assert!(matches!(out, PushOutcome::Acked), "{kind} {status}");
            probe.assert_all_drained().await;
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn push_patch_409_reads_the_body() {
        let _amb = crate::test_env::isolated_ambient();
        let (out, probe) = push(409, "heartbeat").await;
        assert!(matches!(out, PushOutcome::Acked));
        probe.assert_all_drained().await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn bootstrap_upsert_2xx_reads_the_body() {
        let _amb = crate::test_env::isolated_ambient();
        let probe = DrainProbe::spawn_with(
            200,
            vec![Fixed {
                path: "/coord/work-units/wu-drain/register-gate".into(),
                status: 404,
                body: r#"{"error":"work_unit_not_found"}"#,
            }],
        )
        .await;
        let (coord, _dir) = coord_at(&probe.base);
        let payload = json!({
            "work_unit_slug": "wu-drain",
            "predicate": {"kind": "manual"},
            "work_unit_upsert": {"title": "t"},
        });
        // Upsert (probe body, 200) then the re-register (fixed 404).
        let _ = push_record(&coord.inner, &rec("gate_registration", payload)).await;
        probe.assert_all_drained().await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn resume_probe_non_2xx_reads_the_body() {
        let _amb = crate::test_env::isolated_ambient();
        for status in [404, 401, 500] {
            let probe = DrainProbe::spawn(status).await;
            let (coord, _dir) = coord_at(&probe.base);
            let _ = coord.probe_resume(Uuid::new_v4(), None).await;
            probe.assert_all_drained().await;
        }
    }
}

// Tests for `SessionRegistry::resume_external_decided` against a coord that
// answers (plan
// `2026-11-27-terminal-sessions-are-registered-under-the-machine-pin-not-their-workspace-tenant`
// Design §3): the re-home of a row filed under another tenant, the two
// decisions that withhold a tenant, and the 404 fallback — each asserted on
// the WIRE create body, since an intent with no tenant omits the key and
// `rebuild_create_body` fills a missing one from the machine pin. A module of
// its own, with its own minimal fake coord, so it can be built — and
// removed — whole.
#[cfg(test)]
mod outbox_tenant_decision_tests {
    use super::*;
    use crate::session::local_store::OutboxWriter;
    use crate::session::{
        DynTransport, ExternalTransport, Intent, NewSessionTenant, RowTenant, SessionKind,
        SessionRegistry, SessionTransports,
    };
    use axum::{
        extract::{Path as AxumPath, State as AxumState},
        http::StatusCode as AxumStatus,
        response::IntoResponse,
        routing::patch,
        Json, Router,
    };
    use std::sync::{Arc, Mutex as StdMutex};
    use tokio::net::TcpListener;

    /// What the fake coord answers `PATCH /sessions/{id}` (the resume probe)
    /// with, and how many such PATCHes it received.
    #[derive(Default)]
    struct FakeRows {
        /// The `tenant_id` a 2xx answer names (`None` omits it).
        tenant: Option<Uuid>,
        /// Answer 404: the row is gone.
        not_found: bool,
        patches: usize,
    }

    async fn fake_coord() -> (String, Arc<StdMutex<FakeRows>>) {
        let rows = Arc::new(StdMutex::new(FakeRows::default()));
        let app = Router::new()
            .route(
                "/sessions/{id}",
                patch(
                    |AxumState(rows): AxumState<Arc<StdMutex<FakeRows>>>,
                     AxumPath(id): AxumPath<Uuid>| async move {
                        let mut g = rows.lock().unwrap();
                        g.patches += 1;
                        if g.not_found {
                            return (AxumStatus::NOT_FOUND, Json(json!({"error": "not_found"})))
                                .into_response();
                        }
                        let mut answer = json!({ "id": id });
                        if let Some(t) = g.tenant {
                            answer["tenant_id"] = json!(t.to_string());
                        }
                        (AxumStatus::OK, Json(answer)).into_response()
                    },
                ),
            )
            .with_state(rows.clone());
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        (format!("http://{addr}"), rows)
    }

    fn registry_over(base: String, outbox: Arc<OutboxWriter>) -> Arc<SessionRegistry> {
        let coord = CoordSync::new_for_test(
            outbox,
            base,
            Duration::from_millis(50),
            Duration::from_secs(10),
        );
        let transports = SessionTransports {
            pty: Arc::new(ExternalTransport) as DynTransport,
            claude_cli: Arc::new(ExternalTransport) as DynTransport,
            workflow: Arc::new(ExternalTransport) as DynTransport,
        };
        let registry = SessionRegistry::new(Uuid::new_v4(), transports, coord.clone());
        coord.attach_registry(&registry);
        registry
    }

    fn outbox_in(dir: &std::path::Path) -> Arc<OutboxWriter> {
        Arc::new(OutboxWriter::open(dir.join("outbox.jsonl")).unwrap())
    }

    fn shell_intent() -> Intent {
        Intent {
            kind: SessionKind::TerminalShell,
            purpose: "tenant decision test".into(),
            repo: Some("qontinui-runner".into()),
            branch: None,
            work_unit_slug: None,
            plan_slug: None,
            correlation_topic: None,
            page_id: None,
            declared_paths: vec![],
            share_output: false,
            redact_secrets: None,
            tenant_id: None,
        }
    }

    fn started_of(outbox: &OutboxWriter, session: Uuid) -> OutboxRecord {
        outbox
            .pending()
            .unwrap()
            .into_iter()
            .find(|r| r.session_id == session && r.event_kind == SessionEventKind::Started.as_str())
            .expect("a started row")
    }

    /// A persisted row coord says was created under A, resumed by a pane
    /// whose workspace decided B, is RE-HOMED — a fresh row under B replaces
    /// it (its id is what the pane store persists next) instead of the session
    /// staying in A across every restart. A row already in B resumes.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_row_created_under_another_tenant_is_rehomed_to_the_decided_one() {
        let _amb = crate::test_env::isolated_ambient();
        let created_under = Uuid::new_v4();
        let decided = Uuid::new_v4();
        let dir = tempfile::tempdir().unwrap();
        let outbox = outbox_in(dir.path());
        let (base, rows) = fake_coord().await;
        rows.lock().unwrap().tenant = Some(created_under);
        let registry = registry_over(base, outbox.clone());

        let persisted = Uuid::new_v4();
        let rehomed = registry
            .resume_external_decided(
                persisted,
                shell_intent(),
                None,
                Some(NewSessionTenant::Stated(decided)),
            )
            .await
            .unwrap();
        assert_ne!(rehomed, persisted, "a foreign-tenant row is not resumed");
        assert!(registry.describe_by_id(persisted).is_err());
        assert_eq!(
            registry.tenant_scope_of_with(rehomed, &|_| true),
            crate::auth::TenantScope::Owned(decided)
        );
        assert_eq!(registry.row_tenant_of(rehomed), Some(RowTenant::Authored));
        assert!(
            outbox
                .pending()
                .unwrap()
                .iter()
                .all(|r| r.session_id != persisted),
            "nothing is queued for the old row: it stops heartbeating"
        );
        assert_eq!(
            rebuild_create_body(&started_of(&outbox, rehomed))["tenant_id"],
            json!(decided.to_string()),
            "coord's create body carries the decided tenant"
        );

        // Control: a row coord says is ALREADY in the decided tenant resumes.
        rows.lock().unwrap().tenant = Some(decided);
        let same = Uuid::new_v4();
        let resumed = registry
            .resume_external_decided(
                same,
                shell_intent(),
                None,
                Some(NewSessionTenant::Stated(decided)),
            )
            .await
            .unwrap();
        assert_eq!(resumed, same);
        assert_eq!(
            registry.row_tenant_of(same),
            Some(RowTenant::Observed(decided))
        );
    }

    /// A standing `Refused` never PROBES the persisted row — the probe is a
    /// re-activating PATCH, and the row was filed under a tenant this session
    /// was not decided to be — and registers a fresh row whose create body
    /// names NO tenant: never the machine pin.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_refused_tenant_never_probes_the_old_row_and_its_create_names_no_tenant() {
        let amb = crate::test_env::isolated_ambient();
        let pin = Uuid::new_v4();
        amb.write_active_tenant_id(pin);
        let dir = tempfile::tempdir().unwrap();
        let outbox = outbox_in(dir.path());
        let (base, rows) = fake_coord().await;
        let registry = registry_over(base, outbox.clone());
        let persisted = Uuid::new_v4();
        let fresh = registry
            .resume_external_decided(
                persisted,
                shell_intent(),
                None,
                Some(NewSessionTenant::Refused),
            )
            .await
            .unwrap();
        assert_ne!(fresh, persisted);
        assert_eq!(
            rows.lock().unwrap().patches,
            0,
            "the persisted row must not be probed"
        );
        assert!(registry.describe_by_id(persisted).is_err());
        assert_eq!(
            registry.tenant_scope_of_with(fresh, &|_| true),
            crate::auth::TenantScope::Unresolved,
            "no tenant, never the pin"
        );
        let pending = outbox.pending().unwrap();
        assert_eq!(pending.len(), 1);
        assert_eq!(pending[0].event_kind, SessionEventKind::Started.as_str());
        let body = rebuild_create_body(&pending[0]);
        assert_eq!(
            body["tenant_id"],
            JsonValue::Null,
            "a refused session's create names no tenant"
        );
        assert_ne!(
            body["tenant_id"],
            json!(pin.to_string()),
            "never the machine pin"
        );
    }

    /// A transient `Undetermined` resumes the persisted row OPTIMISTICALLY,
    /// without the probe — the arm an unreachable coord takes — so a cold read
    /// at boot never turns a restored pane into a duplicate row: the persisted
    /// id is kept, a `state_change` (not a `started`) is queued, nothing is
    /// sent to coord from here, and no tenant is stamped (never the pin).
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_undetermined_tenant_resumes_the_persisted_row_without_the_probe() {
        let amb = crate::test_env::isolated_ambient();
        amb.write_active_tenant_id(Uuid::new_v4());
        let dir = tempfile::tempdir().unwrap();
        let outbox = outbox_in(dir.path());
        let (base, rows) = fake_coord().await;
        let registry = registry_over(base, outbox.clone());
        let persisted = Uuid::new_v4();
        let resumed = registry
            .resume_external_decided(
                persisted,
                shell_intent(),
                None,
                Some(NewSessionTenant::Undetermined),
            )
            .await
            .unwrap();
        assert_eq!(resumed, persisted, "the persisted id is kept");
        assert_eq!(
            rows.lock().unwrap().patches,
            0,
            "the persisted row must not be probed"
        );
        assert_eq!(
            registry.tenant_scope_of_with(persisted, &|_| true),
            crate::auth::TenantScope::Unresolved,
            "no tenant, never the pin"
        );
        assert_eq!(
            registry.row_tenant_of(persisted),
            Some(RowTenant::Unobserved)
        );
        let pending = outbox.pending().unwrap();
        assert_eq!(pending.len(), 1);
        assert_eq!(
            pending[0].event_kind,
            SessionEventKind::StateChange.as_str()
        );
        assert_eq!(pending[0].session_id, persisted);
    }

    /// A decided `Unstated` (the machine states no tenant) is today's answer,
    /// not a withholding one: it carries no explicit null, so the create body
    /// is filled from the machine pin at drain time, as before. Pinned on
    /// purpose.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_unstated_decision_keeps_the_pin_fill_on_the_wire() {
        let amb = crate::test_env::isolated_ambient();
        let pin = Uuid::new_v4();
        amb.write_active_tenant_id(pin);
        let dir = tempfile::tempdir().unwrap();
        let outbox = outbox_in(dir.path());
        let (base, _rows) = fake_coord().await;
        let registry = registry_over(base, outbox.clone());
        let id = registry
            .register_external_with_lineage_decided(
                shell_intent(),
                None,
                None,
                Some(NewSessionTenant::Unstated),
            )
            .unwrap();
        let started = started_of(&outbox, id);
        assert!(
            started.payload.get("tenant_id").is_none(),
            "no explicit null for Unstated"
        );
        assert_eq!(
            rebuild_create_body(&started)["tenant_id"],
            json!(pin.to_string()),
            "the create body is filled from the machine pin"
        );
    }

    /// The 404 fallback's fresh row carries the decision, on the wire too —
    /// not the pin. Control: an undecided 404 fallback still stamps the pin.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn the_404_fallback_carries_the_decided_tenant() {
        let amb = crate::test_env::isolated_ambient();
        let pin = Uuid::new_v4();
        amb.write_active_tenant_id(pin);
        let decided = Uuid::new_v4();
        let dir = tempfile::tempdir().unwrap();
        let outbox = outbox_in(dir.path());
        let (base, rows) = fake_coord().await;
        rows.lock().unwrap().not_found = true;
        let registry = registry_over(base, outbox.clone());
        let gone = Uuid::new_v4();
        let fresh = registry
            .resume_external_decided(
                gone,
                shell_intent(),
                None,
                Some(NewSessionTenant::Stated(decided)),
            )
            .await
            .unwrap();
        assert_ne!(fresh, gone);
        assert_eq!(
            registry.tenant_scope_of_with(fresh, &|_| true),
            crate::auth::TenantScope::Owned(decided)
        );
        assert_eq!(
            rebuild_create_body(&started_of(&outbox, fresh))["tenant_id"],
            json!(decided.to_string())
        );
        let undecided = registry
            .resume_external(Uuid::new_v4(), shell_intent(), None)
            .await
            .unwrap();
        assert_eq!(
            registry.tenant_scope_of_with(undecided, &|_| true),
            crate::auth::TenantScope::Owned(pin)
        );
    }
}

// The drain half of plan
// `2026-10-29-a-gate-continuation-spawned-through-a-claim-error-never-records-its-consume`
// Phase 2: a `gate_continuation_outcome` row is retried through transport
// failures, 5xx and request-level 4xx — past the best-effort budget and past
// the serving-failure quarantine — and terminated exactly once by coord's
// answer.
//
// The fake coord is the shared raw-TCP one
// (`continuation_outcome_outbox::fake_coord`), because the first test needs a
// TRANSPORT failure (a connection closed with no response).
#[cfg(test)]
mod continuation_outcome_drain_tests {
    use super::*;
    use crate::session::continuation_outcome_outbox::fake_coord::{self, recorded, Reply};
    use crate::session::continuation_outcome_outbox::{
        self as coo, ContinuationOutcomeOutbox, ContinuationOutcomeRecord, DirectFailure,
        FailureDisposition, Installer, WriteAhead,
    };
    use std::collections::VecDeque;

    /// The coord-served `dispatched_at`, passed through verbatim.
    const SERVED_AT: &str = "2026-10-22T18:48:46.123456+00:00";

    fn outcome_record(gate: Uuid, outcome: &str) -> ContinuationOutcomeRecord {
        ContinuationOutcomeRecord {
            gate_id: gate,
            device_id: Uuid::from_u128(0xeb21_55ed_0000_4000_8000_0000_0000_0001),
            outcome: outcome.to_string(),
            detail: None,
            claude_code_session_id: Some("0199a1b2-c3d4-7e5f-8a9b-0c1d2e3f4a5b".into()),
            dispatched_at: Some(SERVED_AT.to_string()),
        }
    }

    struct Rig {
        _dir: tempfile::TempDir,
        outbox: Arc<OutboxWriter>,
        coord: CoordSync,
        installer: Installer,
    }

    fn store_of(rig: &Rig) -> Arc<ContinuationOutcomeOutbox> {
        rig.installer.store().expect("installed")
    }

    /// The outcome kind is the only one the serving-failure quarantine
    /// exempts.
    #[test]
    fn only_the_outcome_kind_is_quarantine_exempt() {
        assert!(is_quarantine_exempt_kind(
            SessionEventKind::GateContinuationOutcome.as_str()
        ));
        for kind in [
            SessionEventKind::Started,
            SessionEventKind::Heartbeat,
            SessionEventKind::GateRegistration,
            SessionEventKind::OutputChunk,
        ] {
            assert!(!is_quarantine_exempt_kind(kind.as_str()), "{kind:?}");
        }
    }

    /// A `session_run` 401 is a credential wait, decided from the row's kind and
    /// the failure's status alone — and a credential wait never trips the
    /// tick-wide abort. Nothing else shares either property.
    #[test]
    fn a_session_run_401_is_a_credential_wait_and_nothing_else_is() {
        let run = SessionEventKind::SessionRun.as_str();
        assert!(is_credential_wait(run, Some(401)));
        assert!(
            is_exempt_request_refusal(run, Some(401)),
            "a credential wait must not trip the tick-wide abort"
        );
        for status in [None, Some(400), Some(403), Some(404), Some(429), Some(500)] {
            assert!(!is_credential_wait(run, status), "{status:?}");
            assert!(!is_exempt_request_refusal(run, status), "{status:?}");
        }
        // Another kind's 401 is not a run row waiting on a credential.
        for kind in ["started", "heartbeat", "gate_registration", "output_chunk"] {
            assert!(!is_credential_wait(kind, Some(401)), "{kind}");
            assert!(!is_exempt_request_refusal(kind, Some(401)), "{kind}");
        }
        // The drain reads the status off the wait's own error text — the leading
        // token — so a body that happens to name another status decides nothing.
        assert_eq!(
            classify_push_failure(&format!("401 {CREDENTIAL_WAIT_MARK}: 403 body"), false).1,
            Some(401)
        );
    }

    fn rig(base: String) -> Rig {
        let dir = tempfile::tempdir().unwrap();
        let outbox = Arc::new(OutboxWriter::open(dir.path().join("outbox.jsonl")).unwrap());
        let coord = CoordSync::new_for_test(
            outbox.clone(),
            base,
            Duration::from_secs(3600),
            Duration::from_secs(3600),
        );
        let installer = Installer::new();
        assert!(installer.install(Arc::new(ContinuationOutcomeOutbox::new(
            outbox.clone(),
            Uuid::new_v4()
        ))));
        Rig {
            _dir: dir,
            outbox,
            coord,
            installer,
        }
    }

    fn pending_for(outbox: &OutboxWriter, gate: Uuid) -> usize {
        outbox
            .pending()
            .unwrap()
            .iter()
            .filter(|r| r.session_id == coo::lane(gate))
            .count()
    }

    /// Make every backed-off lane due now, so a test drives ticks without
    /// waiting out the real backoff.
    fn make_due(state: &mut DrainState) {
        for r in state.retry.values_mut() {
            r.next_attempt_at = Instant::now();
        }
    }

    /// Transport error, then success: the record written ahead by the
    /// PRODUCTION path and kept by its failure handling is retried, ACKed
    /// once, and never posted again.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_transport_failure_then_success_is_acked_exactly_once() {
        let _amb = crate::test_env::isolated_ambient();
        let (base, script) = fake_coord::spawn().await;
        let r = rig(base);
        let gate = Uuid::new_v4();
        script
            .lock()
            .await
            .replies
            .insert(gate, VecDeque::from([Reply::Drop]));

        // The direct post failed in transport: these are the calls
        // `post_continuation_outcome` makes.
        let rec = outcome_record(gate, "spawned");
        let written = r.installer.write_ahead(&rec, true);
        assert_eq!(written, WriteAhead::Head);
        let disposition = coo::handle_direct_failure(
            &r.installer,
            &written,
            &DirectFailure::Transport("[timeout] operation timed out".into()),
            &rec,
        );
        assert_eq!(disposition, FailureDisposition::Queued);
        assert_eq!(pending_for(&r.outbox, gate), 1, "queued durably");

        let mut state = DrainState::default();
        drain_tick(&r.coord.inner, &mut state).await;
        assert_eq!(
            pending_for(&r.outbox, gate),
            1,
            "a transport error keeps it"
        );
        assert!(state.retry.contains_key(&coo::lane(gate)));

        make_due(&mut state);
        drain_tick(&r.coord.inner, &mut state).await;
        assert_eq!(pending_for(&r.outbox, gate), 0, "acked after the success");
        make_due(&mut state);
        drain_tick(&r.coord.inner, &mut state).await;

        let s = script.lock().await;
        assert_eq!(
            s.answered(gate),
            vec![0, 200],
            "one dropped attempt, then exactly one delivered post — no duplicate"
        );
        let (_, body, _) = s.seen.iter().rfind(|(g, _, _)| *g == gate).unwrap();
        assert_eq!(body["outcome"], json!("spawned"));
        assert_eq!(body["dispatched_at"], json!(SERVED_AT), "passed verbatim");
        assert_eq!(
            body["device_id"],
            json!("eb2155ed-0000-4000-8000-000000000001")
        );
        assert_eq!(
            body["claude_code_session_id"],
            json!("0199a1b2-c3d4-7e5f-8a9b-0c1d2e3f4a5b")
        );
        assert!(body.get("gate_id").is_none(), "the gate rides the path");
    }

    /// A 5xx more than `BEST_EFFORT_MAX_ATTEMPTS` times is still retried — the
    /// kind is not best-effort, so the budget never drops it.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_5xx_past_the_best_effort_budget_is_still_retried_then_acked() {
        let _amb = crate::test_env::isolated_ambient();
        let (base, script) = fake_coord::spawn().await;
        let r = rig(base);
        let gate = Uuid::new_v4();
        let failures = BEST_EFFORT_MAX_ATTEMPTS as usize + 2;
        script.lock().await.replies.insert(
            gate,
            (0..failures)
                .map(|_| Reply::Status(500, json!({"error": "db_error"})))
                .collect(),
        );
        store_of(&r)
            .enqueue(&outcome_record(gate, "spawned"))
            .unwrap();

        let mut state = DrainState::default();
        for i in 0..failures {
            make_due(&mut state);
            drain_tick(&r.coord.inner, &mut state).await;
            assert_eq!(
                pending_for(&r.outbox, gate),
                1,
                "dropped after {} failures",
                i + 1
            );
        }
        make_due(&mut state);
        drain_tick(&r.coord.inner, &mut state).await;
        assert_eq!(pending_for(&r.outbox, gate), 0);
        let answered = script.lock().await.answered(gate);
        assert_eq!(answered.len(), failures + 1);
        assert_eq!(answered.last(), Some(&200));
    }

    /// A 401, a 403, a 408, and a 200 that does not confirm the consume are
    /// all retried, not dropped — the record is ACKed only by the confirmed
    /// answer that follows them.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn request_level_4xx_and_an_unconfirmed_200_are_retried() {
        let _amb = crate::test_env::isolated_ambient();
        let (base, script) = fake_coord::spawn().await;
        let r = rig(base);
        let gate = Uuid::new_v4();
        script.lock().await.replies.insert(
            gate,
            VecDeque::from([
                Reply::Status(401, json!({"error": "unauthorized"})),
                Reply::Status(403, json!({"error": "forbidden"})),
                Reply::Status(408, json!({})),
                Reply::Status(200, json!({"gate_id": gate})),
            ]),
        );
        store_of(&r)
            .enqueue(&outcome_record(gate, "spawned"))
            .unwrap();
        let mut state = DrainState::default();
        for _ in 0..4 {
            make_due(&mut state);
            drain_tick(&r.coord.inner, &mut state).await;
            assert_eq!(pending_for(&r.outbox, gate), 1, "kept for retry");
        }
        make_due(&mut state);
        drain_tick(&r.coord.inner, &mut state).await;
        assert_eq!(pending_for(&r.outbox, gate), 0, "ACKed by the confirmation");
        assert_eq!(
            script.lock().await.answered(gate),
            vec![401, 403, 408, 200, 200]
        );
        assert!(!quarantine_path(&r.outbox).exists());
    }

    /// A lane answering 5xx for more than `QUARANTINE_AFTER_SERVING_FAILURES`
    /// ticks while coord ACKs other lanes is never quarantined, and its backoff
    /// keeps growing rather than resetting.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_failing_lane_is_never_quarantined_while_coord_serves_others() {
        let _amb = crate::test_env::isolated_ambient();
        let (base, script) = fake_coord::spawn().await;
        let r = rig(base);
        let stuck = Uuid::new_v4();
        let ticks = QUARANTINE_AFTER_SERVING_FAILURES as usize + 4;
        script.lock().await.replies.insert(
            stuck,
            (0..ticks * 2)
                .map(|_| Reply::Status(500, json!({"error": "db_error"})))
                .collect(),
        );
        store_of(&r)
            .enqueue(&outcome_record(stuck, "spawned"))
            .unwrap();

        let mut state = DrainState::default();
        for _ in 0..ticks {
            // A healthy gate's record ACKs in the same tick: coord is serving.
            store_of(&r)
                .enqueue(&outcome_record(Uuid::new_v4(), "spawned"))
                .unwrap();
            make_due(&mut state);
            drain_tick(&r.coord.inner, &mut state).await;
        }

        let lane = coo::lane(stuck);
        assert!(state.ack_ticks as usize >= ticks, "coord took other rows");
        assert!(state.quarantined.is_empty(), "the lane was quarantined");
        assert_eq!(state.retry[&lane].serving_failures, 0);
        assert_eq!(state.retry[&lane].failures as usize, ticks);
        assert!(
            state.retry[&lane].next_attempt_at > Instant::now() + Duration::from_secs(30),
            "the per-lane backoff grew to its ceiling instead of resetting"
        );
        assert_eq!(pending_for(&r.outbox, stuck), 1, "still queued for retry");
        assert!(
            !quarantine_path(&r.outbox).exists(),
            "nothing reached the quarantine sidecar"
        );
        assert_eq!(
            r.outbox.pending().unwrap().len(),
            1,
            "every healthy lane was ACKed"
        );
    }

    /// Backoff is per LANE and survives the head record ACKing: a second
    /// record failing on the same lane continues the count.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn the_lane_backoff_does_not_reset_per_record() {
        let _amb = crate::test_env::isolated_ambient();
        let (base, script) = fake_coord::spawn().await;
        let r = rig(base);
        let gate = Uuid::new_v4();
        script.lock().await.replies.insert(
            gate,
            VecDeque::from([
                Reply::Status(503, json!({})),
                Reply::Status(503, json!({})),
                recorded("spawned"),
                Reply::Status(503, json!({})),
            ]),
        );
        store_of(&r)
            .enqueue(&outcome_record(gate, "spawned"))
            .unwrap();
        store_of(&r)
            .enqueue(&outcome_record(gate, "work_unreported"))
            .unwrap();
        let mut state = DrainState::default();
        for _ in 0..3 {
            make_due(&mut state);
            drain_tick(&r.coord.inner, &mut state).await;
        }
        assert_eq!(
            pending_for(&r.outbox, gate),
            1,
            "spawned acked, work_unreported left"
        );
        assert_eq!(state.retry[&coo::lane(gate)].failures, 3);
        let s = script.lock().await;
        let order: Vec<&str> = s
            .seen
            .iter()
            .filter(|(g, _, _)| *g == gate)
            .map(|(_, b, _)| b["outcome"].as_str().unwrap())
            .collect();
        assert_eq!(
            order,
            ["spawned", "spawned", "spawned", "work_unreported"],
            "the lane keeps spawned ahead of work_unreported"
        );
    }

    /// Drive one record through one push against `reply` and assert it is
    /// TERMINAL: gone from the outbox, never posted again, never quarantined.
    async fn assert_terminal_after_one_push(reply: Reply) {
        let _amb = crate::test_env::isolated_ambient();
        let (base, script) = fake_coord::spawn().await;
        let r = rig(base);
        let gate = Uuid::new_v4();
        script
            .lock()
            .await
            .replies
            .insert(gate, VecDeque::from([reply.clone()]));
        store_of(&r)
            .enqueue(&outcome_record(gate, "spawned"))
            .unwrap();
        let mut state = DrainState::default();
        for _ in 0..3 {
            make_due(&mut state);
            drain_tick(&r.coord.inner, &mut state).await;
        }
        assert_eq!(pending_for(&r.outbox, gate), 0, "{reply:?} must terminate");
        assert_eq!(
            script.lock().await.answered(gate).len(),
            1,
            "{reply:?} must not be retried"
        );
        assert!(!quarantine_path(&r.outbox).exists());
    }

    /// 200 with a DIFFERENT `outcome_recorded`: a legal supersede — ACKed.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_differing_outcome_recorded_is_acked_not_retried() {
        assert_terminal_after_one_push(recorded("work_completed")).await;
    }

    /// 200 with `outcome_recorded: null`: ACK (+ ERROR), never retried.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_null_echo_is_acked_not_retried() {
        assert_terminal_after_one_push(Reply::Status(
            200,
            json!({"consumed": true, "outcome_recorded": null}),
        ))
        .await;
    }

    /// 409 `cancelled`: ACK (+ ERROR), never retried.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_cancelled_409_is_acked_not_retried() {
        assert_terminal_after_one_push(Reply::Status(
            409,
            json!({"error": "cancelled", "cancel_reason": "withdrawn"}),
        ))
        .await;
    }

    /// 200 naming another device as the consumer: terminal, never retried, and
    /// logged with that device (a bare null echo is terminal too).
    #[test]
    fn a_row_another_device_consumed_is_acked_not_retried() {
        let owner = Uuid::new_v4();
        let reply = Reply::Status(
            200,
            json!({
                "consumed": true,
                "outcome_recorded": null,
                "consumed_by_other_device": {"consumed_by": owner},
            }),
        );
        let ((), logs) = crate::resource_guard::capture_logs(|| {
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap()
                .block_on(assert_terminal_after_one_push(reply))
        });
        assert!(logs.contains(&owner.to_string()), "{logs}");
    }

    /// 200 refusing the post of an abandoned session: terminal, never retried.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_final_refusal_is_acked_not_retried() {
        assert_terminal_after_one_push(Reply::Status(
            200,
            json!({
                "consumed": false,
                "outcome_recorded": null,
                "refused": "misrouted_session_abandoned",
            }),
        ))
        .await;
    }

    /// 404: ACK-dropped (+ ERROR), never retried.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_404_is_ack_dropped() {
        assert_terminal_after_one_push(Reply::Status(404, json!({"error": "gate_not_found"})))
            .await;
    }

    /// Restart: an un-ACKed record written through one `OutboxWriter` is
    /// replayed by a fresh writer (and drain) over the same file.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_unacked_record_is_replayed_after_a_restart() {
        let _amb = crate::test_env::isolated_ambient();
        let (base, script) = fake_coord::spawn().await;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("outbox.jsonl");
        let gate = Uuid::new_v4();
        {
            let outbox = Arc::new(OutboxWriter::open(&path).unwrap());
            let store = ContinuationOutcomeOutbox::new(outbox, Uuid::new_v4());
            store.enqueue(&outcome_record(gate, "spawned")).unwrap();
        }
        let outbox = Arc::new(OutboxWriter::open(&path).unwrap());
        let coord = CoordSync::new_for_test(
            outbox.clone(),
            base,
            Duration::from_secs(3600),
            Duration::from_secs(3600),
        );
        let mut state = DrainState::default();
        drain_tick(&coord.inner, &mut state).await;
        assert_eq!(pending_for(&outbox, gate), 0);
        assert_eq!(script.lock().await.answered(gate), vec![200]);
    }

    /// While a direct post holds its gate's lane, the drain does not post
    /// that lane at all — the same row is never on the wire twice — and it
    /// takes the row as soon as the hold drops.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn the_drain_skips_a_lane_held_by_a_direct_post() {
        let _amb = crate::test_env::isolated_ambient();
        let (base, script) = fake_coord::spawn().await;
        let r = rig(base);
        let gate = Uuid::new_v4();
        let (written, hold) = r
            .installer
            .write_ahead_held(&outcome_record(gate, "spawned"), true);
        assert_eq!(written, WriteAhead::Head);
        assert!(hold.is_held());

        let mut state = DrainState::default();
        drain_tick(&r.coord.inner, &mut state).await;
        assert!(
            script.lock().await.answered(gate).is_empty(),
            "the drain posted a lane a direct attempt was holding"
        );
        assert_eq!(pending_for(&r.outbox, gate), 1, "still queued");

        drop(hold);
        drain_tick(&r.coord.inner, &mut state).await;
        assert_eq!(script.lock().await.answered(gate), vec![200]);
        assert_eq!(pending_for(&r.outbox, gate), 0);
    }

    /// A request-level 4xx (401) on an outcome row is retried, but it does NOT
    /// trip the tick-wide abort: a tick whose only failure is that 401 is not
    /// an outage. A transport failure on the same kind still is.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_401_on_an_outcome_row_is_not_an_outage() {
        let _amb = crate::test_env::isolated_ambient();
        let (base, script) = fake_coord::spawn().await;
        let r = rig(base);
        let refused = Uuid::new_v4();
        let dropped = Uuid::new_v4();
        {
            let mut s = script.lock().await;
            s.replies.insert(
                refused,
                VecDeque::from([Reply::Status(401, json!({"error": "unauthorized"}))]),
            );
            s.replies.insert(dropped, VecDeque::from([Reply::Drop]));
        }
        store_of(&r)
            .enqueue(&outcome_record(refused, "spawned"))
            .unwrap();
        let mut state = DrainState::default();
        let tick = drain_tick(&r.coord.inner, &mut state).await;
        assert_eq!(script.lock().await.answered(refused), vec![401]);
        assert_eq!(pending_for(&r.outbox, refused), 1, "retried, not dropped");
        assert!(
            !tick.outage,
            "a credential 4xx put the whole drain on outage backoff"
        );
        assert!(is_exempt_request_refusal(
            SessionEventKind::GateContinuationOutcome.as_str(),
            Some(403)
        ));
        assert!(!is_exempt_request_refusal(
            SessionEventKind::GateContinuationOutcome.as_str(),
            Some(429)
        ));
        assert!(!is_exempt_request_refusal("started", Some(401)));

        // Control: a transport failure on the same kind is still an outage.
        let r2 = rig(r.coord.inner.coord_url.clone());
        store_of(&r2)
            .enqueue(&outcome_record(dropped, "spawned"))
            .unwrap();
        let mut state2 = DrainState::default();
        let tick2 = drain_tick(&r2.coord.inner, &mut state2).await;
        assert_eq!(script.lock().await.answered(dropped), vec![0]);
        assert!(tick2.outage, "a transport failure is still an outage");
    }
}

// Arming test for plan
// 2026-10-29-a-gate-continuation-spawned-through-a-claim-error-never-records-its-consume,
// Phase 2: a queued `gate_continuation_outcome` row is DELIVERED by the drain
// (POSTed to the gate's continuation-consumed route), not ACK-dropped by the
// catch-all arm. It enters where every queued row enters, `drain_tick`, over a
// row planted as raw JSON so it compiles against the pre-change drain too.
#[cfg(test)]
mod outcome_row_drain_arming {
    use super::*;
    use std::sync::atomic::AtomicUsize;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    // A coord that answers every request 200 `{"consumed":true,
    // "outcome_recorded":"spawned"}` and counts the requests whose request
    // line names a continuation-consumed route.
    async fn counting_coord() -> (String, Arc<AtomicUsize>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let hits = Arc::new(AtomicUsize::new(0));
        let counter = hits.clone();
        tokio::spawn(async move {
            while let Ok((mut sock, _)) = listener.accept().await {
                let counter = counter.clone();
                tokio::spawn(async move {
                    let request = read_request(&mut sock).await;
                    let line = request.lines().next().unwrap_or_default().to_string();
                    if line.contains("/continuation-consumed") {
                        counter.fetch_add(1, Ordering::SeqCst);
                    }
                    let body = r#"{"consumed":true,"outcome_recorded":"spawned"}"#;
                    let reply = format!(
                        "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\n\
                         content-length: {}\r\nconnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = sock.write_all(reply.as_bytes()).await;
                    let _ = sock.shutdown().await;
                });
            }
        });
        (format!("http://{addr}"), hits)
    }

    // Read one HTTP/1.1 request: headers, then `content-length` body bytes.
    async fn read_request(sock: &mut tokio::net::TcpStream) -> String {
        let mut got: Vec<u8> = Vec::new();
        let mut buf = [0u8; 8192];
        loop {
            let n = match sock.read(&mut buf).await {
                Ok(0) | Err(_) => break,
                Ok(n) => n,
            };
            got.extend_from_slice(&buf[..n]);
            if let Some(end) = got.windows(4).position(|w| w == b"\r\n\r\n") {
                let want = String::from_utf8_lossy(&got[..end])
                    .lines()
                    .filter_map(|l| l.split_once(':'))
                    .find(|(k, _)| k.trim().eq_ignore_ascii_case("content-length"))
                    .and_then(|(_, v)| v.trim().parse::<usize>().ok())
                    .unwrap_or(0);
                if got.len() >= end + 4 + want {
                    break;
                }
            }
        }
        String::from_utf8_lossy(&got).to_string()
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_queued_outcome_row_is_posted_to_coord_by_the_drain() {
        let _amb = crate::test_env::isolated_ambient();
        let (base, hits) = counting_coord().await;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("outbox.jsonl");
        let gate = Uuid::new_v4();
        let row = json!({
            "machine_id": Uuid::new_v4(),
            "session_id": Uuid::new_v4(),
            "seq": 1,
            "event_kind": "gate_continuation_outcome",
            "payload": {
                "gate_id": gate,
                "device_id": Uuid::new_v4(),
                "outcome": "spawned",
                "detail": null,
                "claude_code_session_id": null,
                "dispatched_at": null,
            },
            "recorded_at": "2026-10-30T00:00:00Z",
            "acked_at": null,
        });
        std::fs::write(&path, format!("{row}\n")).unwrap();
        let writer = Arc::new(OutboxWriter::open(&path).unwrap());
        let coord = CoordSync::new_for_test(
            writer.clone(),
            base,
            Duration::from_secs(3600),
            Duration::from_secs(3600),
        );
        let mut state = DrainState::default();
        drain_tick(&coord.inner, &mut state).await;
        assert_eq!(
            hits.load(Ordering::SeqCst),
            1,
            "the queued consume outcome must reach coord's continuation-consumed route \
             exactly once, not be ACKed and dropped unsent"
        );
        assert!(
            writer.pending().unwrap().is_empty(),
            "coord's recorded answer settles the row"
        );
    }
}
