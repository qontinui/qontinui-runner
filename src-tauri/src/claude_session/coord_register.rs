//! Session-automation Phase 0 — register authenticated `ClaudeSession`s into
//! `coord.sessions` so they become visible, addressable, and correctly stale to
//! coord.
//!
//! Plan: `D:/qontinui-root/qontinui-dev-notes/plans/
//! 2026-06-04-session-automation-injection-engine-design.md` §0/F1 +
//! `2026-06-04-session-automation-phase0-checklist.md` §3 (R1–R6).
//!
//! ## Why a dedicated registrar (not `SessionRegistry::register_external_with_lineage`)
//!
//! The operator's authenticated AI sessions live in
//! [`crate::claude_session::manager::SessionManager`], keyed by `task_run_id`
//! (UUIDv4) — **not** in [`crate::session::SessionRegistry`] (keyed by coord
//! UUIDv7). Two consequences drive this module's shape:
//!
//! 1. **Staleness must reflect operator inactivity, not process liveness
//!    (P0.2 / R3).** `SessionRegistry`'s heartbeat loop
//!    (`coord_sync::run_heartbeat_loop`) PATCHes coord `{heartbeat:true}` for
//!    **every** active registry session every ~15s, unconditionally — a session
//!    mirrored through it would refresh `last_heartbeat_at=now()` forever and
//!    **never** age to `stale` (the 600s `session_staleness_watcher` trigger
//!    would never fire). By registering AI sessions **directly via the outbox**
//!    (bypassing `SessionRegistry`), the only heartbeats they ever get are the
//!    ones this module emits **on operator interaction** (see
//!    [`AiCoordRegistrar::heartbeat_on_interaction`], called from
//!    `send_user_message`). An idle session therefore ages to `stale`, which is
//!    the entire point of Phase 0.
//!
//! 2. **`register_external_with_lineage` has no usable inject transport (P0.4).** It backs
//!    the mirror with the no-op `ExternalTransport` — `write_input` does
//!    nothing. Inject (Phase 1) must route to the live `ClaudeSession` via
//!    `SessionManager.get(task_run_id)`. So coord stores the durable
//!    `session_id ↔ task_run_id` mapping (the new `coord.sessions.task_run_id`
//!    column) and this registrar keeps the runner-local hot-path index (R4).
//!
//! ## Wire path
//!
//! This module writes rows to the **same** [`OutboxWriter`] the `CoordSync`
//! drain loop reads, so registration reuses the entire existing drain → auth →
//! retry → 409-idempotency machinery with no new HTTP code:
//!
//! - **R1/R2 register** → `Started` outbox row (`POST /sessions`) carrying a
//!   nil `tenant_id` (coord resolves the real tenant from the device, exactly
//!   like every other runner-originated session) plus, per plane:
//!   `session_kind="agentic"` + `task_run_id` for pinned registrar-managed
//!   sessions, or `session_kind="terminal_claude"` + `claude_code_session_id`
//!   for sniffed interactive sessions (fabric Phase 3,
//!   [`AiCoordRegistrar::register_sniffed_session`]).
//! - **R3 heartbeat** → `Heartbeat` outbox row (`PATCH {heartbeat:true}`) on
//!   operator interaction only.
//! - **R5 close** → `Closed` outbox row (`PATCH /sessions/:id {state:"closed"}`)
//!   + index evict.
//!
//! ## Gating (P0.3)
//!
//! Registration is gated on `QONTINUI_SESSION_AUTOMATION_REGISTER` (default
//! **ON**) — its own kill switch, coupled to no per-tenant rollout flag (the
//! Phase-10 cutover flag it was once contrasted with was deleted as never
//! wired). Setting the env to `0`/`false`/`off` disables
//! registration cleanly (a kill switch); the AI session itself is never
//! affected — every coord write here is best-effort and swallows errors.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use serde::Serialize;
use serde_json::json;
use tracing::{debug, info, warn};
use uuid::Uuid;

use crate::session::local_store::OutboxWriter;
use crate::session::session_lifecycle_store::{FinishSync, LocalOnlyReason};
use crate::session::SessionEventKind;

use super::pane_row_owner::{BindDoor, PaneRowLookup, PaneRowOwners};

/// The finish re-offer after a move (same plan, D5) — a child module for the
/// same reason.
mod finish_reoffer;
/// The pane-row transfer (plan
/// `2026-11-12-transcript-autobind-adopts-a-previous-boot-row-that-a-live-pane-has-replaced`
/// D4) — a child module so it reaches [`Inner`]'s private maps without
/// widening them.
mod pane_transfer;
pub(crate) use finish_reoffer::registrar_finish_reoffers;
pub(crate) use pane_transfer::{
    pane_row_moves_not_owner, pin_seed_takes_ever_deferred, registrar_terminal_row_disagreements,
    MoveOutcome, Mover,
};

/// Default-ON env gate for AI-session coord registration (P0.3). Any of
/// `0` / `false` / `off` (case-insensitive) disables it; anything else
/// (including unset) leaves it ON.
fn registration_enabled() -> bool {
    match std::env::var("QONTINUI_SESSION_AUTOMATION_REGISTER") {
        Ok(v) => !matches!(
            v.trim().to_ascii_lowercase().as_str(),
            "0" | "false" | "off"
        ),
        Err(_) => true,
    }
}

/// Default-ON gate for streaming interactive-session activity to coord's
/// `agent_logs` ingest (Phase 1c). The feature is enabled by default — the
/// rollout burn-in passed and the Phase-2 `session_started` flood fix
/// (runner#637) landed — so deployed AND dev runners emit with no
/// per-environment config (no dev-start.ps1 flag, no machine env var). Set
/// `QONTINUI_AGENT_LOGS_FROM_SESSIONS` to an explicit falsy value — `0` /
/// `false` / `off` / `no` (case-insensitive) — as an ops kill-switch to turn
/// it off; unset (the production default) and any other value leave it ON.
pub fn agent_logs_from_sessions_enabled() -> bool {
    !matches!(
        std::env::var("QONTINUI_AGENT_LOGS_FROM_SESSIONS")
            .map(|v| v.trim().to_ascii_lowercase()),
        Ok(ref v) if matches!(v.as_str(), "0" | "false" | "off" | "no")
    )
}

/// Per-call overrides for [`AiCoordRegistrar::register_inner`]; both `None`
/// for the pinned and sniffed planes.
#[derive(Debug, Clone, Default)]
struct RegisterOverrides {
    /// Adopt this existing coord session id instead of minting one; no
    /// `Started` row is written for it.
    adopt: Option<Uuid>,
    /// Stamp this tenant instead of the resolver's answer.
    tenant: Option<Uuid>,
    /// A tenant the CALLER already decided: stamped verbatim, with no
    /// fallback to the resolver. Outranks `tenant`. Set by
    /// [`AiCoordRegistrar::register_session_in`], where a
    /// [`NewSessionTenant::Refused`] ("no tenant can be stated for this
    /// workdir") must not be papered over with the resolver's machine default,
    /// and is recorded so the session's federation is not either.
    decided_tenant: Option<NewSessionTenant>,
    /// Resume parameters stamped on a FRESH `Started` row.
    resume: ResumeParams,
    /// The door this registration comes through. `None` derives it from the
    /// plane: [`BindDoor::Pinned`] with a `task_run_id`, else
    /// [`BindDoor::Sniffed`]. [`AiCoordRegistrar::bind_transcript_session`]
    /// states [`BindDoor::Transcript`].
    door: Option<BindDoor>,
    /// The adopted row is a LIVE pane's own row that the key owns (plan D1).
    /// When an owner ENTRY on the row names the key, any OTHER key on it is
    /// evicted in the R6 critical section instead of refusing
    /// [`TranscriptBindRefusal::CoordSessionInUse`]. An entry naming another
    /// id refuses; so does a contested row the key holds by the pin seed
    /// alone (the pin is not evidence of what the pane runs after `/clear`).
    take_from_live_pane: bool,
    /// The launcher's spawn facts for the agentic plane's run `start` (run
    /// ledger, Phase 4). `None` ⇒ the run is emitted with no origin, which
    /// coord classifies `unknown`.
    spawn: Option<crate::session::run_record_emitter::SpawnFacts>,
}

/// The parameters a later `claude --resume` must be pinned to: which account's
/// config dir holds the transcript. Sent as optional fields on the `Started`
/// create body, which coord persists best-effort to
/// `coord.sessions.account_label` / `config_dir` (plan
/// `2026-10-06-closed-sessions-whose-work-is-unfinished-are-found-fleet-wide-and-resumed`
/// Phase 1). Both `None` for every plane that does not know them.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ResumeParams {
    pub account_label: Option<String>,
    pub config_dir: Option<String>,
}

/// The `state_change` payload that carries an ADOPTED row's resume parameters
/// to coord (`PATCH /sessions/:id` with `account_label` / `config_dir`), or
/// `None` when there is nothing to send. PURE. Blank values are not sent.
pub(crate) fn adopted_resume_patch(
    session_id: Uuid,
    resume: &ResumeParams,
) -> Option<serde_json::Value> {
    let label = resume.account_label.as_deref().filter(|a| !a.is_empty());
    let dir = resume.config_dir.as_deref().filter(|c| !c.is_empty());
    if label.is_none() && dir.is_none() {
        return None;
    }
    let mut p = json!({ "id": session_id, "no_heartbeat": true });
    if let Some(a) = label {
        p["account_label"] = json!(a);
    }
    if let Some(c) = dir {
        p["config_dir"] = json!(c);
    }
    Some(p)
}

/// See [`AiCoordRegistrar::recorded_row`] and
/// [`AiCoordRegistrar::recorded_row_for_record`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct RecordedCoordRow {
    /// The coord session row this process resolves the session to. Callers
    /// compare it with the hosting terminal's own row
    /// (`TerminalSession::coord_session_id`): when they are the same row, it
    /// is `SessionRegistry`'s, whatever plane reached it.
    pub coord_session_id: Uuid,
    /// How this process came to know the row.
    pub origin: RecordedRowOrigin,
}

/// How [`RecordedCoordRow::coord_session_id`] became known to this process.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RecordedRowOrigin {
    /// This registrar MINTED the row; `tenant` is the create body's tenant
    /// (`None`: none resolved, so coord stamped its own default).
    Minted { tenant: Option<Uuid> },
    /// This registrar ADOPTED an existing row by id (`bind_transcript_session`
    /// with `adopt: Some(..)` — e.g. transcript auto-bind of a terminal's own
    /// `SessionRegistry` row). Its create-time tenant was never written or
    /// observed here.
    Adopted,
    /// No registrar entry: the live terminal PINNED to a link of the
    /// session's adoption chain carries this row (`SessionRegistry`'s).
    TerminalPinned,
    /// The registrar's per-row state (`tenants` / `adopted`) is behind a
    /// poisoned lock, so whether the row was minted or adopted — and under
    /// which tenant — cannot be read.
    StatePoisoned,
}

/// Why [`AiCoordRegistrar::bind_transcript_session`] declined.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TranscriptBindRefusal {
    /// Registration is gated off (`QONTINUI_SESSION_AUTOMATION_REGISTER`),
    /// the index lock is poisoned, or the `Started` write failed.
    RegistrationDisabled,
    /// The coord session id to adopt is already bound to a different key.
    CoordSessionInUse,
}

/// Registers authenticated `ClaudeSession`s into `coord.sessions` and owns the
/// runner-local `coord session_id (UUIDv7) ↔ task_run_id (UUIDv4)` index (R4).
///
/// Managed as Tauri state; cheap to clone (everything `Arc`/shared). Holds the
/// same [`OutboxWriter`] the `CoordSync` drain loop drains, so a write here is
/// pushed to coord by the existing loop.
#[derive(Clone)]
pub struct AiCoordRegistrar {
    inner: Arc<Inner>,
}

struct Inner {
    outbox: Arc<OutboxWriter>,
    machine_id: Uuid,
    /// R4 index — coord `session_id` (UUIDv7) → the session's durable
    /// `claude_session_id` (== `task_run_id` for the pinned plane; the typed
    /// `--resume` id for the sniffed plane), plus the reverse map so
    /// close/evict and caller-self resolution work without a scan. `forward`
    /// is the inject resolver Phase 1 consumes (a sniffed id simply misses in
    /// `SessionManager.get` — sniffed sessions have no inject transport);
    /// `reverse` is the lifecycle/heartbeat path keyed by what callers
    /// already hold.
    ///
    /// **Both maps are in-process only** — created empty in
    /// [`AiCoordRegistrar::new`], never rehydrated from the durable lifecycle
    /// store. A `reverse` hit therefore means "this runner process registered
    /// this session since boot", which is strictly narrower than "coord knows
    /// this session". Caller self-identification deliberately does NOT gate on
    /// it for that reason (it dropped 678 of 678 resolutions); see
    /// [`Self::session_id_for`].
    forward: Mutex<HashMap<Uuid, String>>,
    reverse: Mutex<HashMap<String, Uuid>>,
    /// The tenant each coord `session_id` registered since boot is OWNED by,
    /// resolved once at registration through `tenant_resolver`. Stamped as a
    /// top-level `tenant_id` on every session-scoped outbox row — the ones
    /// this registrar writes and the transcript emitter's `output_chunk` rows
    /// ([`AiCoordRegistrar::stamp_tenant`]) — because these sessions are not in `SessionRegistry`: without
    /// it the drain's `record_session_tenant` answers `Unresolved` for every
    /// row, and on a multi-bound device that sends the create and every
    /// heartbeat / progress / finished / closed PATCH unauthenticated — the
    /// wrong-tenant filing qontinui-runner#1702 fixed for registry sessions.
    /// The thin rows' wire bodies are rebuilt from named fields, so the
    /// stamp only picks the credential slot; it never reaches coord.
    tenants: Mutex<HashMap<Uuid, Uuid>>,
    /// The coord `session_id`s registered since boot through
    /// [`AiCoordRegistrar::register_session_in`] whose decision stated NO
    /// tenant ([`NewSessionTenant::Unstated`] or [`NewSessionTenant::Refused`];
    /// a stated one is in `tenants`). Kept beside `tenants` and evicted with
    /// it, so the session's federation ([`federation_session_tenant`]) reuses
    /// the decision — a refusal stays a refusal — instead of resolving again.
    undecided: Mutex<HashMap<Uuid, NewSessionTenant>>,
    /// The coord session ids this process ADOPTED (`bind_transcript_session`
    /// with `adopt: Some(..)`) rather than minted. For those `tenants` holds
    /// the tenant the runner STAMPS on its own rows, not the tenant coord
    /// created the row under — the runner never wrote that create body — so
    /// [`AiCoordRegistrar::recorded_row`] reports them as not observed.
    adopted: Mutex<std::collections::HashSet<Uuid>>,
    /// Resolves a new session's tenant. [`crate::session::resolve_new_session_tenant`]
    /// in production (the same source `SessionRegistry` stamps from); tests
    /// that assert on tenants inject a fixed answer
    /// ([`AiCoordRegistrar::with_tenant_resolver`]). NOT consulted by
    /// [`AiCoordRegistrar::register_session_in`] with a workdir, which decides
    /// through [`crate::session::resolve_new_session_tenant_in`] instead.
    tenant_resolver: fn() -> Option<Uuid>,
    /// Session-identity fabric Phase 1 — lifecycle store the registrar
    /// persists the coord-minted `fsh_` session handle into (next to the
    /// record's `claude_session_id`). Attached once at startup
    /// ([`AiCoordRegistrar::attach_lifecycle_store`]); unattached (tests,
    /// ephemeral registrars) → the handle mint/rebind is skipped entirely,
    /// which also keeps unit tests network-silent.
    lifecycle_store: OnceLock<Arc<crate::session::session_lifecycle_store::SessionLifecycleStore>>,
    /// The terminal plane's `claude_session_id → coord session id` lookup —
    /// the SECOND arm of [`AiCoordRegistrar::resolve_coord_session_id`].
    ///
    /// A terminal-hosted `claude` registers with coord through
    /// `SessionRegistry::register_external_with_lineage` (keyed by the harness
    /// id the PTY child was pinned to), so this registrar did not MINT its
    /// row; `reverse` holds that coord id only once transcript auto-bind has
    /// ADOPTED it (`bind_transcript_session` with `adopt: Some(..)`), which
    /// this arm must not wait for. The terminal mirrors that id onto
    /// itself (`TerminalSession::set_coord_session_id`); main.rs injects a
    /// closure that reads it back by PINNED harness id
    /// (`TerminalManager::coord_session_id_for_pinned`). A session the
    /// provider adopted after `/clear` is not looked up by terminal: it
    /// resolves as its predecessor does
    /// ([`TerminalSessionRecord::adopted_from`](crate::session::session_lifecycle_store::TerminalSessionRecord::adopted_from),
    /// walked by [`resolve_adoption_chain`]), so a `/clear` in a typed
    /// `claude --resume X` reaches X's own row and never the pane's. Injected
    /// rather than a hard `TerminalManager` dependency, so the registrar stays
    /// constructible without one (tests, ephemeral registrars). Unattached →
    /// the arm misses.
    terminal_coord_lookup: OnceLock<TerminalCoordLookup>,
    /// The pane-row owner map and each row's bind door (plan D1/D4); see
    /// [`super::pane_row_owner`]. A leaf lock.
    pane_rows: PaneRowOwners,
    /// Answers whether some LIVE terminal holds a coord row
    /// ([`PaneRowLookup::Live`] with its tenant per plan D3 and its bind
    /// instant), that none does ([`PaneRowLookup::Gone`]), or that the
    /// terminal plane could not be read ([`PaneRowLookup::Unknown`]).
    /// main.rs wires it to `TerminalManager` and
    /// `SessionRegistry::tenant_scope_of`. Unattached → no row is a live
    /// pane's, so no live-pane adoption, seam move or finish-time repair runs.
    pane_row_tenant: OnceLock<PaneRowLookupFn>,
    /// The session RUN emitter (plan
    /// `2026-10-23-session-duration-by-work-type-and-per-device-session-load`,
    /// Phase 4) — the agentic plane's half of the run ledger. A pinned
    /// (agentic) registration emits a run `start`, its [`AiCoordRegistrar::close_session`]
    /// the `end`, UNLESS the lifecycle store holds a CONFIRMED record for the
    /// same id: that record is a counted run the store already emits.
    /// Unattached (tests, ephemeral registrars) → no run rows.
    run_emitter: OnceLock<Arc<crate::session::run_record_emitter::RunRecordEmitter>>,
    /// Runs at the top of [`AiCoordRegistrar::close_session`], while the
    /// session's binding and tenant are still recorded, so a consumer can
    /// queue its last rows for the session AHEAD of the `Closed` row (plan
    /// `2026-10-09-kpi-telemetry-and-dashboards` Phase 1: the transcript
    /// tailer's final `usage_totals`). Argument: the close's `session_key`.
    /// Unattached → nothing runs.
    close_observer: OnceLock<CloseObserver>,
    /// Test-only observability for the Phase-1 handle hook: counts every
    /// DECISION to fire it ([`AiCoordRegistrar::spawn_handle_register`]),
    /// incremented BEFORE the attached-store gate — so unit tests (which
    /// never attach a store and therefore stay network-silent) can still
    /// assert the fire/no-fire decision (review W3).
    #[cfg(test)]
    handle_hook_fires: std::sync::atomic::AtomicU64,
}

/// See [`Inner::terminal_coord_lookup`]. Argument: a harness id; answers the
/// coord row of the live terminal PINNED to it.
type TerminalCoordLookup = Box<dyn Fn(&str) -> Option<Uuid> + Send + Sync>;

/// See [`Inner::pane_row_tenant`].
type PaneRowLookupFn = Box<dyn Fn(Uuid) -> PaneRowLookup + Send + Sync>;
/// See [`Inner::close_observer`].
type CloseObserver = Box<dyn Fn(&str) + Send + Sync>;

/// How many predecessors [`resolve_adoption_chain`] follows before giving up —
/// each hop is one `/clear` inside the same provider process.
pub(crate) const MAX_ADOPTION_DEPTH: usize = 8;

/// Resolve a session's coord row through its ADOPTION chain — the pure rule
/// behind [`AiCoordRegistrar::forward_finish_change`] and both late-delivery
/// paths, so production and tests run the same function.
///
/// `resolve_link` answers a single harness id's OWN coord row (in production:
/// this registrar's index, then the terminal pinned to that id). The session
/// itself is tried first; failing that, its predecessor (`adopted_from`, the
/// session it was `/clear`ed from), then THAT session's predecessor
/// (`predecessor_of`), and so on — at most [`MAX_ADOPTION_DEPTH`] hops,
/// stopping (unresolved) on a cycle. The session's own row always wins over a
/// predecessor's, so a session that later got its own registration (a typed
/// `claude --resume Y`) is never routed to the row it was cleared from.
pub(crate) fn resolve_adoption_chain<T>(
    claude_session_id: &str,
    adopted_from: Option<&str>,
    mut resolve_link: impl FnMut(&str) -> Option<T>,
    mut predecessor_of: impl FnMut(&str) -> Option<String>,
) -> Option<T> {
    let mut seen = std::collections::HashSet::new();
    let mut link = claude_session_id.to_string();
    let mut next = adopted_from.map(str::to_string);
    for _ in 0..=MAX_ADOPTION_DEPTH {
        if !seen.insert(link.clone()) {
            return None;
        }
        if let Some(found) = resolve_link(&link) {
            return Some(found);
        }
        let pred = next.take().filter(|p| !p.trim().is_empty())?;
        next = predecessor_of(&pred);
        link = pred;
    }
    None
}

impl AiCoordRegistrar {
    /// Construct from the shared session outbox + this device's `machine_id`.
    /// The outbox MUST be the same `Arc` the `CoordSync` drain loop reads.
    pub fn new(outbox: Arc<OutboxWriter>, machine_id: Uuid) -> Self {
        Self::with_tenant_resolver(
            outbox,
            machine_id,
            crate::session::resolve_new_session_tenant,
        )
    }

    /// [`Self::new`] with the new-session tenant resolver injected.
    pub(crate) fn with_tenant_resolver(
        outbox: Arc<OutboxWriter>,
        machine_id: Uuid,
        tenant_resolver: fn() -> Option<Uuid>,
    ) -> Self {
        Self {
            inner: Arc::new(Inner {
                outbox,
                machine_id,
                forward: Mutex::new(HashMap::new()),
                reverse: Mutex::new(HashMap::new()),
                tenants: Mutex::new(HashMap::new()),
                undecided: Mutex::new(HashMap::new()),
                adopted: Mutex::new(std::collections::HashSet::new()),
                tenant_resolver,
                lifecycle_store: OnceLock::new(),
                terminal_coord_lookup: OnceLock::new(),
                pane_rows: PaneRowOwners::default(),
                pane_row_tenant: OnceLock::new(),
                run_emitter: OnceLock::new(),
                close_observer: OnceLock::new(),
                #[cfg(test)]
                handle_hook_fires: std::sync::atomic::AtomicU64::new(0),
            }),
        }
    }

    /// Attach the durable lifecycle store (once, at startup) so
    /// [`Self::register_session`] can acquire the coord-minted `fsh_` session
    /// handle and persist it next to the record's `claude_session_id`
    /// (session-identity fabric Phase 1). Without it the handle mint/rebind
    /// is skipped entirely (tests, ephemeral registrars).
    pub fn attach_lifecycle_store(
        &self,
        store: Arc<crate::session::session_lifecycle_store::SessionLifecycleStore>,
    ) {
        if self.inner.lifecycle_store.set(store).is_err() {
            warn!("ai_coord_register: lifecycle store already attached — ignoring");
        }
    }

    /// Attach the session RUN emitter (once, at startup). See
    /// [`Inner::run_emitter`].
    pub fn attach_run_record_emitter(
        &self,
        emitter: Arc<crate::session::run_record_emitter::RunRecordEmitter>,
    ) {
        if self.inner.run_emitter.set(emitter).is_err() {
            warn!("ai_coord_register: run-record emitter already attached — ignoring");
        }
    }

    /// Whether the agentic plane owns `claude_session_id`'s run accounting:
    /// an emitter is attached and the lifecycle store holds no CONFIRMED
    /// record for it (a confirmed record is a counted run the store emits).
    fn agentic_run_emitter(
        &self,
        claude_session_id: &str,
    ) -> Option<&Arc<crate::session::run_record_emitter::RunRecordEmitter>> {
        let emitter = self.inner.run_emitter.get()?;
        let store_owns = self
            .inner
            .lifecycle_store
            .get()
            .and_then(|s| s.get(claude_session_id))
            .is_some_and(|r| r.confirmed_at.is_some());
        (!store_owns).then_some(emitter)
    }

    /// Attach the terminal plane's harness-id → coord-id lookup (once, at
    /// startup). See [`Inner::terminal_coord_lookup`].
    pub fn attach_terminal_coord_lookup(
        &self,
        f: impl Fn(&str) -> Option<Uuid> + Send + Sync + 'static,
    ) {
        if self.inner.terminal_coord_lookup.set(Box::new(f)).is_err() {
            warn!("ai_coord_register: terminal coord lookup already attached — ignoring");
        }
    }

    /// Attach the close observer (once, at startup). See
    /// [`Inner::close_observer`]. It runs synchronously inside
    /// [`Self::close_session`] with no registrar lock held, so it may call
    /// back into this registrar (e.g. [`Self::record_usage_totals`]).
    pub fn attach_close_observer(&self, f: impl Fn(&str) + Send + Sync + 'static) {
        if self.inner.close_observer.set(Box::new(f)).is_err() {
            warn!("ai_coord_register: close observer already attached — ignoring");
        }
    }

    /// Queue a `usage_totals` row for the coord session `session_key` is bound
    /// to (plan `2026-10-09-kpi-telemetry-and-dashboards` Phase 1). `payload`
    /// is [`crate::session::usage_totals::usage_totals_payload`]'s shape; the
    /// owning tenant is stamped on so the drain presents that tenant's slot.
    ///
    /// The coord row is resolved across every runner-hosted plane
    /// ([`Self::resolve_coord_session_id`]): this registrar's own sessions
    /// AND terminal-hosted `claude` panes pinned to `session_key`. A terminal
    /// session carries no tenant stamp here; the drain resolves its tenant
    /// from the session registry, as for its other rows.
    ///
    /// `Ok(None)` when no plane knows `session_key` — an UNCOVERED session,
    /// which the KPI layer counts as such. No binding is invented for it.
    pub fn record_usage_totals(
        &self,
        session_key: &str,
        payload: serde_json::Value,
    ) -> std::io::Result<Option<Uuid>> {
        let Some(session_id) = self.resolve_coord_session_id(session_key) else {
            return Ok(None);
        };
        let payload = self.stamp_tenant(session_id, payload);
        self.inner.outbox.record(
            self.inner.machine_id,
            session_id,
            SessionEventKind::UsageTotals,
            payload,
        )?;
        Ok(Some(session_id))
    }

    /// Queue what the closer of finished sessions decided about, or did to, the
    /// session of `session_id` (plan
    /// `2026-12-23-finished-sessions-close-themselves`). `event` goes to coord
    /// word for word. `tenant_id` is whose session it is as far as the caller
    /// knows: when its tab is gone, this registrar has forgotten it.
    pub fn record_lifecycle_event(
        &self,
        session_id: Uuid,
        tenant_id: Option<Uuid>,
        event: serde_json::Value,
    ) -> std::io::Result<()> {
        let mut payload = json!({ "event": event });
        if let Some(tenant_id) = tenant_id {
            payload["tenant_id"] = json!(tenant_id);
        }
        let payload = self.stamp_tenant(session_id, payload);
        self.inner.outbox.record(
            self.inner.machine_id,
            session_id,
            SessionEventKind::LifecycleEvent,
            payload,
        )?;
        Ok(())
    }

    /// Resolve the coord row of harness id `claude_session_id` ITSELF, across
    /// every runner-hosted plane:
    ///
    /// 1. [`Self::session_id_for`] — sessions THIS registrar registered since
    ///    boot (the AI/task-run plane and sniffed `--resume` panes);
    /// 2. the terminal plane ([`Inner::terminal_coord_lookup`]) — the live
    ///    terminal whose pinned harness id is `claude_session_id`.
    ///
    /// `None` when neither arm knows the id. One LINK of
    /// [`Self::resolve_record`]'s adoption chain.
    fn resolve_coord_session_id(&self, claude_session_id: &str) -> Option<Uuid> {
        self.session_id_for(claude_session_id)
            .or_else(|| self.pinned_terminal_row(claude_session_id, &[claude_session_id]))
    }

    /// The terminal arm, owner-checked (plan D1, "One narrowing"): the row of
    /// the live terminal PINNED to `pinned`, answered only while no owner entry
    /// on that row names an id outside `chain` — the record's own id and the
    /// predecessors walked so far. A pin whose row now runs another session
    /// (the pin was evicted by a transfer) answers `None`, so its finish is
    /// never queued to the row the pane now runs that session on; a `/clear`
    /// successor that owns the row still resolves through its predecessor's
    /// pin. Removes answers, never adds one. The ONE helper every terminal-arm
    /// call site uses.
    fn pinned_terminal_row(&self, pinned: &str, chain: &[&str]) -> Option<Uuid> {
        let row = self
            .inner
            .terminal_coord_lookup
            .get()
            .and_then(|lookup| lookup(pinned))?;
        self.row_admits_chain(row, chain).then_some(row)
    }

    /// Whether no owner entry on `row` names an id outside `chain`.
    fn row_admits_chain(&self, row: Uuid, chain: &[&str]) -> bool {
        match self.inner.pane_rows.owner_of(row) {
            None => true,
            Some(owner) => chain.iter().any(|id| id.trim() == owner),
        }
    }

    /// Resolve the coord row a lifecycle record's finished marker addresses:
    /// [`resolve_adoption_chain`] over [`Self::resolve_coord_session_id`] —
    /// the session's own row, else (for a session adopted after `/clear`)
    /// its predecessor's, recursively. Predecessors past the first are read
    /// from the attached lifecycle store (`get`, map lock only); with no
    /// store attached only the record's own `adopted_from` is followed.
    ///
    /// `bound` is a late bind in flight — `(pinned harness id, coord row)` of
    /// a terminal just wired to coord — consulted after the registrar arm and
    /// before the terminal lookup, so the bind observer resolves that pinned
    /// id without relying on the terminal already being visible to the lookup.
    fn resolve_record(
        &self,
        claude_session_id: &str,
        adopted_from: Option<&str>,
        bound: Option<(&str, Uuid)>,
    ) -> Option<Uuid> {
        let store = self.inner.lifecycle_store.get();
        let mut walked: Vec<String> = Vec::new();
        resolve_adoption_chain(
            claude_session_id,
            adopted_from,
            |id| {
                walked.push(id.to_string());
                let chain: Vec<&str> = walked.iter().map(String::as_str).collect();
                self.session_id_for(id)
                    .or_else(|| {
                        bound
                            .filter(|(pinned, _)| *pinned == id)
                            .map(|(_, c)| c)
                            .filter(|c| self.row_admits_chain(*c, &chain))
                    })
                    .or_else(|| self.pinned_terminal_row(id, &chain))
            },
            |id| store.and_then(|s| s.get(id)).and_then(|r| r.adopted_from),
        )
    }

    /// Forward a lifecycle record's finished-marker state to coord — the
    /// body of the store's finish observer (main.rs). A marked record
    /// enqueues `Finished`, an unmarked one a `working` progress row; both
    /// address the row [`Self::resolve_record`] resolves — the session's own,
    /// else its `/clear` predecessor's. A typed-resume record on a pane is
    /// NOT resolved through the pane: it has no predecessor, its own coord
    /// row is registered separately, and until it is the mark stays
    /// local-only (`NoCoordSession`) for `register_inner` to re-offer.
    ///
    /// Takes the record the observer already holds: the observer runs inside
    /// `set_finished`, after the map guard is released, so the chain walk's
    /// store reads cannot deadlock.
    pub fn forward_finish_change(
        &self,
        rec: &crate::session::session_lifecycle_store::TerminalSessionRecord,
    ) -> FinishSync {
        // The finish-time repair (plan D4): an auto-bind entry that disagrees
        // with the session's live pane row is moved onto it first, so this
        // write and every one after it address the pane row.
        let repaired = self.repair_onto_live_pane(&rec.claude_session_id);
        let resolved =
            self.resolve_record(&rec.claude_session_id, rec.adopted_from.as_deref(), None);
        // A mark the finish heal RE-ADDRESSED (plan
        // `2026-11-07-a-runner-finish-is-addressed-to-a-stale-coord-row-after-a-pane-respawn`
        // Phase 4) goes to the row coord named as live while it is unsynced —
        // never back to the stale row the in-process resolvers may still name,
        // whose ack would stamp the mark synced on it.
        let resolved = match (
            rec.finished_at,
            rec.finish_synced,
            rec.finish_coord_readdressed,
            rec.finish_coord_session_id,
        ) {
            (Some(_), false, true, Some(sent)) => {
                if resolved.is_some_and(|r| r != sent) {
                    info!(
                        "ai_coord_register: {}'s finish was re-addressed to coord session {} — \
                         sending it there, not to {:?}",
                        rec.claude_session_id, sent, resolved
                    );
                }
                Some(sent)
            }
            _ => resolved,
        };
        match rec.finished_at {
            Some(at) => {
                let sync = self.finish_session_on(
                    &rec.claude_session_id,
                    resolved,
                    Some(at),
                    rec.finish_reason.as_deref(),
                );
                // D5 for the repair: this forward IS the re-offer to the pane
                // row (`finish_forward` is held here, so the door cannot be
                // taken); record the row it went to.
                if let (Some(row), FinishSync::Queued { coord_session_id }) = (repaired, &sync) {
                    if *coord_session_id == row {
                        self.note_repaired_finish_row(&rec.claude_session_id, at, row);
                    }
                }
                sync
            }
            None => self.unfinish_session_on(&rec.claude_session_id, resolved, "working"),
        }
    }

    /// R4 — resolve a coord `session_id` to its runner `task_run_id`. The
    /// hot-path resolver Phase 1's inject consumer will call before
    /// `SessionManager.get(task_run_id)`.
    pub fn task_run_id_for(&self, session_id: &Uuid) -> Option<String> {
        self.inner
            .forward
            .lock()
            .ok()
            .and_then(|g| g.get(session_id).cloned())
    }

    /// R4 — resolve a session key to its coord `session_id` (the durable
    /// handle). Consumed by the inject-audit / observability path.
    ///
    /// **The parameter is the R4/R6 index key — `claude_session_id` — for BOTH
    /// planes, and the two keyspaces are UNIFIED.** It reads like a bug at the
    /// pinned-plane call sites, which pass a `task_run_id`; it is not. The
    /// reverse map is keyed by `claude_session_id` (`register_inner` inserts
    /// `rev.insert(claude_session_id, …)`), and the runner pins every
    /// registrar-managed session's CLI session id to its `task_run_id`, so a
    /// pinned session's `task_run_id` *is* its `claude_session_id`. The sniffed
    /// plane passes the typed `--resume` id directly. Hence `session_key`, not
    /// `task_run_id` — the old name described one caller, not the key.
    ///
    /// **In-process and non-durable.** `reverse` is constructed empty in
    /// [`AiCoordRegistrar::new`] and is never rehydrated from the lifecycle
    /// store, so a hit means "**this runner process** registered this session
    /// **since boot**", NOT "this session is known to coord". Anything that
    /// needs the latter must consult a durable source — which is why the
    /// caller-self-identification path no longer uses this as a
    /// registered-ness filter (see `mcp_api::select_lifecycle_caller`).
    pub fn session_id_for(&self, session_key: &str) -> Option<Uuid> {
        self.inner
            .reverse
            .lock()
            .ok()
            .and_then(|g| g.get(session_key).copied())
    }

    /// The coord session id of a `Started` row for `claude_session_id` that is
    /// still sitting UNDELIVERED in the outbox, if any. The R4 index is empty
    /// after a restart, so a pane whose `Started` was written before the
    /// restart and not yet drained is invisible to [`Self::session_id_for`]
    /// while coord (which has not received it) answers `unknown` — minting then
    /// would create a second row beside it. A caller about to mint asks this
    /// first and ADOPTS the answer instead.
    pub fn pending_started_session_for(&self, claude_session_id: &str) -> Option<Uuid> {
        let pending = self.inner.outbox.pending().ok()?;
        pending
            .into_iter()
            .filter(|r| r.event_kind == SessionEventKind::Started.as_str())
            .find(|r| {
                r.payload
                    .get("claude_code_session_id")
                    .and_then(|v| v.as_str())
                    == Some(claude_session_id)
            })
            .map(|r| r.session_id)
    }

    /// R1/R2 — register (or idempotently re-register) an authenticated AI
    /// session with coord. Mints a fresh coord `session_id` (UUIDv7), writes a
    /// `Started` outbox row carrying `task_run_id`, and records the R4 index.
    ///
    /// **R6 idempotency:** a re-register for a `task_run_id` already in the
    /// index is a no-op (returns the existing coord id) — a reconnect/restart
    /// never writes a duplicate `Started` row. (Coord additionally treats a
    /// 409 on `POST /sessions` as success in the drain loop.)
    ///
    /// Best-effort: a disabled gate or an outbox write error returns `None`
    /// and never disturbs the live AI session. `purpose` surfaces in the
    /// dashboard Live Sessions panel; `repo` is the optional session repo.
    ///
    /// The runner pins every registrar-managed session's CLI session id to
    /// its `task_run_id`, so the index key here IS the session's
    /// `claude_session_id` — one keyspace shared with
    /// [`Self::register_sniffed_session`] (see [`Self::register_inner`]).
    pub fn register_session(
        &self,
        task_run_id: &str,
        purpose: &str,
        repo: Option<String>,
    ) -> Option<Uuid> {
        self.register_inner(
            task_run_id,
            Some(task_run_id),
            purpose,
            repo,
            RegisterOverrides::default(),
        )
        .ok()
    }

    /// [`Self::register_session`] for a session whose spawn directory is
    /// known: its tenant follows the workspace and the repo in `workdir`
    /// ([`crate::session::resolve_new_session_tenant_in`]) rather than the
    /// machine's default, so the coord record names the tenant that owns the
    /// work and, on a multi-bound device, its writes present that tenant's
    /// device-JWT slot. A REFUSED (or undetermined) decision stamps no tenant: the writes go
    /// `TenantScope::Unresolved` (unauthenticated on a multi-bound device, the
    /// default slot on a single-bound one, where the default is the only
    /// credential there is). `workdir: None` is [`Self::register_session`]
    /// exactly.
    ///
    /// A key ALREADY registered in this process (by [`Self::register_session`]
    /// or the sniffed-resume path, R6) keeps its first registration: this
    /// call's decision is discarded, as every R6 hit discards its inputs.
    ///
    /// The tenant is decided BEFORE the R6 dedupe, so a session that is
    /// already registered pays one resolution for a no-op; registration is
    /// once per session, and the resolution is bounded.
    pub async fn register_session_in(
        &self,
        task_run_id: &str,
        purpose: &str,
        repo: Option<String>,
        workdir: Option<&std::path::Path>,
        // The run ledger's spawn facts. `Some` ⇒ this registration IS one run
        // of a `ClaudeSession` pinned to `task_run_id` (its process exit ends
        // the run); `None` ⇒ the registration is not a run of its own (a
        // unified workflow's umbrella row, whose phases are the sessions).
        spawn: Option<crate::session::run_record_emitter::SpawnFacts>,
    ) -> Option<Uuid> {
        let Some(workdir) = workdir else {
            return self
                .register_inner(
                    task_run_id,
                    Some(task_run_id),
                    purpose,
                    repo,
                    RegisterOverrides {
                        spawn,
                        ..RegisterOverrides::default()
                    },
                )
                .ok();
        };
        if !registration_enabled() {
            return None;
        }
        let decided = crate::session::resolve_new_session_tenant_in(Some(workdir)).await;
        self.register_inner(
            task_run_id,
            Some(task_run_id),
            purpose,
            repo,
            RegisterOverrides {
                decided_tenant: Some(decided),
                spawn,
                ..RegisterOverrides::default()
            },
        )
        .ok()
    }

    /// Session-identity fabric Phase 3 — register a SNIFFED interactive
    /// session (a `claude --resume <id>` / `--session-id <id>` line the
    /// operator typed into a plain terminal, lifted by
    /// [`crate::terminal::typed_resume_sniff`]) with coord, through the SAME
    /// machinery as [`Self::register_session`].
    ///
    /// Differences from the pinned plane, both derived from `task_run_id`
    /// being absent (there is no runner `SessionManager` entry for a typed
    /// session):
    ///
    /// - The `Started` payload carries NO `task_run_id`; instead it forwards
    ///   the durable anchor as `claude_code_session_id` so coord can join the
    ///   session row to commit history / transcripts.
    /// - `kind` is `terminal_claude`, NOT `agentic`. **Load-bearing:** coord's
    ///   `next_step.rs` auto-continuation targets only `agentic`/`workflow`
    ///   stale sessions — registering an OPERATOR'S interactive pane as
    ///   `agentic` would make coord eligible to autonomously "continue" it
    ///   when idle. `terminal_claude` is the existing coord-side kind for
    ///   exactly this plane and is never auto-continued.
    ///
    /// Dedupe is the same R6 index, keyed on `claude_session_id` — the
    /// pinned plane's `task_run_id` IS its `claude_session_id`, so the two
    /// planes share one keyspace and a session registered by either path
    /// no-ops in the other. The check-and-reserve is ATOMIC (one reverse-map
    /// lock acquisition, review W1), so even a restore storm racing N
    /// concurrent registrations of one session serializes to exactly one
    /// `Started` outbox row per distinct session per process lifetime
    /// (barring an outbox write failure, which rolls the reservation back
    /// for retry). Rows drain through the existing serialized `CoordSync`
    /// drain loop — zero direct HTTP from the sniff path.
    ///
    /// The Phase-1 handle hook at the end of registration fires as usual,
    /// minting/rebinding the `fsh_` handle with `task_run_id: None`. On an
    /// R6 hit it STILL fires (rebind is idempotent and re-points the
    /// handle's terminal_id at the new pane — review W3); the coord row's
    /// KIND, however, stays whatever the first registration wrote — a
    /// hand-resumed pinned session keeps `agentic` (kind transition needs
    /// coord-side support that doesn't exist; documented residual).
    pub fn register_sniffed_session(
        &self,
        claude_session_id: &str,
        purpose: &str,
        repo: Option<String>,
    ) -> Option<Uuid> {
        self.register_inner(
            claude_session_id,
            None,
            purpose,
            repo,
            RegisterOverrides::default(),
        )
        .ok()
    }

    /// Bind an interactive Claude Code session into the R4 index on request —
    /// the `POST /sessions/transcript-bind` door (plan
    /// `2026-09-28-an-author-session-holds-its-worktree-slot-until-its-pr-lands-so-idle-sessions-starve-coord-fixers`
    /// Phase 4.4). The SAME binder as [`Self::register_sniffed_session`] — one
    /// `register_inner`, one R6 dedupe, one `terminal_claude` kind — for a
    /// session the resume-sniffer never saw (a session the runner does not
    /// host, or a pane launched without a sniffable resume line).
    ///
    /// `adopt` names a `coord.sessions` row that ALREADY exists and that the
    /// CALLER has confirmed with coord belongs to this Claude session in this
    /// tenant (the route does that read; this function cannot). The index then
    /// adopts it and no `Started` row is written. An id already bound to a
    /// DIFFERENT key in this process is refused
    /// ([`TranscriptBindRefusal::CoordSessionInUse`]) — adopting it would
    /// overwrite that key's `forward` mapping and route its chunks, closes and
    /// finishes to the wrong row. `None` mints a fresh row as the sniffer does.
    ///
    /// `tenant` is the CALLER's resolved tenant (the proxy nonce's session
    /// tenant), stamped instead of the machine default; `None` falls back to
    /// the registrar's resolver exactly as every other registration does.
    ///
    /// An R6 hit returns the EXISTING id (first binding wins).
    pub fn bind_transcript_session(
        &self,
        claude_session_id: &str,
        adopt: Option<Uuid>,
        tenant: Option<Uuid>,
        resume: ResumeParams,
    ) -> Result<Uuid, TranscriptBindRefusal> {
        self.register_inner(
            claude_session_id,
            None,
            "Claude Code session (transcript bind)",
            None,
            RegisterOverrides {
                adopt,
                tenant,
                resume,
                decided_tenant: None,
                door: Some(BindDoor::Transcript),
                take_from_live_pane: false,
                // A transcript bind is a terminal session the lifecycle store
                // counts itself — never an agentic run.
                spawn: None,
            },
        )
    }

    /// [`Self::bind_transcript_session`] for a harness id a LIVE pane hosts
    /// (plan D1): adopt the pane's own row `row`, stamped with that row's
    /// tenant `tenant` (plan D3 — `Stated(t)` from the pane row's scope, else
    /// `Undetermined`, never the machine default). Any OTHER key bound to
    /// `row` (the pane's pin, adopted before the pane's process switched id)
    /// is evicted in the same critical section — no `Closed` for anything —
    /// but ONLY when an owner entry on `row` names this key. An entry naming
    /// another id, or other keys on a row this key holds by the pin seed
    /// alone, refuses [`TranscriptBindRefusal::CoordSessionInUse`] (auto-bind
    /// defers and retries). An R6 hit returns the
    /// existing id, as every registration does.
    ///
    /// Once the key is on `row`, a finish another row ACKed is re-offered to
    /// it ([`Self::reoffer_finish_to`], plan D5) — after `register_inner`'s
    /// own late delivery, whose pending row the re-offer does not duplicate.
    /// Same lock rules as [`Self::deliver_owed_finish`].
    pub fn bind_transcript_session_on_live_pane(
        &self,
        claude_session_id: &str,
        row: Uuid,
        tenant: NewSessionTenant,
        resume: ResumeParams,
    ) -> Result<Uuid, TranscriptBindRefusal> {
        let bound = self.register_inner(
            claude_session_id,
            None,
            "Claude Code session (transcript bind)",
            None,
            RegisterOverrides {
                adopt: Some(row),
                tenant: None,
                resume,
                decided_tenant: Some(tenant),
                door: Some(BindDoor::Transcript),
                take_from_live_pane: true,
                // A transcript bind is a terminal session the lifecycle store
                // counts itself — never an agentic run.
                spawn: None,
            },
        )?;
        if bound == row {
            self.reoffer_finish_to(claude_session_id, row);
        }
        Ok(bound)
    }

    /// Shared register core for the pinned (`task_run_id = Some`) and sniffed
    /// (`task_run_id = None`) planes. `claude_session_id` is the R6 dedupe /
    /// R4 index key for BOTH — the durable anchor that always exists (plan
    /// `2026-07-05-session-identity-messaging-restore-fabric.md` §2.5).
    fn register_inner(
        &self,
        claude_session_id: &str,
        task_run_id: Option<&str>,
        purpose: &str,
        repo: Option<String>,
        overrides: RegisterOverrides,
    ) -> Result<Uuid, TranscriptBindRefusal> {
        let adopt_coord_session = overrides.adopt;
        if !registration_enabled() {
            debug!(
                "ai_coord_register: disabled via QONTINUI_SESSION_AUTOMATION_REGISTER — skipping {}",
                claude_session_id
            );
            return Err(TranscriptBindRefusal::RegistrationDisabled);
        }

        // An adopted id names a coord row that already exists (see
        // `bind_transcript_session`); otherwise mint one.
        let session_id = adopt_coord_session.unwrap_or_else(crate::session::uuid_v7);
        // Only a STANDING tenant-less decision is recorded; an Undetermined one
        // is left for a later reader to ask again.
        let decided_without_tenant = overrides
            .decided_tenant
            .filter(|d| d.tenant().is_none() && d.is_standing());
        let tenant = match overrides.decided_tenant {
            Some(decided) => decided.tenant(),
            None => overrides.tenant.or_else(|| (self.inner.tenant_resolver)()),
        };
        let door = overrides.door.unwrap_or(if task_run_id.is_some() {
            BindDoor::Pinned
        } else {
            BindDoor::Sniffed
        });

        // R6 — check-AND-reserve atomically under ONE reverse-map lock
        // acquisition (review W1). `spawn_register_typed_resume` dispatches a
        // detached task per submitted PTY line, so a restore storm can race N
        // registrations of the SAME claude_session_id; a check-then-act gap
        // here would let several racers each write a Started row and orphan
        // the losers' coord rows (their reverse-map entries overwritten,
        // never closable). Reserving the freshly-minted id in the same
        // critical section guarantees exactly one winner proceeds to the
        // outbox write; losers observe the reservation and no-op with the
        // winner's id. The reservation is rolled back below if the outbox
        // write fails, so a later retry can re-register.
        let dedupe_hit = {
            let Ok(mut rev) = self.inner.reverse.lock() else {
                warn!(
                    "ai_coord_register: reverse-index lock poisoned — skipping {}",
                    claude_session_id
                );
                return Err(TranscriptBindRefusal::RegistrationDisabled);
            };
            match rev.get(claude_session_id) {
                Some(existing) => Some(*existing),
                // A live-pane adoption (plan D1) of a row another id OWNS is
                // refused: the owner entry is the seam's evidence of what
                // the pane runs, re-validated here inside the section.
                None if overrides.take_from_live_pane
                    && !self.inner.pane_rows.admits(session_id, claude_session_id) =>
                {
                    return Err(TranscriptBindRefusal::CoordSessionInUse);
                }
                // Adoption of an id another key already holds: refused in the
                // SAME critical section as the reservation, so two adopters
                // cannot both win — except a live-pane adoption whose
                // authority is an OWNER ENTRY naming this key (the seam's
                // evidence of what the pane runs now), which TAKES the row
                // (plan D1/D4): the other keys are evicted below. A take whose only authority
                // is the PIN SEED never evicts: after a `/clear` the pane's
                // pin P no longer names what the pane runs, and P's older
                // transcript must not take the row from the successor that
                // bound it — so it defers like any other contested adoption.
                None if adopt_coord_session.is_some_and(|a| {
                    rev.iter().any(|(k, v)| *v == a && k != claude_session_id)
                        && !(overrides.take_from_live_pane
                            && self.inner.pane_rows.owner_of(a).as_deref()
                                == Some(claude_session_id.trim()))
                }) =>
                {
                    if overrides.take_from_live_pane {
                        // Only the pin seed says the pane runs this key, and
                        // another key holds the row: deferred (auto-bind
                        // retries). It stays deferred until a running-id seam
                        // source names the key — for the pane's whole life if
                        // the pane has no hook and no provider-registry row —
                        // so each pair is counted once and logged apart from
                        // the generic deferral.
                        if pane_transfer::note_pin_seed_take_deferred(session_id, claude_session_id)
                        {
                            info!(
                                "ai_coord_register: deferred: pin seed contested — {} holds \
                                 coord session {} only by its pane's pin, and another key is \
                                 bound there; not evicting it. It stays deferred until the \
                                 provider registry or the SessionStart hook names {} on that \
                                 row — for the pane's life if it has neither",
                                claude_session_id, session_id, claude_session_id
                            );
                        } else {
                            debug!(
                                "ai_coord_register: deferred again: pin seed contested — {} on {}",
                                claude_session_id, session_id
                            );
                        }
                    }
                    return Err(TranscriptBindRefusal::CoordSessionInUse);
                }
                None => {
                    if overrides.take_from_live_pane {
                        self.evict_other_keys_on(&mut rev, session_id, claude_session_id);
                    }
                    rev.insert(claude_session_id.to_string(), session_id);
                    self.inner.pane_rows.set_door(session_id, door);
                    // Record the tenant in the SAME critical section: the id
                    // is resolvable through `session_id_for` from here on, so
                    // a concurrent heartbeat / progress / transcript row must
                    // already find its tenant.
                    if let (Some(t), Ok(mut tenants)) = (tenant, self.inner.tenants.lock()) {
                        tenants.insert(session_id, t);
                    }
                    if let (Some(d), Ok(mut undecided)) =
                        (decided_without_tenant, self.inner.undecided.lock())
                    {
                        undecided.insert(session_id, d);
                    }
                    if adopt_coord_session.is_some() {
                        // Written THROUGH a poisoned lock rather than skipped:
                        // a skipped insert would let `recorded_row` report an
                        // adopted row as minted here. The poison itself stays
                        // set, so readers report the state as poisoned.
                        let mut adopted = self.inner.adopted.lock().unwrap_or_else(|p| {
                            warn!(
                                "ai_coord_register: adopted-row set lock poisoned — recording {} anyway",
                                session_id
                            );
                            p.into_inner()
                        });
                        adopted.insert(session_id);
                    }
                    None
                }
            }
        };
        if let Some(existing) = dedupe_hit {
            if task_run_id.is_none() {
                // Sniffed-plane R6 hit (review W3): the operator re-typed a
                // resume line for an already-registered session — most often
                // a hand-resume of a PINNED session (`claude --resume
                // <task_run_id>`), which keeps the coord row's original kind
                // (`agentic`; a coord-side kind transition needs server
                // support that doesn't exist — documented residual). Fire
                // the handle hook anyway: the server-side rebind is
                // idempotent and refreshes the handle's terminal_id to the
                // NEW pane (the sniff's record_open ran before this call).
                // Info (not debug): this is a plane-crossing event worth
                // seeing in the log.
                info!(
                    "ai_coord_register: sniffed re-register of {} (already coord session {}) — \
                     no new row; refiring handle rebind for the new terminal",
                    claude_session_id, existing
                );
                self.spawn_handle_register(
                    claude_session_id,
                    existing,
                    None,
                    super::session_handle::name_alias(purpose),
                );
            } else {
                debug!(
                    "ai_coord_register: {} already registered as coord session {} — no-op",
                    claude_session_id, existing
                );
            }
            return Ok(existing);
        }

        let now = chrono::Utc::now();
        // Intent shape mirrors `coord.sessions.intent` (JSONB) — purpose is
        // required (min 3 chars coord-side); fall back to a stable default so a
        // blank chat name never trips coord's intent validation.
        let purpose = {
            let t = purpose.trim();
            if t.len() >= 3 {
                t.to_string()
            } else {
                "AI session".to_string()
            }
        };
        // Captured before `purpose` moves into the intent JSON — forwarded as
        // the fabric handle's human `name` alias below.
        let name_alias = super::session_handle::name_alias(&purpose);
        let mut intent = json!({ "purpose": purpose });
        if let Some(r) = repo.as_ref() {
            intent["repo"] = json!(r);
        }

        // The `Started` payload is the create-body shape `rebuild_create_body`
        // relabels for `POST /sessions`. Its top-level `tenant_id` is the
        // session's owning tenant, resolved exactly as `SessionRegistry`
        // stamps its own sessions (the machine pin, else — unpinned — the
        // paired default binding); it names the create body's tenant AND the
        // device-JWT slot the drain presents. `None` (an unresolvable or
        // unpaired machine) omits it and falls back to the drain's pin-only
        // default, as before. Kind: `agentic` for the pinned
        // plane, `terminal_claude` for sniffed interactive panes (see
        // `register_sniffed_session` — coord must never auto-continue an
        // operator's own terminal).
        let kind = if task_run_id.is_some() {
            SessionKind::Agentic
        } else {
            SessionKind::TerminalClaude
        };
        let mut payload = json!({
            "id": session_id,
            "kind": kind.as_str(),
            "intent": intent,
            "state": "active",
            "started_at": now,
        });
        if let Some(t) = tenant {
            payload["tenant_id"] = json!(t);
        }
        if let Some(trid) = task_run_id {
            // Pinned plane: forward the SessionManager key so coord persists
            // `coord.sessions.task_run_id` for inject-target resolution.
            payload["task_run_id"] = json!(trid);
        }
        // BOTH planes forward the durable Claude session id
        // (`rebuild_create_body` passes it through as a first-class field;
        // coord tolerates its absence elsewhere). This is what makes the
        // session ADDRESSABLE: coord's `create_session` upserts
        // `coord.agent_sessions(id = claude_code_session_id, device_id)`, and
        // that row is what the mailbox scopes on and what the fabric's
        // handle register must present as `agent_session_id`
        // (`session_on_device`, fail-closed).
        //
        // It used to be sent on the SNIFFED plane only, so pinned/agentic
        // sessions had a `coord.sessions` row and NO `coord.agent_sessions`
        // row — unaddressable, and their handle register refused 403.
        //
        // Guarded on the anchor parsing as a UUID: coord types the field
        // `Option<Uuid>`, so a non-uuid anchor would fail deserialization of
        // the WHOLE create body and break session registration itself. A
        // non-uuid anchor simply omits the field, exactly as before.
        if uuid::Uuid::parse_str(claude_session_id.trim()).is_ok() {
            payload["claude_code_session_id"] = json!(claude_session_id);
        }
        // Resume parameters (unfinished-resume Phase 1) — optional on the wire,
        // so a coord that predates them ignores the keys.
        if let Some(a) = overrides
            .resume
            .account_label
            .as_deref()
            .filter(|a| !a.is_empty())
        {
            payload["account_label"] = json!(a);
        }
        if let Some(c) = overrides
            .resume
            .config_dir
            .as_deref()
            .filter(|c| !c.is_empty())
        {
            payload["config_dir"] = json!(c);
        }

        // An ADOPTED row already exists coord-side, so writing `Started` for
        // it would at best be absorbed by the drain's 409 handling and at
        // worst overwrite the row's intent — skip it; the index insert below
        // is the whole binding.
        let started = if adopt_coord_session.is_some() {
            // The create path is where coord stamps `account_label` /
            // `config_dir`, and an adoption has none — so an adopted row would
            // never carry them. Send them as a `state_change` PATCH instead
            // (coord stamps them there under the caller's own tenant + device,
            // with the create path's validation). Best-effort: a failed write
            // never undoes the binding.
            if let Some(payload) = adopted_resume_patch(session_id, &overrides.resume) {
                let payload = self.stamp_tenant(session_id, payload);
                if let Err(e) = self.inner.outbox.record(
                    self.inner.machine_id,
                    session_id,
                    SessionEventKind::StateChange,
                    payload,
                ) {
                    warn!(
                        "ai_coord_register: resume-parameter write for adopted row {} failed \
                         (best-effort): {}",
                        session_id, e
                    );
                }
            }
            Ok(())
        } else {
            self.inner
                .outbox
                .record(
                    self.inner.machine_id,
                    session_id,
                    SessionEventKind::Started,
                    payload,
                )
                .map(|_| ())
        };
        if let Err(e) = started {
            warn!(
                "ai_coord_register: outbox Started write failed for {} (best-effort): {}",
                claude_session_id, e
            );
            // Roll back the W1 reservation (only if it is still ours — a
            // concurrent close_session can't have replaced it, but guard
            // anyway) so a later retry can re-register.
            if let Ok(mut rev) = self.inner.reverse.lock() {
                if rev.get(claude_session_id) == Some(&session_id) {
                    rev.remove(claude_session_id);
                }
            }
            self.evict_tenant(session_id);
            return Err(TranscriptBindRefusal::RegistrationDisabled);
        }

        // Finalize the R4 index: the reverse entry was reserved atomically
        // above; add the forward entry now that the outbox write is durable.
        if let Ok(mut fwd) = self.inner.forward.lock() {
            fwd.insert(session_id, claude_session_id.to_string());
        }

        info!(
            "ai_coord_register: registered AI session {} as coord session {} (kind={})",
            claude_session_id,
            session_id,
            kind.as_str()
        );

        // Session-identity fabric Phase 1 — acquire/rebind the stable `fsh_`
        // session handle for this session. `claude_session_id` is the durable
        // anchor the registry mints/rebinds on — for the pinned plane it
        // equals `task_run_id` (each call site passes `CliSessionContext {
        // cli_session_id: task_run_id, .. }`); for the sniffed plane it is
        // the id lifted from the typed `--resume`/`--session-id` flag and
        // `task_run_id` rides as `None`. Running on every FRESH registration
        // also covers restore for free: a restarted runner re-registers each
        // resumed session (the R4 dedup index is in-memory, lost on restart),
        // and the server-side rebind keyed on `claude_session_id` refreshes
        // `current_agent_session_id` on the existing handle row.
        self.spawn_handle_register(claude_session_id, session_id, task_run_id, name_alias);

        // Run ledger, agentic plane: a FRESH pinned registration that states
        // spawn facts is a run start (its `ClaudeSession`'s process exit ends
        // it — `run_record_emitter::agentic_process_exited`). The sniffed plane
        // is a terminal session the lifecycle store counts itself; an adoption
        // binds a row that already exists.
        if task_run_id.is_some() && adopt_coord_session.is_none() && overrides.spawn.is_some() {
            if let Some(emitter) = self.agentic_run_emitter(claude_session_id) {
                emitter.agentic_start(
                    claude_session_id,
                    overrides.spawn.clone(),
                    tenant.map(|t| t.to_string()),
                    Some(session_id),
                );
            }
        }

        // A finished marker set while this session had no coord row in this
        // process (before its first registration, or before a runner restart
        // emptied the non-durable R4 index) enqueued nothing. Now that the row
        // exists, deliver the write it still owes — this session's own, and
        // any session `/clear`ed from it whose chain resolves here — queued
        // AFTER `Started`, so the per-session seq chain PATCHes a row coord
        // has created.
        self.deliver_owed_to(session_id, None);

        Ok(session_id)
    }

    /// Fire the Phase-1 `fsh_` handle mint/rebind for `claude_session_id`,
    /// best-effort on a detached thread (NEVER fails the caller; coord may not
    /// serve the route yet). Gated on an ATTACHED lifecycle store (main.rs
    /// attaches at boot) — which also keeps unit-test registrars (never
    /// attached) network-silent. Shared by the fresh-registration path and the
    /// sniffed-plane R6-hit rebind (review W3).
    ///
    /// `coord_session_id` is this boot's `coord.sessions.id` — carried for the
    /// correlation log ONLY. It is deliberately NOT the wire
    /// `agent_session_id`: coord gates that field fail-closed through
    /// `session_on_device` against `coord.agent_sessions`, where the
    /// per-boot `coord.sessions` uuid never appears, so presenting it earned a
    /// `403` on every call and left the registry empty. The addressable id is
    /// the anchor itself — see `session_handle`'s module docs for the
    /// both-sides-of-the-wire proof.
    fn spawn_handle_register(
        &self,
        claude_session_id: &str,
        coord_session_id: Uuid,
        task_run_id: Option<&str>,
        name: Option<String>,
    ) {
        // Counted BEFORE the store gate so network-silent unit tests can
        // observe the fire decision (see `Inner::handle_hook_fires`).
        #[cfg(test)]
        self.inner
            .handle_hook_fires
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let Some(agent_session_id) =
            super::session_handle::agent_session_id_for_anchor(claude_session_id)
        else {
            return; // non-uuid anchor — counted inside, never silent
        };
        if let Some(store) = self.inner.lifecycle_store.get().cloned() {
            let record = store.get(claude_session_id);
            let terminal_id = record
                .as_ref()
                .map(|r| r.terminal_id.clone())
                .filter(|t| !t.trim().is_empty());
            // §7's precondition: a live runner terminal backs this handle.
            // The store's view is the honest one available here — an OPEN
            // record with a terminal bound. A session with no record at all
            // (an AI subprocess with no terminal-grid row) is NOT promptable.
            let promptable = record
                .as_ref()
                .is_some_and(|r| r.state == "open" && !r.terminal_id.trim().is_empty());
            debug!(
                claude_session_id,
                coord_session_id = %coord_session_id,
                agent_session_id = %agent_session_id,
                promptable,
                "ai_coord_register: firing fabric handle register"
            );
            super::session_handle::spawn_register(
                store,
                super::session_handle::HandleRegisterRequest {
                    claude_session_id: claude_session_id.to_string(),
                    agent_session_id,
                    task_run_id: task_run_id.map(str::to_string),
                    terminal_id,
                    name,
                    machine_id: Some(self.inner.machine_id),
                    promptable,
                },
            );
        }
    }

    /// Test-only: how many times the Phase-1 handle hook fired (decision
    /// count, pre-store-gate — see `Inner::handle_hook_fires`).
    #[cfg(test)]
    fn handle_hook_fire_count(&self) -> u64 {
        self.inner
            .handle_hook_fires
            .load(std::sync::atomic::Ordering::Relaxed)
    }

    /// Commit ↔ session lineage push-report (plan
    /// `2026-06-07-coord-commit-session-lineage.md`, Population path 2). Enqueue
    /// a `commit_report` outbox row carrying `{repo, branch, shas}`. The drain
    /// loop POSTs it to `POST /coord/commits/report`; coord resolves the
    /// session server-side from `(repo, branch)`, so the body carries NO session
    /// id.
    ///
    /// The outbox keys its monotonic `seq` on `(machine_id, session_id)`, but
    /// commit reports have no real session — we mint a **deterministic** UUIDv5
    /// from `(repo, branch)` so all reports for one branch share a seq lane
    /// (stable ordering, idempotent replay) without colliding across branches.
    /// Coord never reads this id.
    ///
    /// Best-effort and gated on `QONTINUI_COMMIT_LINEAGE_REPORT` (default ON);
    /// a disabled gate, empty `shas`, or an outbox write error is a silent
    /// no-op that never disturbs the live session.
    pub fn report_commits(&self, repo: &str, branch: &str, shas: Vec<String>) {
        if !crate::terminal::commit_report::report_enabled() {
            return;
        }
        let shas: Vec<String> = shas.into_iter().filter(|s| !s.trim().is_empty()).collect();
        if shas.is_empty() {
            return;
        }

        // Deterministic per-(repo, branch) synthetic session id for the outbox
        // seq lane. URL namespace + "repo/branch" key.
        let session_id = Uuid::new_v5(
            &Uuid::NAMESPACE_URL,
            format!("commit-report:{repo}:{branch}").as_bytes(),
        );
        let payload = json!({
            "repo": repo,
            "branch": branch,
            "shas": shas,
        });

        match self.inner.outbox.record(
            self.inner.machine_id,
            session_id,
            SessionEventKind::CommitReport,
            payload,
        ) {
            Ok(_) => info!(
                "ai_coord_register: enqueued commit report for {}@{} ({} sha(s))",
                repo,
                branch,
                shas.len()
            ),
            Err(e) => warn!(
                "ai_coord_register: outbox CommitReport write failed for {}@{} (best-effort): {}",
                repo, branch, e
            ),
        }
    }

    /// Sensitive-action notification (plan
    /// `2026-09-18-notifications-are-agent-actions-and-alerts-are-agent-work`,
    /// Phase 9). Enqueue an `agent_notification` outbox row whose payload is
    /// the `POST /coord/agent-notifications` body, verbatim — built by
    /// [`crate::terminal::commit_report::DetectedAction::body`].
    ///
    /// `lane` is the outbox seq lane
    /// ([`crate::terminal::commit_report::agent_notification_lane`]): one per
    /// transcript, so a session's notifications drain in the order its actions
    /// happened. Coord never reads it.
    ///
    /// Best-effort and gated on `QONTINUI_AGENT_ACTION_NOTIFY` (default ON); a
    /// disabled gate or an outbox write error is a logged no-op.
    pub fn report_agent_notification(&self, lane: Uuid, body: serde_json::Value) {
        if !crate::terminal::commit_report::action_notify_enabled() {
            return;
        }
        let action = body
            .get("action")
            .and_then(|a| a.as_str())
            .unwrap_or("?")
            .to_string();
        let artifact = body
            .get("artifact")
            .and_then(|a| a.as_str())
            .unwrap_or("?")
            .to_string();
        match self.inner.outbox.record(
            self.inner.machine_id,
            lane,
            SessionEventKind::AgentNotification,
            body,
        ) {
            Ok(_) => info!(
                "ai_coord_register: enqueued agent notification ({} {})",
                action, artifact
            ),
            Err(e) => warn!(
                "ai_coord_register: outbox AgentNotification write failed for {} {} (best-effort; the action already happened): {}",
                action, artifact, e
            ),
        }
    }

    /// Stamp `session_id`'s owning tenant (see [`Inner::tenants`]) onto a thin
    /// row's payload, so the drain presents that tenant's credential slot.
    /// A session with no recorded tenant is left unstamped. Also used by the
    /// transcript emitter, whose `output_chunk` rows belong to these sessions
    /// but are not written here. Only for rows whose wire body is rebuilt
    /// from named fields — never a row the drain forwards verbatim.
    pub(crate) fn stamp_tenant(
        &self,
        session_id: Uuid,
        mut payload: serde_json::Value,
    ) -> serde_json::Value {
        let tenant = self
            .inner
            .tenants
            .lock()
            .ok()
            .and_then(|g| g.get(&session_id).copied());
        if let Some(t) = tenant {
            payload["tenant_id"] = json!(t);
        }
        payload
    }

    /// The tenant decision `session_key`'s registration recorded, if it
    /// recorded one: the stamped tenant (see [`Inner::tenants`]), else a
    /// tenant-less decision from [`Self::register_session_in`] (see
    /// [`Inner::undecided`]). `None` when this process has not registered it,
    /// or registered it without deciding (plain [`Self::register_session`]
    /// with no tenant resolved).
    pub(crate) fn recorded_decision(&self, session_key: &str) -> Option<NewSessionTenant> {
        let session_id = self.session_id_for(session_key)?;
        let stated = self
            .inner
            .tenants
            .lock()
            .ok()
            .and_then(|g| g.get(&session_id).copied());
        match stated {
            Some(t) => Some(NewSessionTenant::Stated(t)),
            None => self
                .inner
                .undecided
                .lock()
                .ok()
                .and_then(|g| g.get(&session_id).copied()),
        }
    }

    /// Drop `session_id`'s per-row state: its tenant decision (`tenants` /
    /// `undecided`), its adopted mark (`adopted`) and its bind door.
    fn evict_tenant(&self, session_id: Uuid) {
        self.inner.pane_rows.forget_door(session_id);
        // Through a poisoned lock, as the insert side writes: a skipped
        // removal would leave a stale mark for a later row under this id.
        self.inner
            .tenants
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .remove(&session_id);
        self.inner
            .undecided
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .remove(&session_id);
        self.inner
            .adopted
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .remove(&session_id);
    }

    /// The tenant `session_key`'s coord session was recorded under at
    /// registration (see [`Inner::tenants`]), or `None` when this process has
    /// not registered it or no tenant resolved. `session_key` is the R4 index
    /// key — see [`Self::session_id_for`].
    pub(crate) fn recorded_tenant(&self, session_key: &str) -> Option<Uuid> {
        let session_id = self.session_id_for(session_key)?;
        self.inner
            .tenants
            .lock()
            .ok()
            .and_then(|g| g.get(&session_id).copied())
    }

    /// What this registrar's OWN index holds for `session_key`'s coord row:
    /// `None` when it has not registered it since boot; otherwise the row id
    /// and whether it was MINTED here (with the create body's tenant) or
    /// ADOPTED (an existing coord row bound by id, whose create-time tenant the
    /// runner never wrote). A poisoned per-row state lock answers
    /// [`RecordedRowOrigin::StatePoisoned`] — never a guess either way.
    /// In-process only — no I/O.
    pub(crate) fn recorded_row(&self, session_key: &str) -> Option<RecordedCoordRow> {
        let coord_session_id = self.session_id_for(session_key)?;
        // One lock at a time (`.ok()` drops a poisoned guard at once), so this
        // read never holds both per-row locks.
        let adopted = self
            .inner
            .adopted
            .lock()
            .ok()
            .map(|g| g.contains(&coord_session_id));
        let tenant = self
            .inner
            .tenants
            .lock()
            .ok()
            .map(|g| g.get(&coord_session_id).copied());
        let origin = match (adopted, tenant) {
            (Some(true), _) => RecordedRowOrigin::Adopted,
            (Some(false), Some(tenant)) => RecordedRowOrigin::Minted { tenant },
            _ => RecordedRowOrigin::StatePoisoned,
        };
        Some(RecordedCoordRow {
            coord_session_id,
            origin,
        })
    }

    /// The coord row a lifecycle record resolves to, by the same adoption-chain
    /// rule as [`Self::resolve_record`] (the session's own row first, else its
    /// `/clear` predecessor's, recursively): each link is this registrar's own
    /// entry ([`Self::recorded_row`]), else the live terminal pinned to that
    /// link ([`RecordedRowOrigin::TerminalPinned`]). `None` when no link
    /// resolves. In-process only — no I/O.
    pub(crate) fn recorded_row_for_record(
        &self,
        claude_session_id: &str,
        adopted_from: Option<&str>,
    ) -> Option<RecordedCoordRow> {
        self.recorded_row_for_record_pinned(claude_session_id, adopted_from, None)
            .0
    }

    /// [`Self::recorded_row_for_record`], also reporting whether any link the
    /// walk VISITED is `pin` (the hosting terminal's pinned session id). The
    /// walk stops at the first link that resolves, so the flag covers the whole
    /// chain exactly when the row is `None` — the only case its caller uses it
    /// for (naming the reason of a miss). `None` / an empty pin is never
    /// matched. In-process only — no I/O.
    pub(crate) fn recorded_row_for_record_pinned(
        &self,
        claude_session_id: &str,
        adopted_from: Option<&str>,
        pin: Option<&str>,
    ) -> (Option<RecordedCoordRow>, bool) {
        let store = self.inner.lifecycle_store.get();
        let pin = pin.map(str::trim).filter(|p| !p.is_empty());
        let mut pinned_link = false;
        let mut walked: Vec<String> = Vec::new();
        let row = resolve_adoption_chain(
            claude_session_id.trim(),
            adopted_from,
            |id| {
                if pin == Some(id.trim()) {
                    pinned_link = true;
                }
                walked.push(id.to_string());
                let chain: Vec<&str> = walked.iter().map(String::as_str).collect();
                self.recorded_row(id).or_else(|| {
                    self.pinned_terminal_row(id, &chain)
                        .map(|coord_session_id| RecordedCoordRow {
                            coord_session_id,
                            origin: RecordedRowOrigin::TerminalPinned,
                        })
                })
            },
            |id| store.and_then(|s| s.get(id)).and_then(|r| r.adopted_from),
        );
        (row, pinned_link)
    }

    /// R3 — emit a coord heartbeat for the AI session backing `task_run_id`,
    /// driven by **operator interaction** (called from `send_user_message`)
    /// and by **transcript activity** (`SessionTranscriptTailer::admit`, at
    /// most once a minute per key, for a terminal-hosted pane that never
    /// reaches `send_user_message`). These are the ONLY heartbeats these
    /// sessions ever get, so an idle session ages to `stale` at coord's
    /// threshold. No-op (silently) if the session was never registered or the
    /// gate is off.
    ///
    /// Returns whether a `Heartbeat` row was RECORDED in the outbox: `false`
    /// when the key has no binding (never registered, or evicted since the
    /// caller looked) or the outbox write failed. Queued is all it can say —
    /// whether coord then applies the row is decided downstream. Callers that
    /// only need the side effect may ignore it.
    pub fn heartbeat_on_interaction(&self, task_run_id: &str) -> bool {
        let Some(session_id) = self.session_id_for(task_run_id) else {
            return false;
        };
        // Run ledger: the agentic run's last known activity, which is where a
        // run a stopped runner left open is later ended.
        if let Some(emitter) = self.inner.run_emitter.get() {
            emitter.agentic_touch(task_run_id);
        }
        let payload = self.stamp_tenant(
            session_id,
            json!({ "id": session_id, "at": chrono::Utc::now() }),
        );
        if let Err(e) = self.inner.outbox.record(
            self.inner.machine_id,
            session_id,
            SessionEventKind::Heartbeat,
            payload,
        ) {
            warn!(
                "ai_coord_register: outbox Heartbeat write failed for {} (best-effort): {}",
                task_run_id, e
            );
            false
        } else {
            debug!(
                "ai_coord_register: interaction heartbeat for {} (coord {})",
                task_run_id, session_id
            );
            true
        }
    }

    /// Advance this session's **work-progress** clock
    /// (`coord.sessions.last_progress_at`) on operator interaction — a sibling
    /// of [`Self::heartbeat_on_interaction`], called from the same
    /// `send_user_message` work-activity boundary. Plan
    /// `2026-06-25-session-progress-reporting-and-agent-session-linkage.md`.
    ///
    /// This is the missing *producer* the prior plan's session-stall watcher
    /// was starved of: it advances `last_progress_at` on the **work axis**,
    /// orthogonal to the liveness `Heartbeat` (a session can hold a claim yet
    /// stop advancing — the watcher flips such a session to `stalled`). The
    /// `Progress` outbox row drains to `PATCH /sessions/:id {progress:{…}}`;
    /// coord stamps `last_progress_at = now()` (we send no explicit timestamp).
    ///
    /// No-op (silently) if the session was never registered — which is also how
    /// the `QONTINUI_SESSION_AUTOMATION_REGISTER` kill switch disables it: a
    /// disabled session has no R4 index entry, so this resolves to `None`.
    /// Best-effort throughout — a write failure never disturbs the live session.
    ///
    /// **An interaction REVIVES a finished session**, and coord already reads
    /// it that way (a `working` report moves its row off `finished`). So a
    /// local finished mark is cleared FIRST, through `set_finished`, before
    /// the `working` row is queued: a mark left finished locally while coord
    /// reads `working` is exactly what the finish heal
    /// (`session::finish_heal`) would re-finish, since a `working` re-assertion
    /// over a row the lost finish never moved does not advance coord's
    /// `since` (plan
    /// `2026-11-05-finish-synced-is-stamped-on-a-2xx-that-did-not-move-session-status`,
    /// D3). A planned-restart drain is NOT an interaction — it calls
    /// [`Self::progress_on_drain`].
    pub fn progress_on_interaction(&self, task_run_id: &str) {
        let Some(session_id) = self.session_id_for(task_run_id) else {
            return;
        };
        // The unmark's own observer already queues the `working` row to the
        // same coord row; queue a second only when it did not (no store, no
        // finished mark, a failed write, or a different/unresolved row).
        if self.revive_local_mark(task_run_id) == Some(session_id) {
            return;
        }
        self.enqueue_working(task_run_id, session_id);
    }

    /// The drain's progress bump for a session preserved across a planned
    /// restart (`drain.rs`). Unlike [`Self::progress_on_interaction`] it is no
    /// revival: a session whose local mark is FINISHED gets no `working` row
    /// at all (it would revive coord's row behind the operator's back), and
    /// its mark is left alone. No-op for an unregistered session.
    pub fn progress_on_drain(&self, task_run_id: &str) {
        let Some(session_id) = self.session_id_for(task_run_id) else {
            return;
        };
        if self.local_mark_finished(task_run_id) {
            debug!(
                "ai_coord_register: drain progress skipped for {} — its local mark is finished",
                task_run_id
            );
            return;
        }
        self.enqueue_working(task_run_id, session_id);
    }

    /// Whether the attached lifecycle store holds a finished mark for `id`.
    fn local_mark_finished(&self, claude_session_id: &str) -> bool {
        self.inner
            .lifecycle_store
            .get()
            .and_then(|s| s.get(claude_session_id))
            .is_some_and(|r| r.finished_at.is_some())
    }

    /// Clear a local finished mark on revival, through the one funnel
    /// (`set_finished`), whose finish observer queues the unmark's own
    /// `working` row. Returns the coord row that `working` row was queued to,
    /// or `None` when none was (no store, no finished mark, a failed clear, or
    /// the unmark stayed local-only) — so the caller queues exactly one.
    /// Lock order: takes the store's `finish_forward`, so it must not run
    /// under any store or registrar lock — the interaction callers hold none.
    fn revive_local_mark(&self, claude_session_id: &str) -> Option<Uuid> {
        let store = self.inner.lifecycle_store.get()?;
        if !self.local_mark_finished(claude_session_id) {
            return None;
        }
        match store.set_finished(claude_session_id, false, None) {
            Ok(out) => {
                info!(
                    "ai_coord_register: interaction revived {} — its local finished mark is \
                     cleared before the working report",
                    claude_session_id
                );
                match out.coord {
                    FinishSync::Queued { coord_session_id } => Some(coord_session_id),
                    _ => None,
                }
            }
            Err(e) => {
                warn!(
                    "ai_coord_register: could not clear the finished mark of revived {}: {:?}",
                    claude_session_id, e
                );
                None
            }
        }
    }

    /// Queue the `working` progress row for an interaction / drain bump.
    fn enqueue_working(&self, task_run_id: &str, session_id: Uuid) {
        // Minimal body: `session_status="working"`. Coord stamps
        // `last_progress_at=now()` on receipt (no explicit `last_progress_at`
        // or `progress_detail` sent — the interaction itself is the signal).
        let payload = self.stamp_tenant(
            session_id,
            json!({ "id": session_id, "session_status": "working" }),
        );
        if let Err(e) = self.inner.outbox.record(
            self.inner.machine_id,
            session_id,
            SessionEventKind::Progress,
            payload,
        ) {
            warn!(
                "ai_coord_register: outbox Progress write failed for {} (best-effort): {}",
                task_run_id, e
            );
        } else {
            debug!(
                "ai_coord_register: interaction progress for {} (coord {})",
                task_run_id, session_id
            );
        }
    }

    /// Tell coord this session's WORK is finished — the producer for the
    /// `Finished` outbox row (plan
    /// `2026-09-01-session-finished-marker-and-unfinished-resume` §5.2).
    ///
    /// Called from the lifecycle store's finish observer after
    /// `SessionLifecycleStore::set_finished` durably writes the local marker.
    /// The row drains to the path-addressed `PATCH /sessions/:id
    /// {progress:{session_status:"finished"}}`, and its payload carries
    /// `claude_session_id` so the drain's ACK can stamp `finish_synced` back
    /// onto the local record — the discriminator the boot reconcile turns on.
    ///
    /// `finished_at` rides in the payload too, so a late ACK for an older mark
    /// cannot stamp a newer one synced (`mark_finish_synced`), and the drain
    /// sends it to coord as the PATCH's `last_progress_at`, so coord dates the
    /// finish at the mark rather than at the drain.
    ///
    /// The coord id is resolved across every runner-hosted plane
    /// ([`Self::resolve_coord_session_id`]). Returns [`FinishSync::Queued`]
    /// naming the coord row the write is addressed to, or
    /// [`FinishSync::LocalOnly`] when nothing was enqueued: no plane knows a
    /// coord session for this id (`NoCoordSession`), or the outbox write
    /// failed (`OutboxWriteFailed`). The local marker then stays unsynced,
    /// which is the honest state — never a fabricated ACK — and it is
    /// re-enqueued when the session later gets a coord row
    /// ([`Self::register_inner`] for this registrar's planes,
    /// [`Self::deliver_owed_finish`] for the terminal plane). Best-effort;
    /// never disturbs the session.
    pub fn finish_session(&self, claude_session_id: &str, finished_at: Option<i64>) -> FinishSync {
        let resolved = self.resolve_coord_session_id(claude_session_id);
        self.finish_session_on(claude_session_id, resolved, finished_at, None)
    }

    /// [`Self::finish_session`] against an already-resolved coord row
    /// (`None` = nothing resolved: the mark stays local-only).
    fn finish_session_on(
        &self,
        claude_session_id: &str,
        resolved: Option<Uuid>,
        finished_at: Option<i64>,
        finish_reason: Option<&str>,
    ) -> FinishSync {
        let Some(session_id) = resolved else {
            warn!(
                "ai_coord_register: finished marker for {} stays local-only — no coord \
                 session resolves for it on any runner plane",
                claude_session_id
            );
            return FinishSync::LocalOnly(LocalOnlyReason::NoCoordSession);
        };
        self.enqueue_finished(claude_session_id, session_id, finished_at, finish_reason)
    }

    /// Enqueue the `Finished` row for `claude_session_id`, addressed to the
    /// already-resolved coord `session_id`.
    fn enqueue_finished(
        &self,
        claude_session_id: &str,
        session_id: Uuid,
        finished_at: Option<i64>,
        finish_reason: Option<&str>,
    ) -> FinishSync {
        let payload = self.stamp_tenant(
            session_id,
            json!({
                "id": session_id,
                "claude_session_id": claude_session_id,
                "finished_at": finished_at,
                "finish_reason": finish_reason,
            }),
        );
        match self.inner.outbox.record(
            self.inner.machine_id,
            session_id,
            SessionEventKind::Finished,
            payload,
        ) {
            Ok(_) => {
                info!(
                    "ai_coord_register: finished marker queued for {} (coord {})",
                    claude_session_id, session_id
                );
                FinishSync::Queued {
                    coord_session_id: session_id,
                }
            }
            Err(e) => {
                warn!(
                    "ai_coord_register: outbox Finished write failed for {} (best-effort): {}",
                    claude_session_id, e
                );
                FinishSync::LocalOnly(LocalOnlyReason::OutboxWriteFailed)
            }
        }
    }

    /// Late binding for the TERMINAL plane: terminal `terminal_id` (pinned to
    /// harness id `pinned_session_id`) has just been wired to coord session
    /// `coord_session_id`. For every lifecycle record holding a finished mark
    /// coord has not ACKed whose chain RESOLVES to that pinned id — the
    /// pinned session's own record, and any session adopted after `/clear`
    /// from it, directly or through further clears
    /// ([`resolve_adoption_chain`]) — deliver the write it still owes,
    /// addressed to that row. The terminal-plane twin of the re-enqueue at
    /// the end of [`Self::register_inner`].
    ///
    /// A record whose chain resolves ELSEWHERE first (its own registrar row,
    /// or a predecessor's — e.g. a `/clear` in a typed `claude --resume X` on
    /// this pane, which resolves to X's row) owes this bind nothing.
    ///
    /// Covers only the IN-PROCESS window between `record_open` and the coord
    /// bind (a mark made before the terminal had a coord row). It is not a
    /// restart path: a finished session is not restored on boot, so no
    /// terminal re-binds for it after a runner restart.
    ///
    /// Returns one verdict per owed write; empty when nothing was owed (no
    /// store attached, no record, not finished, or already synced).
    /// Best-effort. Runs from the coord-bind observer, outside every store
    /// lock, so reading the store here cannot deadlock.
    ///
    /// Lock order: this takes the lifecycle store's `finish_forward`, so it
    /// must never be called from the store's finish observer, nor while
    /// holding the store map, a registrar map, the TerminalManager `sessions`
    /// lock or the outbox.
    pub fn deliver_owed_finish(
        &self,
        pinned_session_id: &str,
        terminal_id: &str,
        coord_session_id: Uuid,
    ) -> Vec<FinishSync> {
        info!(
            "ai_coord_register: terminal {} (pinned {}) bound to coord session {} — \
             delivering any owed finished marks",
            terminal_id, pinned_session_id, coord_session_id
        );
        self.deliver_owed_to(
            coord_session_id,
            Some((pinned_session_id, coord_session_id)),
        )
    }

    /// Deliver every unsynced finished mark whose record resolves
    /// ([`Self::resolve_record`], with `bound` as the bind in flight) to
    /// `target` — the shared body of both late-delivery paths. Candidates are
    /// the records that could resolve through a newly known row: every
    /// adopted record, and any other (its own id may be the new key).
    fn deliver_owed_to(&self, target: Uuid, bound: Option<(&str, Uuid)>) -> Vec<FinishSync> {
        let Some(store) = self.inner.lifecycle_store.get() else {
            return Vec::new();
        };
        // Serialized against `set_finished` (an unmark cannot interleave
        // between this read and the enqueue): see
        // `SessionLifecycleStore::with_unsynced_finished_records`.
        store.with_unsynced_finished_records(|records| {
            records
                .into_iter()
                .filter(|rec| {
                    self.resolve_record(&rec.claude_session_id, rec.adopted_from.as_deref(), bound)
                        == Some(target)
                })
                .map(|rec| {
                    info!(
                        "ai_coord_register: session {} has an unsynced finished mark resolving \
                         to coord session {} — delivering the owed write",
                        rec.claude_session_id, target
                    );
                    self.enqueue_finished(
                        &rec.claude_session_id,
                        target,
                        rec.finished_at,
                        rec.finish_reason.as_deref(),
                    )
                })
                .collect()
        })
    }

    /// Re-send ONE finished mark the heal found coord's own row contradicting
    /// (`session::finish_heal`, plan
    /// `2026-11-05-finish-synced-is-stamped-on-a-2xx-that-did-not-move-session-status`,
    /// Phase 5), addressed to `target` — the mark's own coord row. Goes
    /// through the serialized late-delivery body exactly as
    /// [`Self::deliver_owed_to`] does: the read of the still-unsynced mark and
    /// the enqueue share `finish_forward`, so an unmark that won the race
    /// leaves nothing to send and a `Finished` can never land after its
    /// `working`. `None` when the mark is no longer finished-and-unsynced at
    /// `finished_at` (unmarked, restamped, or no store attached).
    pub fn redeliver_finish(
        &self,
        claude_session_id: &str,
        finished_at: i64,
        target: Uuid,
    ) -> Option<FinishSync> {
        let store = self.inner.lifecycle_store.get()?;
        store.with_unsynced_finished_records(|records| {
            records
                .into_iter()
                .find(|r| {
                    r.claude_session_id == claude_session_id && r.finished_at == Some(finished_at)
                })
                .map(|r| {
                    info!(
                        "ai_coord_register: coord's row for {} does not read finished — \
                         re-sending its finished mark to coord session {}",
                        r.claude_session_id, target
                    );
                    self.enqueue_finished(
                        &r.claude_session_id,
                        target,
                        r.finished_at,
                        r.finish_reason.as_deref(),
                    )
                })
        })
    }

    /// Whether a `Finished` outbox row for `claude_session_id` carrying
    /// `finished_at` and addressed to coord row `row` is still pending
    /// (undelivered). A row queued to a DIFFERENT coord row does not count:
    /// it will not finish this one. `None` when the outbox cannot be read —
    /// UNKNOWN, never "not queued".
    pub(crate) fn finished_row_pending(
        &self,
        claude_session_id: &str,
        finished_at: i64,
        row: Uuid,
    ) -> Option<bool> {
        match self.inner.outbox.pending() {
            Ok(rows) => Some(rows.iter().any(|r| {
                r.session_id == row
                    && r.event_kind == SessionEventKind::Finished.as_str()
                    && r.payload["claude_session_id"].as_str() == Some(claude_session_id)
                    && r.payload["finished_at"].as_i64() == Some(finished_at)
            })),
            Err(e) => {
                warn!(
                    "ai_coord_register: could not read the outbox to check {}'s pending \
                     finish: {}",
                    claude_session_id, e
                );
                None
            }
        }
    }

    /// The coord row a lifecycle record's finished mark addresses, resolved
    /// in-process ([`Self::resolve_record`]); `None` when nothing resolves.
    pub(crate) fn finish_row_for(
        &self,
        rec: &crate::session::session_lifecycle_store::TerminalSessionRecord,
    ) -> Option<Uuid> {
        self.resolve_record(&rec.claude_session_id, rec.adopted_from.as_deref(), None)
    }

    /// Tell coord an operator UNMARKED this session's finished marker, so
    /// coord does not keep saying `finished` for a session the operator
    /// declared unfinished (and a later boot reconcile does not re-mark it
    /// from that stale coord reading).
    ///
    /// Rides the existing `Progress` row — `PATCH /sessions/:id
    /// {progress:{session_status:"working"}}`, the same body
    /// [`Self::progress_on_interaction`] sends — rather than a new event kind:
    /// "working" is exactly the state an unfinished live session is in.
    /// Resolves the coord row like [`Self::finish_session`] and reports the
    /// same [`FinishSync`] verdict. Best-effort; never disturbs the session.
    pub fn unfinish_session(&self, claude_session_id: &str) -> FinishSync {
        let resolved = self.resolve_coord_session_id(claude_session_id);
        self.unfinish_session_on(claude_session_id, resolved, "working")
    }

    /// Tell coord that the finish this session reported does not stand, and
    /// what it is instead: `working`, or `waiting_human` for one that waits for
    /// an answer from the operator (plan
    /// `2026-12-23-finished-sessions-close-themselves`, D4). Addresses the row
    /// exactly as [`Self::forward_finish_change`] does. Called from inside
    /// `SessionLifecycleStore::take_finish_back`, so it cannot be overtaken by
    /// a new finish of the same session.
    pub fn unfinish_session_as(
        &self,
        rec: &crate::session::session_lifecycle_store::TerminalSessionRecord,
        status: &'static str,
    ) -> FinishSync {
        self.repair_onto_live_pane(&rec.claude_session_id);
        let resolved =
            self.resolve_record(&rec.claude_session_id, rec.adopted_from.as_deref(), None);
        self.unfinish_session_on(&rec.claude_session_id, resolved, status)
    }

    /// [`Self::unfinish_session`] against an already-resolved coord row, as
    /// `status`.
    fn unfinish_session_on(
        &self,
        claude_session_id: &str,
        resolved: Option<Uuid>,
        status: &'static str,
    ) -> FinishSync {
        let Some(session_id) = resolved else {
            warn!(
                "ai_coord_register: unfinish for {} stays local-only — no coord session \
                 resolves for it on any runner plane",
                claude_session_id
            );
            return FinishSync::LocalOnly(LocalOnlyReason::NoCoordSession);
        };
        let payload = self.stamp_tenant(
            session_id,
            json!({ "id": session_id, "session_status": status }),
        );
        match self.inner.outbox.record(
            self.inner.machine_id,
            session_id,
            SessionEventKind::Progress,
            payload,
        ) {
            Ok(_) => {
                info!(
                    "ai_coord_register: unfinish ({}) queued for {} (coord {}) — not yet delivered",
                    status, claude_session_id, session_id
                );
                FinishSync::Queued {
                    coord_session_id: session_id,
                }
            }
            Err(e) => {
                warn!(
                    "ai_coord_register: outbox unfinish write failed for {} (best-effort): {}",
                    claude_session_id, e
                );
                FinishSync::LocalOnly(LocalOnlyReason::OutboxWriteFailed)
            }
        }
    }

    /// R5 — on AI-session end, emit a `Closed` outbox row (`PATCH
    /// /sessions/:id {state:"closed"}`) and evict the R4 index entry so coord.sessions doesn't
    /// leak a ghost row and the resolver doesn't keep a dangling mapping.
    /// No-op if the session wasn't registered.
    ///
    /// `session_key` is whatever key the matching registration wrote into the
    /// reverse index — a `task_run_id` OR a `claude_session_id`, and BOTH are
    /// correct. The registrar deliberately unions the two keyspaces:
    /// `register_session` passes a `task_run_id` into `register_inner`'s
    /// `claude_session_id` slot while `register_sniffed_session` passes a real
    /// `claude_session_id` (rationale at the `register_inner` doc, "Shared
    /// register core … `claude_session_id` is the R6 dedupe / R4 index key for
    /// BOTH"). So this parameter is NOT named for either plane — the two live
    /// caller classes prove it: `commands::ai_session` / `loop_controller` pass
    /// a `task_run_id`, and `main.rs`'s lifecycle-store close observer passes a
    /// `claude_session_id`. A key from neither plane is an index miss, which is
    /// the documented no-op.
    pub fn close_session(&self, session_key: &str) {
        // Before anything is evicted: the observer's rows (the session's final
        // usage totals) resolve through the binding and tenant evicted below,
        // and must queue AHEAD of the `Closed` row.
        //
        // The observer runs synchronously and may briefly wait: the tailer
        // serialises its close flush with its periodic usage flush, so a close
        // that lands mid-pass waits for that one pass (a handful of outbox
        // appends) before its own row is queued.
        if self.resolve_coord_session_id(session_key).is_some() {
            if let Some(observer) = self.inner.close_observer.get() {
                observer(session_key);
            }
        }
        let session_id = {
            // Evict reverse first, capturing the coord id.
            let Some(id) = self
                .inner
                .reverse
                .lock()
                .ok()
                .and_then(|mut g| g.remove(session_key))
            else {
                return;
            };
            if let Ok(mut fwd) = self.inner.forward.lock() {
                fwd.remove(&id);
            }
            id
        };
        // Read the tenant for the `Closed` row, then evict it with the rest of
        // the R4 index.
        let payload = self.stamp_tenant(session_id, json!({ "id": session_id }));
        self.evict_tenant(session_id);

        // Run ledger, agentic plane: the run ends here (a no-op for an id the
        // agentic ledger holds no open run for — e.g. a sniffed session).
        if let Some(emitter) = self.agentic_run_emitter(session_key) {
            emitter.agentic_end(session_key, Some(session_id));
        }

        // A `Closed` row carries no body — the drain loop maps it to
        // `PATCH /sessions/:id {state:"closed"}`. Coord finalizes it like any
        // close (claim release, `closed` event) as of the companion
        // qontinui-coord change (plan
        // `2026-09-23-remote-create-residuals-after-coord-registration-confirm`
        // Phase 3), which this depends on. A 429 is retried; a missing coord
        // row (404) is ACK-dropped.
        if let Err(e) = self.inner.outbox.record(
            self.inner.machine_id,
            session_id,
            SessionEventKind::Closed,
            payload,
        ) {
            warn!(
                "ai_coord_register: outbox Closed write failed for {} (best-effort): {}",
                session_key, e
            );
        } else {
            info!(
                "ai_coord_register: closed AI session {} (coord {})",
                session_key, session_id
            );
        }
    }
}

/// The tenant a spawning AI session's federation context binds to (Phase 8b,
/// B2). The tenant `AiCoordRegistrar` RECORDED for the session wins, so the
/// federated pool follows the value the coord record and its JWT slot were
/// stamped with even if the pin changes between registration and spawn.
///
/// `session_keys` are tried in order, because a spawn's own `session_id` is
/// the registrar's key only for a session registered under it
/// (`create_ai_session`, resume). A unified workflow registers its run once
/// under the `task_run_id` and then spawns phase sessions with suffixed ids
/// (`{task_run_id}-agentic-N`, …), so the spawn site passes the owning
/// `task_run_id` after its own id.
///
/// A session whose registration decided without a tenant answers that same
/// decision; a [`NewSessionTenant::Refused`] then runs the session
/// unfederated: `build_federation_ctx` would otherwise fill the gap with the
/// paired default — the cross-tenant filing the refusal exists to prevent.
///
/// Falls back to `resolve` — the spawn site's blocking call into
/// [`crate::session::resolve_new_session_tenant_in`] for the spawn's working
/// directory, so an unregistered session's federation follows its workspace
/// and repo exactly as its registration would have — when no key is
/// registered yet (the orchestration worker registers after it spawns) or was
/// registered without a standing decision. A session registered AFTER it
/// spawns can therefore still disagree with its federation — notably when the
/// repo had not settled at spawn (machine rows) but has by registration.
pub(crate) fn federation_session_tenant(
    registrar: Option<&AiCoordRegistrar>,
    session_keys: &[&str],
    resolve: impl FnOnce() -> NewSessionTenant,
) -> NewSessionTenant {
    // The FIRST key with any recorded decision answers, in key order: the
    // spawn's own registration outranks its owning run's.
    registrar
        .and_then(|r| session_keys.iter().find_map(|k| r.recorded_decision(k)))
        .unwrap_or_else(resolve)
}

/// The registrar keys a spawn's federation looks its tenant up by, in order
/// (see [`federation_session_tenant`]): the spawn's own `session_id`, then an
/// explicit `task_run_id`, then the owning run's id from `session_ctx` — the
/// entry that makes a workflow phase session (`{task_run_id}-agentic-N`)
/// find the run the workflow registered.
pub(crate) fn federation_session_keys<'a>(
    session_id: &'a str,
    task_run_id: Option<&'a str>,
    session_ctx: Option<&'a crate::execution_context::AiSessionContext>,
) -> Vec<&'a str> {
    [
        Some(session_id),
        task_run_id,
        session_ctx.map(|c| c.context.task_run_id.as_str()),
    ]
    .into_iter()
    .flatten()
    .collect()
}

use crate::session::{NewSessionTenant, SessionKind};

// ============================================================================
// Interactive-agent log emitter (Phase 1b/1c)
// ============================================================================
//
// Interactive / runner-managed Claude sessions register into `coord.sessions`
// (Live Sessions panel) but emit no `coord.agent_logs` rows, so they are
// invisible on the `/admin/coord/agents` dashboard. This emitter streams a
// session's activity to coord's existing log ingest `POST /agents/:id/log`,
// tagging each entry with the runner's `device_id` so coord's Phase-1a
// fallback resolves the tenant from `coord.devices`.
//
// Wire shape is coord's [`LogEntry`] (`qontinui-coord/src/agent_logs.rs`):
// `level` + `event` are REQUIRED and non-empty (coord 400s otherwise);
// `payload` / `agent_session_id` / `device_id` / `occurred_at` are optional.
// `agent_id` goes in the URL path, never the body.
//
// Identity: the coord session UUIDv7 is BOTH the URL `agent_id` AND the body
// `agent_session_id` (one identity shared with Live Sessions). The runner's
// `device_id` is read once from `~/.qontinui/machine.json`.
//
// ## What may leave
//
// A reply, a tool input, a stdout line and a session title are transcript text.
// A row carries them only while the tenant recorded for its session is the one
// the row goes under and lets transcripts leave ([`transcripts_may_leave`]),
// asked when the row is queued and again each time it is sent. Once the
// registrar no longer holds the session, as after its end, the switch of the
// row's tenant decides alone. Otherwise the row goes with the size of its
// payload instead. A row of a session recorded for another tenant does not go
// at all.
//
// ## One service for the whole process, not one thread per session
//
// Every [`AgentLogEmitter`] handle is a clone of ONE `std::sync::mpsc` sender
// feeding ONE drain thread (`agent-log-emitter`), started lazily on the first
// `start()` and kept in a `OnceLock` for the life of the process. That thread
// owns the single `reqwest::blocking::Client` (built on the thread itself —
// a blocking client is a whole tokio runtime, and callers can be inside one)
// and a `HashMap<agent_id, VecDeque<LogEntry>>` of per-agent FIFO queues.
// Batching is PER AGENT with the caps below: a queue that reaches
// `MAX_AGENT_LOG_BATCH` flushes at once, every non-empty queue flushes on the
// `AGENT_LOG_FLUSH_INTERVAL` tick, a failed POST requeues its batch to the
// front, and a queue that drains empty is REMOVED from the map — so the map
// is bounded by the agents that produced a line in the last tick, not by the
// number of sessions the process has ever hosted. `close()` enqueues the
// `session_closed` line and a typed `Close(agent_id)`, which the service
// honours by flushing that agent once more and dropping its queue whatever
// the flush's outcome.
//
// Why this shape: the design it replaced spawned an OS thread AND a private
// blocking client (its own tokio runtime, epoll fd and eventfds) per session,
// and that thread could only exit on `Close` or channel disconnect — a
// `Close` its coalescing loop pulled off the channel and discarded, and a
// disconnect the transcript watcher never produced because it holds its
// handle for the tail's whole lifetime. Measured on a runner with 0 live
// sessions: 154 `agent-log-emit-*` threads paired 1:1 with 154
// `reqwest-internal-sync-runtime` threads (plan
// `2026-08-28-runner-thread-and-socket-leak-wedges-the-accept-path`). The gauge published on
// `/health` as `agent_log_emitter_agents` is the live count of per-agent
// queues, refreshed by the service after every pass.
//
// Everything here is gated on [`agent_logs_from_sessions_enabled`] (default
// ON) at the construction site, so an OFF gate means no handle is ever built,
// the service thread never starts, and zero coord traffic is added.

/// Max entries per `POST /agents/:id/log` batch. Mirrors coord's
/// `agent_logs::MAX_BATCH_SIZE`; coord 400s a larger batch.
const MAX_AGENT_LOG_BATCH: usize = 500;

/// Periodic flush cadence of the emitter service: every agent with a
/// non-empty queue is flushed once per tick.
const AGENT_LOG_FLUSH_INTERVAL: Duration = Duration::from_secs(5);

/// Upper bound on buffered entries PER AGENT when coord is unreachable. Older
/// entries drop FIFO so an offline coord can't grow a queue without bound.
/// Generous (10×batch) since each entry is small.
const AGENT_LOG_QUEUE_CAP: usize = MAX_AGENT_LOG_BATCH * 10;

/// Upper bound on buffered entries across ALL agents. The per-agent cap bounds
/// one chatty session; this bounds the process, so a coord outage while the
/// transcript watcher holds a hundred tails cannot retain a hundred full
/// queues. Over budget, the oldest entry of the largest queue is dropped.
const AGENT_LOG_TOTAL_CAP: usize = MAX_AGENT_LOG_BATCH * 40;

/// How long the service stops attempting POSTs after a transport failure
/// (timeout, refused, DNS). One flush interval: the next tick re-probes with a
/// single request instead of paying the client timeout once per agent.
const AGENT_LOG_BACKOFF: Duration = AGENT_LOG_FLUSH_INTERVAL;

/// One `coord.agent_logs` row in coord's wire shape. `level` + `event` MUST be
/// non-empty or coord rejects the whole batch with 400.
#[derive(Clone, Serialize)]
pub struct LogEntry {
    pub level: String,
    pub event: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub payload: Option<serde_json::Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub agent_session_id: Option<Uuid>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub device_id: Option<Uuid>,
    /// Phase 8b (plan 2026-07-02-session-scoped-multi-tenant-device-binding,
    /// Phase 8 item 7 / D2 site 14): EXPLICIT tenant attribution from the
    /// owning session's binding — these emitters serve runner-managed
    /// operator sessions, whose binding is the device DEFAULT. Coord's
    /// ingest fallback chain prefers it once Phase 5 deploys; today's coord
    /// ignores the extra field. Omitted when unresolvable (coord then
    /// resolves agent→worktree→device-side, the pre-8b behavior).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tenant_id: Option<Uuid>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub occurred_at: Option<chrono::DateTime<chrono::Utc>>,
    /// The session the row is of, asked again before the row is sent.
    #[serde(skip)]
    session: Arc<LogSession>,
}

impl LogEntry {
    /// The row as it may leave now: whole if the words of its tenant's sessions
    /// may (`open`), else with the payload's size in the payload's place, and
    /// not at all once its session is recorded for another tenant.
    fn settled(mut self, open: bool) -> Option<Self> {
        // In this order, a session that ends in between still counts as held.
        let held = self.session.is_held();
        let own = self.session.tenant();
        if own.is_some() && own != self.tenant_id {
            return None;
        }
        // A session held for no tenant has no switch to go by.
        if !open || (held && own.is_none()) {
            let payload = self.payload.as_mut().filter(|p| !is_only_a_size(p));
            if let Some(payload) = payload {
                *payload = json!({ "withheld_bytes": payload.to_string().len() });
            }
        }
        Some(self)
    }
}

/// Whether `payload` is what [`LogEntry::settled`] puts in a payload's place.
fn is_only_a_size(payload: &serde_json::Value) -> bool {
    payload["withheld_bytes"].is_u64() && payload.as_object().is_some_and(|p| p.len() == 1)
}

/// The session a handle's rows are of.
#[derive(Default)]
struct LogSession {
    registrar: Option<AiCoordRegistrar>,
    /// The key the registrar records the session's tenant under.
    key: String,
}

impl LogSession {
    /// Whether the registrar holds the session, for a tenant or for none.
    fn is_held(&self) -> bool {
        let registrar = self.registrar.as_ref();
        registrar.is_some_and(|r| r.session_id_for(&self.key).is_some())
    }

    fn tenant(&self) -> Option<Uuid> {
        self.registrar.as_ref()?.recorded_tenant(&self.key)
    }
}

/// Whether the words of `tenant`'s sessions may leave, asked of the transcript
/// gate as `session_transcript_tailer` asks it. Without a tenant they may not.
fn transcripts_may_leave(tenant: Option<Uuid>) -> bool {
    use crate::egress::{transcript_sync_gate_session, SessionScope};
    tenant.is_some_and(|t| transcript_sync_gate_session(SessionScope::Tenant(t)).is_open())
}

/// Mask the secrets in every text of a row's payload.
fn mask_secrets(payload: &mut serde_json::Value) {
    match payload {
        serde_json::Value::String(text) => {
            let masked = crate::session::redact::redact_secrets(text.as_bytes());
            *text = String::from_utf8_lossy(&masked).into_owned();
        }
        serde_json::Value::Array(items) => items.iter_mut().for_each(mask_secrets),
        serde_json::Value::Object(fields) => fields.values_mut().for_each(mask_secrets),
        _ => {}
    }
}

/// Messages every handle pushes to the one emitter service.
enum EmitMsg {
    /// A fully-formed log entry to enqueue under its own `agent_session_id`.
    Entry(LogEntry),
    /// This agent is done: flush its queue one final time, then drop the
    /// queue — whatever the flush's outcome.
    Close(Uuid),
}

/// How the service learns where coord is. A function pointer rather than a
/// direct call so a test can build a service that resolves NO coord base and
/// therefore never opens a socket, while production passes
/// [`qontinui_runner_lib::profiles::connected_coord_base`].
type CoordBaseResolver = fn() -> Option<String>;

/// Live per-agent queues held by the PROCESS-WIDE emitter service — the value
/// [`agent_log_emitter_agents`] reads and `/health` publishes.
static AGENT_LOG_EMITTER_AGENTS: std::sync::atomic::AtomicUsize =
    std::sync::atomic::AtomicUsize::new(0);

/// Number of agents whose log queue the process-wide emitter service currently
/// holds — bounded by the agents that produced a line since the last flush
/// that drained them, plus any whose coord POSTs are failing. Published on
/// `/health` as `agent_log_emitter_agents`; `0` before the service has ever
/// started as well as when it is idle.
pub(crate) fn agent_log_emitter_agents() -> usize {
    AGENT_LOG_EMITTER_AGENTS.load(std::sync::atomic::Ordering::Relaxed)
}

/// The one drain thread plus the sender every handle clones. Constructed once
/// per process by [`global_emitter_service`]; constructed per test by the
/// tests, with a resolver that answers `None`.
struct EmitterService {
    tx: std::sync::mpsc::Sender<EmitMsg>,
}

impl EmitterService {
    /// Spawn the drain thread, which refreshes `live_agents` after every pass
    /// (the process-wide instance passes [`AGENT_LOG_EMITTER_AGENTS`]; a test
    /// passes its own so tests never read another test's queues). `None` only
    /// when the OS refuses the thread, in which case nothing is cached and the
    /// next `start()` tries again — pinning a spawn failure for the process
    /// lifetime would silently switch emission off forever after one moment of
    /// thread exhaustion.
    fn spawn(
        coord_base: CoordBaseResolver,
        live_agents: &'static std::sync::atomic::AtomicUsize,
    ) -> Option<Self> {
        let (tx, rx) = std::sync::mpsc::channel::<EmitMsg>();
        std::thread::Builder::new()
            .name("agent-log-emitter".to_string())
            .spawn(move || run_emitter_service(rx, coord_base, live_agents))
            .map_err(|e| warn!("agent_log_emitter: failed to spawn the emitter service: {e}"))
            .ok()?;
        Some(Self { tx })
    }
}

/// The process-wide service, started on first use. Guarded by a mutex around
/// the spawn so two sessions starting at once cannot each spawn a thread and
/// discard one — a `OnceLock::get_or_init` cannot express "spawning may fail",
/// and a lost race would leak exactly the thread this design exists to stop.
fn global_emitter_service() -> Option<&'static EmitterService> {
    static SERVICE: OnceLock<EmitterService> = OnceLock::new();
    static SPAWN: Mutex<()> = Mutex::new(());
    if let Some(s) = SERVICE.get() {
        return Some(s);
    }
    let _spawning = SPAWN
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if let Some(s) = SERVICE.get() {
        return Some(s);
    }
    let service = EmitterService::spawn(
        qontinui_runner_lib::profiles::connected_coord_base,
        &AGENT_LOG_EMITTER_AGENTS,
    )?;
    Some(SERVICE.get_or_init(|| service))
}

/// Cheap-to-clone handle a session pushes its log entries through. Owns no
/// thread and no client: `tx` is a clone of the process-wide service's single
/// sender, so building, cloning, and dropping handles costs nothing beyond the
/// channel refcount, and a handle that is never `close()`d leaves nothing
/// behind once its last queued line has flushed.
#[derive(Clone)]
pub struct AgentLogEmitter {
    tx: std::sync::mpsc::Sender<EmitMsg>,
    /// The coord session id — both the URL `agent_id` and the body
    /// `agent_session_id`, and the key the service queues this handle's
    /// entries under. Carried so emit helpers can stamp it without the caller
    /// re-threading it.
    agent_id: Uuid,
    device_id: Option<Uuid>,
    /// Phase 8b item 7 — the device DEFAULT tenant, resolved once at handle
    /// start and stamped on every entry. Rows of a session recorded for another
    /// one are not sent ([`LogEntry::settled`]).
    tenant_id: Option<Uuid>,
    session: Arc<LogSession>,
}

impl AgentLogEmitter {
    /// Build a handle for the coord session `agent_id`, reading `device_id`
    /// once from `~/.qontinui/machine.json`. Returns `None` (no handle, no
    /// traffic) when the gate is OFF or `device_id` is unreadable — both are
    /// fail-safe no-ops: coord's Phase-1a tenant fallback needs the
    /// `device_id`, so emitting without it is pointless. The first successful
    /// call in the process starts the emitter service; later calls only clone
    /// its sender. `registrar` records the session's tenant under `session_key`;
    /// without one no payload leaves.
    pub fn start(
        agent_id: Uuid,
        session_key: &str,
        registrar: Option<&AiCoordRegistrar>,
    ) -> Option<Self> {
        if !agent_logs_from_sessions_enabled() {
            return None;
        }
        let device_id = match read_device_id_uuid() {
            Some(d) => d,
            None => {
                debug!(
                    "agent_log_emitter: no readable device_id for agent {} — skipping emission",
                    agent_id
                );
                return None;
            }
        };
        let service = global_emitter_service()?;

        info!(
            "agent_log_emitter: streaming session {} to coord agent_logs",
            agent_id
        );
        Some(Self::with_service(
            service,
            agent_id,
            Some(device_id),
            // Phase 8b item 7 — resolve the owning session's binding once
            // (device DEFAULT: these are runner-managed operator sessions;
            // coord-spawned agent sessions don't stream through this
            // emitter). Best-effort: `None` omits the field on the wire.
            crate::fleet::resolve_tenant_id(),
            LogSession {
                registrar: registrar.cloned(),
                key: session_key.to_string(),
            },
        ))
    }

    /// Build a handle on an explicit service with an explicit identity — no
    /// gate, no `machine.json`, no tenant resolution. `start()` funnels through
    /// this; tests call it directly against a service whose coord base
    /// resolver answers `None`.
    fn with_service(
        service: &EmitterService,
        agent_id: Uuid,
        device_id: Option<Uuid>,
        tenant_id: Option<Uuid>,
        session: LogSession,
    ) -> Self {
        Self {
            tx: service.tx.clone(),
            agent_id,
            device_id,
            tenant_id,
            session: Arc::new(session),
        }
    }

    /// The one way into the queue: a `LogEntry` stamped with this handle's
    /// identity (agent session id + device id + tenant), letting coord stamp
    /// `occurred_at`, as far as it may leave, and with its secrets masked.
    fn queue(&self, level: &str, event: &str, payload: Option<serde_json::Value>) {
        let entry = LogEntry {
            level: level.to_string(),
            event: event.to_string(),
            payload,
            agent_session_id: Some(self.agent_id),
            device_id: self.device_id,
            tenant_id: self.tenant_id,
            occurred_at: None,
            session: self.session.clone(),
        };
        // While nothing is recorded for the session, its words stay here.
        let open = self.session.tenant() == self.tenant_id && transcripts_may_leave(self.tenant_id);
        let Some(mut entry) = entry.settled(open) else {
            return;
        };
        if let Some(payload) = entry.payload.as_mut() {
            mask_secrets(payload);
        }
        let _ = self.tx.send(EmitMsg::Entry(entry));
    }

    /// Emit an arbitrary `LogEntry` with the given `level` / `event` /
    /// `payload`, stamped with this handle's identity. Used by callers that
    /// produce non-`stdout` events (e.g. the transcript watcher's `assistant` /
    /// `tool_use` lines). Empty `event` is dropped — coord 400s an empty event,
    /// so swallowing it here keeps the batch valid.
    pub fn emit(&self, level: &str, event: &str, payload: Option<serde_json::Value>) {
        if event.trim().is_empty() {
            return;
        }
        self.queue(level, event, payload);
    }

    /// `session_started` milestone — one line at session start.
    pub fn started(&self, purpose: &str) {
        let payload = json!({ "purpose": purpose });
        self.queue("info", "session_started", Some(payload));
    }

    /// Per-stdout-line activity. Empty lines are dropped (no signal, and an
    /// empty `event` would never happen here but an empty `text` is just
    /// noise). `event` is the constant `"stdout"`; the line rides in
    /// `payload.text`.
    pub fn stream_line(&self, line: &str) {
        if line.trim().is_empty() {
            return;
        }
        self.queue("info", "stdout", Some(json!({ "text": line })));
    }

    /// Terminal `session_closed` milestone, then ask the service to flush this
    /// agent one final time and drop its queue. The queue is keyed by
    /// `agent_id` and shared by every clone of this handle, so one clone's
    /// close detaches it for all of them. Idempotent-safe: a second close
    /// enqueues another (harmless) terminal line and a second `Close` that
    /// finds no queue. An entry arriving after the close simply opens a fresh
    /// queue.
    pub fn close(&self) {
        self.queue("info", "session_closed", None);
        let _ = self.tx.send(EmitMsg::Close(self.agent_id));
    }
}

/// Read `device_id` from `~/.qontinui/machine.json` and parse it as a `Uuid`.
/// Reuses the canonical disk reader in [`crate::pair`]. Any failure (missing
/// file, unparseable, non-UUID) yields `None` — the handle then skips.
fn read_device_id_uuid() -> Option<Uuid> {
    // `pair` lives in the `qontinui_runner_lib` crate (this module compiles into
    // both the lib and the bin target, so the bin can't reach it via `crate::`).
    let raw = qontinui_runner_lib::pair::read_device_id_from_disk().ok()?;
    Uuid::parse_str(raw.trim()).ok()
}

/// Per-agent FIFO queues keyed by coord session id.
type AgentQueues = HashMap<Uuid, std::collections::VecDeque<LogEntry>>;

/// The service's one thread. Blocks on the channel until a message arrives or
/// the flush tick is due, absorbs the whole ready burst into the per-agent
/// queues, then flushes: agents whose queue reached a batch flush immediately;
/// closed agents flush once and are dropped; on a tick every remaining
/// non-empty queue flushes and the ones that drained empty are removed. The
/// gauge is refreshed last so `/health` reads the post-pass map.
///
/// ## Transport circuit breaker
///
/// Every POST runs on this one thread, so with coord unreachable by TIMEOUT
/// (blackholed, DNS stall) a naive pass would pay the client timeout once per
/// agent — a hundred watcher tails is minutes during which the thread is not
/// on `recv` and the unbounded channel absorbs every session's lines. So the
/// first transport failure in a pass ends that pass's flushing and opens the
/// breaker for [`AGENT_LOG_BACKOFF`]; queues are retained (capped) and the
/// next tick re-probes with a single request. A rejection coord ANSWERED
/// (non-2xx) is not a transport failure and does not trip it.
fn run_emitter_service(
    rx: std::sync::mpsc::Receiver<EmitMsg>,
    coord_base: CoordBaseResolver,
    live_agents: &'static std::sync::atomic::AtomicUsize,
) {
    let mut queues: AgentQueues = HashMap::new();
    // Built on THIS thread, lazily, on the first flush that has somewhere to
    // send: a `reqwest::blocking::Client` is a tokio runtime with its own
    // thread, and a runner whose coord base never resolves should not own one.
    let mut client: Option<reqwest::blocking::Client> = None;
    let mut next_tick = std::time::Instant::now() + AGENT_LOG_FLUSH_INTERVAL;
    let mut breaker_open_until: Option<std::time::Instant> = None;

    loop {
        let wait = next_tick.saturating_duration_since(std::time::Instant::now());
        let first = match rx.recv_timeout(wait) {
            Ok(msg) => Some(msg),
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => None,
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
        };

        let mut full: Vec<Uuid> = Vec::new();
        let mut closed: Vec<(Uuid, std::collections::VecDeque<LogEntry>)> = Vec::new();
        if let Some(msg) = first {
            absorb(&mut queues, msg, &mut full, &mut closed);
            while let Ok(msg) = rx.try_recv() {
                absorb(&mut queues, msg, &mut full, &mut closed);
            }
        }

        let now = std::time::Instant::now();
        let tick_due = now >= next_tick;
        let breaker_open = breaker_open_until.is_some_and(|until| now < until);
        // Resolve the coord base once per pass, and only on a pass that will
        // flush something — resolution reads the profile store. A closed
        // breaker skips every flush this pass; closed queues are still dropped.
        let base = if breaker_open || (full.is_empty() && closed.is_empty() && !tick_due) {
            None
        } else {
            coord_base()
        };

        // `true` while this pass may keep sending; flips on the first
        // transport failure and opens the breaker. `send` returns whether it
        // attempted a flush at all, so a caller can tell "sent or answered"
        // from "the breaker was already open".
        let mut sending = base.is_some();
        let mut send = |queue: &mut std::collections::VecDeque<LogEntry>, agent_id: Uuid| -> bool {
            if !sending {
                return false;
            }
            if flush_batch(&mut client, base.as_deref(), agent_id, queue) == Flush::TransportFailed
            {
                sending = false;
                breaker_open_until = Some(std::time::Instant::now() + AGENT_LOG_BACKOFF);
            }
            true
        };

        for agent_id in full {
            if let Some(queue) = queues.get_mut(&agent_id) {
                send(queue, agent_id);
            }
        }
        for (agent_id, mut queue) in closed {
            let attempted = send(&mut queue, agent_id);
            if !queue.is_empty() {
                if attempted {
                    // A flush ran: one batch was sent, or coord answered and it
                    // was requeued, or this very call was the transport failure
                    // that opened the breaker (requeued intact). Whatever is
                    // still queued goes with the agent.
                    debug!(
                        "agent_log_emitter: dropped {} entries still queued for closed agent {} \
                         after its final flush",
                        queue.len(),
                        agent_id
                    );
                } else if base.is_none() && !breaker_open {
                    // No coord base resolves — a standalone or unpaired runner.
                    // Ordinary, not a fault: nothing was ever going to be sent.
                    debug!(
                        "agent_log_emitter: dropped {} entries for closed agent {} — no coord \
                         base resolved",
                        queue.len(),
                        agent_id
                    );
                } else {
                    // The breaker withheld the final flush — opened earlier this
                    // pass or by a previous one. Visible at default level so a
                    // run of these reads as the outage it is.
                    warn!(
                        "agent_log_emitter: dropped {} unsent entries for closed agent {} \
                         without a final flush — the transport breaker is open",
                        queue.len(),
                        agent_id
                    );
                }
            }
        }
        if tick_due {
            for (agent_id, queue) in queues.iter_mut() {
                send(queue, *agent_id);
            }
            next_tick = std::time::Instant::now() + AGENT_LOG_FLUSH_INTERVAL;
        }
        queues.retain(|_, queue| !queue.is_empty());

        live_agents.store(queues.len(), std::sync::atomic::Ordering::Relaxed);
    }

    // Every sender is gone: nothing can arrive, so flush what is left once.
    let base = coord_base();
    for (agent_id, queue) in queues.iter_mut() {
        if flush_batch(&mut client, base.as_deref(), *agent_id, queue) == Flush::TransportFailed {
            break;
        }
    }
    live_agents.store(0, std::sync::atomic::Ordering::Relaxed);
    debug!("agent_log_emitter: emitter service stopped");
}

/// Apply one message to the queues. An entry lands at the back of its agent's
/// queue (opening one if needed, dropping the oldest at the cap) and marks the
/// agent `full` once the queue reaches a batch. A `Close` DETACHES the agent's
/// queue from the map into `closed` right here, at absorb time, so message
/// order inside one coalesced burst is honoured: an entry that follows the
/// close opens a fresh queue instead of being dropped with the closed one.
/// Both lists are acted on by the caller after coalescing, so a burst of
/// closes costs one pass. A `Close` for an agent with no queue is a no-op.
fn absorb(
    queues: &mut AgentQueues,
    msg: EmitMsg,
    full: &mut Vec<Uuid>,
    closed: &mut Vec<(Uuid, std::collections::VecDeque<LogEntry>)>,
) {
    match msg {
        EmitMsg::Entry(entry) => {
            // Every handle stamps its own id via `AgentLogEmitter::queue`; an
            // unstamped entry has no queue to live in and no URL to go to.
            let Some(agent_id) = entry.agent_session_id else {
                warn!(
                    "agent_log_emitter: dropping entry {:?} with no agent_session_id",
                    entry.event
                );
                return;
            };
            let queue = queues.entry(agent_id).or_default();
            if queue.len() >= AGENT_LOG_QUEUE_CAP {
                queue.pop_front();
            }
            queue.push_back(entry);
            if queue.len() >= MAX_AGENT_LOG_BATCH && !full.contains(&agent_id) {
                full.push(agent_id);
            }
            enforce_total_cap(queues);
        }
        EmitMsg::Close(agent_id) => {
            if let Some(queue) = queues.remove(&agent_id) {
                closed.push((agent_id, queue));
            }
        }
    }
}

/// Keep the sum of all queues at or under [`AGENT_LOG_TOTAL_CAP`] by dropping
/// the oldest entry of the largest queue — the session that is producing the
/// most is the one that loses one line, and a per-agent cap alone would let
/// many moderately busy agents hold an unbounded total during an outage.
fn enforce_total_cap(queues: &mut AgentQueues) {
    let mut total: usize = queues.values().map(std::collections::VecDeque::len).sum();
    while total > AGENT_LOG_TOTAL_CAP {
        let Some(largest) = queues.values_mut().max_by_key(|queue| queue.len()) else {
            return;
        };
        largest.pop_front();
        total -= 1;
    }
}

/// What one [`flush_batch`] did, so the service can tell "coord answered"
/// (keep going) from "coord did not answer" (stop for this pass).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Flush {
    /// Nothing to send, no coord base, or no client — no request was made.
    Skipped,
    /// coord answered: the batch was accepted, or rejected and requeued.
    Answered,
    /// The request itself failed (timeout, refused, DNS): requeued, and the
    /// caller should not try another agent this pass.
    TransportFailed,
}

/// Drain up to `MAX_AGENT_LOG_BATCH` entries from the front of `queue` and POST
/// them as one array to `{base}/agents/{agent_id}/log`. On failure (no coord
/// base, client build failed, HTTP error) the drained slice is pushed back to
/// the FRONT in order so nothing is lost and the next tick retries — bounded
/// by the queue cap. Best-effort: never panics, never blocks a session. The
/// returned [`Flush`] tells the service whether coord answered at all. What of
/// the entries may leave is asked again here, once for the whole batch: it
/// holds the rows of one tenant, and ends where the tenant changes.
fn flush_batch(
    client: &mut Option<reqwest::blocking::Client>,
    base: Option<&str>,
    agent_id: Uuid,
    queue: &mut std::collections::VecDeque<LogEntry>,
) -> Flush {
    if queue.is_empty() {
        return Flush::Skipped;
    }
    let Some(base) = base else {
        return Flush::Skipped; // coord not configured — keep buffering (capped).
    };
    if client.is_none() {
        *client = reqwest::blocking::Client::builder()
            // Connect separately from total: a blackholed coord should cost
            // this thread 2 s per probe, not the full request budget.
            .connect_timeout(Duration::from_secs(2))
            .timeout(Duration::from_secs(5))
            .build()
            .map_err(|e| warn!("agent_log_emitter: failed to build the HTTP client: {e}"))
            .ok();
    }
    let Some(client) = client.as_ref() else {
        return Flush::Skipped; // client build failed — keep buffering (capped), retry next flush.
    };

    let tenant = queue.front().and_then(|e| e.tenant_id);
    let same = queue.iter().take_while(|e| e.tenant_id == tenant);
    let take = same.take(MAX_AGENT_LOG_BATCH).count();
    // Words still here were queued for their own session's tenant, which is the
    // row's. So they can go by it after the registrar has forgotten the session.
    let open = transcripts_may_leave(tenant);
    let drained = queue.drain(..take);
    let batch: Vec<LogEntry> = drained.filter_map(|e| e.settled(open)).collect();
    if batch.is_empty() {
        return Flush::Skipped;
    }

    let url = format!("{base}/agents/{agent_id}/log");
    // Blocking sibling of the async helper — same token source (the default
    // device-JWT slot this function was already reading by hand), same
    // never-fatal posture, and now the same `DATA_PLANE_TOTAL`/`AUTHED`
    // counters. This is a per-tick agent-log batcher, i.e. one of the highest-
    // rate coord writers in the process; hand-rolling the header kept it out of
    // the coverage readout entirely, which is the exact defect that readout
    // exists to expose.
    //
    // `Device`: the route resolves the row's tenant from the path `agent_id`
    // (coord's `resolve_tenant_from_agent_id`) and never reads the bearer, so
    // no slot choice can move the row. Not `Unresolved` — nothing failed here.
    let req = crate::auth::attach_device_auth_blocking(
        client.post(&url).json(&batch),
        crate::auth::TenantScope::Device,
    );

    match req.send() {
        Ok(resp) if resp.status().is_success() => {
            debug!(
                "agent_log_emitter: flushed {} entries for {}",
                batch.len(),
                agent_id
            );
            Flush::Answered
        }
        Ok(resp) => {
            warn!(
                "agent_log_emitter: POST /agents/{}/log returned {} — requeueing {} entries",
                agent_id,
                resp.status(),
                batch.len()
            );
            requeue_front(queue, batch);
            Flush::Answered
        }
        Err(e) => {
            debug!(
                "agent_log_emitter: POST /agents/{}/log failed ({e}) — requeueing {} entries",
                agent_id,
                batch.len()
            );
            requeue_front(queue, batch);
            Flush::TransportFailed
        }
    }
}

/// Push a failed batch back to the FRONT of the queue in original order,
/// trimming the head (oldest) to honor `AGENT_LOG_QUEUE_CAP` — the same policy
/// `absorb` applies.
fn requeue_front(queue: &mut std::collections::VecDeque<LogEntry>, batch: Vec<LogEntry>) {
    for e in batch.into_iter().rev() {
        queue.push_front(e);
    }
    while queue.len() > AGENT_LOG_QUEUE_CAP {
        queue.pop_front();
    }
}

#[cfg(test)]
mod agent_log_egress_tests;

#[cfg(test)]
mod adopted_resume_patch_tests {
    use super::*;

    #[test]
    fn nothing_is_sent_without_a_resume_parameter() {
        let id = Uuid::from_u128(1);
        assert!(adopted_resume_patch(id, &ResumeParams::default()).is_none());
        let blank = ResumeParams {
            account_label: Some(String::new()),
            config_dir: Some(String::new()),
        };
        assert!(adopted_resume_patch(id, &blank).is_none());
    }

    #[test]
    fn present_parameters_are_sent_without_a_heartbeat() {
        let id = Uuid::from_u128(1);
        let p = adopted_resume_patch(
            id,
            &ResumeParams {
                account_label: Some(".claude-x".into()),
                config_dir: None,
            },
        )
        .unwrap();
        assert_eq!(p["account_label"], ".claude-x");
        assert!(p.get("config_dir").is_none());
        assert_eq!(p["no_heartbeat"], true);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_env::env_lock;
    use tempfile::tempdir;

    /// Hermetic: no tenant resolves, so no test reads this machine's pin.
    fn registrar() -> (AiCoordRegistrar, tempfile::TempDir) {
        registrar_with_tenant(|| None)
    }

    fn registrar_with_tenant(
        resolver: fn() -> Option<Uuid>,
    ) -> (AiCoordRegistrar, tempfile::TempDir) {
        let dir = tempdir().unwrap();
        let outbox = Arc::new(OutboxWriter::open(dir.path().join("outbox.jsonl")).unwrap());
        (
            AiCoordRegistrar::with_tenant_resolver(outbox, Uuid::new_v4(), resolver),
            dir,
        )
    }

    const OWNING_TENANT: Uuid = Uuid::from_u128(0xc231d9da_0ca8_4fe4_bd81_0e3d6c20339a);

    /// `heartbeat_on_interaction` reports whether it RECORDED a Heartbeat row:
    /// `false` for an unbound key and for a failed outbox write, `true` only
    /// when the row was written. The session tailer counts sidechain
    /// heartbeats on this answer.
    #[test]
    fn heartbeat_on_interaction_reports_whether_it_recorded_a_row() {
        let _env = env_lock();
        std::env::remove_var("QONTINUI_SESSION_AUTOMATION_REGISTER");
        let (reg, dir) = registrar();
        assert!(!reg.heartbeat_on_interaction("never-registered"));

        let trid = Uuid::new_v4().to_string();
        reg.register_session(&trid, "heartbeat return", None)
            .unwrap();
        assert!(
            reg.heartbeat_on_interaction(&trid),
            "a written row is recorded"
        );

        let outbox_path = dir.path().join("outbox.jsonl");
        std::fs::remove_file(&outbox_path).unwrap();
        std::fs::create_dir(&outbox_path).unwrap();
        assert!(
            !reg.heartbeat_on_interaction(&trid),
            "a failed outbox write records nothing"
        );
    }

    #[test]
    fn every_row_of_a_session_carries_its_owning_tenant() {
        // qontinui-runner#1702 follow-up: AI sessions live outside
        // SessionRegistry, so without a stamped tenant the drain resolves every
        // row to `TenantScope::Unresolved` — unauthenticated on a multi-bound
        // device. The Started row must name the tenant (create body + JWT
        // slot) and every thin row after it must carry the same one.
        let _env = env_lock();
        std::env::remove_var("QONTINUI_SESSION_AUTOMATION_REGISTER");
        let (reg, _dir) = registrar_with_tenant(|| Some(OWNING_TENANT));
        let trid = Uuid::new_v4().to_string();
        let coord_id = reg.register_session(&trid, "fix the thing", None).unwrap();

        reg.heartbeat_on_interaction(&trid);
        reg.progress_on_interaction(&trid);
        assert!(matches!(
            reg.unfinish_session(&trid),
            FinishSync::Queued { .. }
        ));
        assert!(matches!(
            reg.finish_session(&trid, Some(1)),
            FinishSync::Queued { .. }
        ));
        reg.close_session(&trid);

        let pending = reg.inner.outbox.pending().unwrap();
        let kinds: Vec<&str> = pending.iter().map(|r| r.event_kind.as_str()).collect();
        assert_eq!(
            kinds,
            [
                SessionEventKind::Started.as_str(),
                SessionEventKind::Heartbeat.as_str(),
                SessionEventKind::Progress.as_str(),
                SessionEventKind::Progress.as_str(),
                SessionEventKind::Finished.as_str(),
                SessionEventKind::Closed.as_str(),
            ]
        );
        for r in &pending {
            assert_eq!(r.session_id, coord_id);
            assert_eq!(
                r.payload["tenant_id"],
                json!(OWNING_TENANT),
                "{} row lost the owning tenant",
                r.event_kind
            );
        }
        // Closing evicts the tenant with the rest of the R4 index.
        assert!(reg.inner.tenants.lock().unwrap().is_empty());
    }

    #[test]
    fn federation_binds_the_tenant_the_registrar_recorded() {
        // #1708 residual: the federation context re-resolved the tenant at
        // spawn while the registrar resolved it at registration, so a pin
        // change between the two split the coord record from the federated
        // pool. The RECORDED tenant must win over a fallback that now answers
        // a different tenant (the re-pinned device).
        const REPINNED: Uuid = Uuid::from_u128(0x0b0b_0000_0000_4000_8000_000000000001);
        let _env = env_lock();
        std::env::remove_var("QONTINUI_SESSION_AUTOMATION_REGISTER");
        let (reg, _dir) = registrar_with_tenant(|| Some(OWNING_TENANT));
        let trid = Uuid::new_v4().to_string();
        reg.register_session(&trid, "fix the thing", None).unwrap();

        assert_eq!(reg.recorded_tenant(&trid), Some(OWNING_TENANT));
        assert_eq!(
            federation_session_tenant(Some(&reg), &[&trid], || NewSessionTenant::Stated(REPINNED)),
            NewSessionTenant::Stated(OWNING_TENANT)
        );
        // A unified-workflow phase session spawns under a suffixed id the
        // registrar never saw; the owning task_run_id, tried next, still hits.
        let phase_id = format!("{trid}-agentic-1");
        assert_eq!(
            federation_session_tenant(
                Some(&reg),
                &[&phase_id, &trid],
                || NewSessionTenant::Stated(REPINNED)
            ),
            NewSessionTenant::Stated(OWNING_TENANT)
        );
        // No key registered (or no registrar): the fallback answers.
        assert_eq!(
            federation_session_tenant(Some(&reg), &[&phase_id], || NewSessionTenant::Stated(
                REPINNED
            )),
            NewSessionTenant::Stated(REPINNED)
        );
        assert_eq!(
            federation_session_tenant(None, &[&trid], || NewSessionTenant::Stated(REPINNED)),
            NewSessionTenant::Stated(REPINNED)
        );

        // Closing evicts it along with the rest of the R4 index.
        reg.close_session(&trid);
        assert_eq!(reg.recorded_tenant(&trid), None);
    }

    #[test]
    fn a_decided_tenant_is_stamped_verbatim_and_a_decided_none_never_falls_back() {
        // `register_session_in` hands the registrar the tenant its workspace
        // and repo decided. That answer must win over the resolver's machine
        // default — and a decided NONE (a refusal: the repo's tenant is not
        // paired here) must stay none, not be papered over with the default.
        const REPO_TENANT: Uuid = Uuid::from_u128(0x0b0b_0000_0000_4000_8000_0000000000d1);
        let _env = env_lock();
        std::env::remove_var("QONTINUI_SESSION_AUTOMATION_REGISTER");
        let (reg, _dir) = registrar_with_tenant(|| Some(OWNING_TENANT));

        let decided = Uuid::new_v4().to_string();
        let id = reg
            .register_inner(
                &decided,
                Some(&decided),
                "repo-owned",
                None,
                RegisterOverrides {
                    decided_tenant: Some(NewSessionTenant::Stated(REPO_TENANT)),
                    ..RegisterOverrides::default()
                },
            )
            .unwrap();
        assert_eq!(reg.recorded_tenant(&decided), Some(REPO_TENANT));

        let refused = Uuid::new_v4().to_string();
        let refused_id = reg
            .register_inner(
                &refused,
                Some(&refused),
                "refused",
                None,
                RegisterOverrides {
                    decided_tenant: Some(NewSessionTenant::Refused),
                    // Even a caller-named tenant does not outrank a decision.
                    tenant: Some(OWNING_TENANT),
                    ..RegisterOverrides::default()
                },
            )
            .unwrap();
        assert_eq!(reg.recorded_tenant(&refused), None);
        assert_eq!(
            reg.recorded_decision(&refused),
            Some(NewSessionTenant::Refused)
        );
        assert_eq!(
            reg.recorded_decision(&decided),
            Some(NewSessionTenant::Stated(REPO_TENANT))
        );
        // Federation reads the refusal rather than resolving a default of its
        // own; the stated session federates under its decided tenant.
        assert_eq!(
            federation_session_tenant(Some(&reg), &[&refused], || {
                NewSessionTenant::Stated(OWNING_TENANT)
            }),
            NewSessionTenant::Refused
        );
        assert_eq!(
            federation_session_tenant(Some(&reg), &[&decided], || NewSessionTenant::Refused),
            NewSessionTenant::Stated(REPO_TENANT)
        );
        // Key order decides: the spawn's own registration outranks its run's,
        // whichever kind of decision each recorded.
        assert_eq!(
            federation_session_tenant(Some(&reg), &[&refused, &decided], || {
                NewSessionTenant::Stated(OWNING_TENANT)
            }),
            NewSessionTenant::Refused
        );
        assert_eq!(
            federation_session_tenant(Some(&reg), &[&decided, &refused], || {
                NewSessionTenant::Refused
            }),
            NewSessionTenant::Stated(REPO_TENANT)
        );
        // A decided Unstated is reused too — federation does not resolve again.
        let unstated = Uuid::new_v4().to_string();
        reg.register_inner(
            &unstated,
            Some(&unstated),
            "unstated",
            None,
            RegisterOverrides {
                decided_tenant: Some(NewSessionTenant::Unstated),
                ..RegisterOverrides::default()
            },
        )
        .unwrap();
        assert_eq!(
            federation_session_tenant(Some(&reg), &[&unstated], || {
                panic!("a recorded decision must not be resolved again")
            }),
            NewSessionTenant::Unstated
        );
        // An Undetermined decision is NOT recorded: federation asks again.
        let undetermined = Uuid::new_v4().to_string();
        reg.register_inner(
            &undetermined,
            Some(&undetermined),
            "undetermined",
            None,
            RegisterOverrides {
                decided_tenant: Some(NewSessionTenant::Undetermined),
                ..RegisterOverrides::default()
            },
        )
        .unwrap();
        assert_eq!(reg.recorded_decision(&undetermined), None);
        assert_eq!(
            federation_session_tenant(Some(&reg), &[&undetermined], || {
                NewSessionTenant::Stated(REPO_TENANT)
            }),
            NewSessionTenant::Stated(REPO_TENANT)
        );

        let pending = reg.inner.outbox.pending().unwrap();
        let started = |sid: Uuid| {
            pending
                .iter()
                .find(|r| r.session_id == sid && r.event_kind == SessionEventKind::Started.as_str())
                .expect("a Started row")
                .payload
                .get("tenant_id")
                .cloned()
        };
        assert_eq!(started(id), Some(json!(REPO_TENANT)));
        assert!(
            started(refused_id).map_or(true, |t| t.is_null()),
            "a refused decision must not be stamped with the machine default"
        );
        // Closing evicts the refusal with the rest of the R4 index.
        reg.close_session(&refused);
        assert_eq!(reg.recorded_decision(&refused), None);
    }

    #[test]
    fn recorded_row_tells_a_minted_row_from_an_adopted_one() {
        // An adopted row already existed coord-side: the tenant the registrar
        // holds for it is the caller's stamp, not the tenant coord created it
        // under, so it must not be reported as the row's observed tenant.
        const CALLER_TENANT: Uuid = Uuid::from_u128(0x0b0b_0000_0000_4000_8000_000000000002);
        let _env = env_lock();
        std::env::remove_var("QONTINUI_SESSION_AUTOMATION_REGISTER");
        let (reg, _dir) = registrar_with_tenant(|| Some(OWNING_TENANT));

        let minted_key = Uuid::new_v4().to_string();
        let minted_row = reg
            .bind_transcript_session(&minted_key, None, None, ResumeParams::default())
            .unwrap();
        assert_eq!(
            reg.recorded_row(&minted_key),
            Some(RecordedCoordRow {
                coord_session_id: minted_row,
                origin: RecordedRowOrigin::Minted {
                    tenant: Some(OWNING_TENANT)
                },
            })
        );

        let adopted_key = Uuid::new_v4().to_string();
        let existing_row = Uuid::new_v4();
        let bound = reg
            .bind_transcript_session(
                &adopted_key,
                Some(existing_row),
                Some(CALLER_TENANT),
                ResumeParams::default(),
            )
            .unwrap();
        assert_eq!(bound, existing_row);
        assert_eq!(
            reg.recorded_row(&adopted_key),
            Some(RecordedCoordRow {
                coord_session_id: existing_row,
                origin: RecordedRowOrigin::Adopted,
            })
        );

        // An unregistered key has no row; closing evicts the adopted mark.
        assert_eq!(reg.recorded_row("never-registered"), None);
        reg.close_session(&adopted_key);
        assert_eq!(reg.recorded_row(&adopted_key), None);
        assert!(reg.inner.adopted.lock().unwrap().is_empty());
    }

    #[test]
    fn a_poisoned_row_state_lock_reads_as_poisoned_never_as_adopted_or_minted() {
        let _env = env_lock();
        std::env::remove_var("QONTINUI_SESSION_AUTOMATION_REGISTER");
        let (reg, _dir) = registrar_with_tenant(|| Some(OWNING_TENANT));
        let minted_key = Uuid::new_v4().to_string();
        let minted_row = reg
            .bind_transcript_session(&minted_key, None, None, ResumeParams::default())
            .unwrap();

        // Poison the adopted-row set.
        let inner = reg.inner.clone();
        let _ = std::thread::spawn(move || {
            let _g = inner.adopted.lock().unwrap();
            panic!("poison the adopted-row set");
        })
        .join();
        assert!(reg.inner.adopted.is_poisoned());
        assert_eq!(
            reg.recorded_row(&minted_key),
            Some(RecordedCoordRow {
                coord_session_id: minted_row,
                origin: RecordedRowOrigin::StatePoisoned,
            })
        );

        // The insert side writes THROUGH the poison, so an adoption made now
        // is still in the set (and still reads as poisoned, not minted).
        let adopted_key = Uuid::new_v4().to_string();
        let existing_row = Uuid::new_v4();
        reg.bind_transcript_session(
            &adopted_key,
            Some(existing_row),
            None,
            ResumeParams::default(),
        )
        .unwrap();
        let held = reg
            .inner
            .adopted
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .contains(&existing_row);
        assert!(held, "a poisoned lock must not drop the adopted mark");
        assert_eq!(
            reg.recorded_row(&adopted_key).map(|r| r.origin),
            Some(RecordedRowOrigin::StatePoisoned)
        );
    }

    /// The transcript auto-bind path: a terminal-pinned session's own
    /// `SessionRegistry` row is ADOPTED by the registrar, so the record
    /// resolves to that row with origin `Adopted` — the same id the terminal
    /// carries, which is how session-info tells it is the terminal's row.
    #[test]
    fn recorded_row_for_record_follows_the_adoption_chain_to_the_pinned_terminal() {
        let _env = env_lock();
        std::env::remove_var("QONTINUI_SESSION_AUTOMATION_REGISTER");
        let (reg, _dir) = registrar();
        let (store, _sdir) = attach_store(&reg);
        let pinned = "pinned-for-record";
        let terminal = "term-record";
        let pane_coord = Uuid::new_v4();
        attach_one_terminal(&reg, pinned, pane_coord);
        open_on(&store, pinned, terminal, None);
        open_on(&store, "cleared-1", terminal, Some(pinned));
        open_on(&store, "cleared-2", terminal, Some("cleared-1"));

        // No registrar entry: the pinned terminal answers, for the pinned id
        // and for every `/clear` successor down the chain.
        let terminal_row = Some(RecordedCoordRow {
            coord_session_id: pane_coord,
            origin: RecordedRowOrigin::TerminalPinned,
        });
        assert_eq!(reg.recorded_row_for_record(pinned, None), terminal_row);
        assert_eq!(
            reg.recorded_row_for_record("cleared-1", Some(pinned)),
            terminal_row
        );
        assert_eq!(
            reg.recorded_row_for_record("cleared-2", Some("cleared-1")),
            terminal_row
        );
        // A typed resume in the pane has no predecessor: not the pane's row.
        assert_eq!(reg.recorded_row_for_record("typed-resume", None), None);

        // Auto-bind adopts the terminal's own row for the pinned id.
        reg.bind_transcript_session(pinned, Some(pane_coord), None, ResumeParams::default())
            .unwrap();
        let adopted = Some(RecordedCoordRow {
            coord_session_id: pane_coord,
            origin: RecordedRowOrigin::Adopted,
        });
        assert_eq!(reg.recorded_row_for_record(pinned, None), adopted);
        assert_eq!(
            reg.recorded_row_for_record("cleared-1", Some(pinned)),
            adopted
        );
    }

    /// The pin is matched against EVERY link the walk visits, not only the
    /// session and its direct predecessor: a 2nd+ `/clear` successor of the
    /// pinned id whose terminal carries no coord row yet is still "pinned
    /// here" (so session-info names `terminal_row_not_wired`, not
    /// `not_registered_by_this_process`).
    #[test]
    fn the_pinned_flag_covers_every_link_of_the_adoption_chain() {
        let _env = env_lock();
        std::env::remove_var("QONTINUI_SESSION_AUTOMATION_REGISTER");
        let (reg, _dir) = registrar();
        let (store, _sdir) = attach_store(&reg);
        // No terminal lookup wired: no link resolves to a row.
        let terminal = "term-unwired";
        open_on(&store, "root-pin", terminal, None);
        open_on(&store, "succ-1", terminal, Some("root-pin"));
        open_on(&store, "succ-2", terminal, Some("succ-1"));
        open_on(&store, "succ-3", terminal, Some("succ-2"));

        for (id, pred) in [
            ("root-pin", None),
            ("succ-1", Some("root-pin")),
            ("succ-2", Some("succ-1")),
            ("succ-3", Some("succ-2")),
        ] {
            assert_eq!(
                reg.recorded_row_for_record_pinned(id, pred, Some("root-pin")),
                (None, true),
                "{id} reaches the pin through its chain"
            );
            assert_eq!(
                reg.recorded_row_for_record_pinned(id, pred, Some("some-other-pin")),
                (None, false)
            );
        }
        // An empty or absent pin never matches.
        assert_eq!(
            reg.recorded_row_for_record_pinned("succ-2", Some("succ-1"), Some("  ")),
            (None, false)
        );
        assert_eq!(
            reg.recorded_row_for_record_pinned("succ-2", Some("succ-1"), None),
            (None, false)
        );
    }

    #[test]
    fn federation_keys_reach_the_owning_run_of_a_phase_session() {
        // A unified-workflow phase session spawns as `{trid}-agentic-N`; only
        // the run id its `session_ctx` carries is registered. Dropping that
        // entry silently sends every phase session back to the fallback.
        let trid = Uuid::new_v4().to_string();
        let ctx = crate::execution_context::AiSessionContext::new(
            crate::execution_context::ExecutionContext::agentic(trid.clone(), 1),
            "wf",
        );
        let phase_id = ctx.session_id.clone();
        assert_ne!(phase_id, trid);
        assert_eq!(
            federation_session_keys(&phase_id, None, Some(&ctx)),
            [phase_id.as_str(), trid.as_str()]
        );
        assert_eq!(
            federation_session_keys(&phase_id, Some("explicit"), None),
            [phase_id.as_str(), "explicit"]
        );
        assert_eq!(federation_session_keys(&trid, None, None), [trid.as_str()]);
    }

    #[test]
    fn an_unresolved_tenant_stamps_nothing() {
        // An unresolvable or unpaired machine keeps the pre-existing shape:
        // no `tenant_id`, so the drain falls back exactly as it did before.
        let _env = env_lock();
        std::env::remove_var("QONTINUI_SESSION_AUTOMATION_REGISTER");
        let (reg, _dir) = registrar();
        let trid = Uuid::new_v4().to_string();
        reg.register_session(&trid, "fix the thing", None).unwrap();
        reg.heartbeat_on_interaction(&trid);
        reg.close_session(&trid);
        for r in reg.inner.outbox.pending().unwrap() {
            assert!(r.payload.get("tenant_id").is_none(), "{}", r.event_kind);
        }
    }

    #[test]
    fn register_writes_started_row_and_indexes_both_directions() {
        let _env = env_lock();
        std::env::remove_var("QONTINUI_SESSION_AUTOMATION_REGISTER");
        let (reg, _dir) = registrar();
        let trid = Uuid::new_v4().to_string();

        let coord_id = reg.register_session(&trid, "fix the thing", None).unwrap();

        // R4 index resolves both ways.
        assert_eq!(
            reg.task_run_id_for(&coord_id).as_deref(),
            Some(trid.as_str())
        );
        assert_eq!(reg.session_id_for(&trid), Some(coord_id));

        // Exactly one Started row in the outbox, carrying task_run_id + agentic.
        let pending = reg.inner.outbox.pending().unwrap();
        assert_eq!(pending.len(), 1);
        assert_eq!(pending[0].event_kind, SessionEventKind::Started.as_str());
        assert_eq!(pending[0].payload["task_run_id"], json!(trid));
        assert_eq!(pending[0].payload["kind"], json!("agentic"));
        assert_eq!(pending[0].payload["id"], json!(coord_id));
    }

    #[test]
    fn finish_session_queues_a_finished_row_carrying_the_claude_session_id() {
        let _env = env_lock();
        std::env::remove_var("QONTINUI_SESSION_AUTOMATION_REGISTER");
        let (reg, _dir) = registrar();
        let csid = Uuid::new_v4().to_string();

        assert_eq!(
            reg.finish_session(&csid, Some(1)),
            FinishSync::LocalOnly(LocalOnlyReason::NoCoordSession),
            "an unregistered session (both resolver arms miss) enqueues nothing — \
             its marker stays local-only"
        );
        assert_eq!(
            reg.unfinish_session(&csid),
            FinishSync::LocalOnly(LocalOnlyReason::NoCoordSession)
        );
        assert!(reg.inner.outbox.pending().unwrap().is_empty());

        let coord_id = reg
            .register_sniffed_session(&csid, "interactive", None)
            .unwrap();
        assert_eq!(
            reg.finish_session(&csid, Some(1)),
            FinishSync::Queued {
                coord_session_id: coord_id
            }
        );

        let pending = reg.inner.outbox.pending().unwrap();
        let finished: Vec<_> = pending
            .iter()
            .filter(|r| r.event_kind == SessionEventKind::Finished.as_str())
            .collect();
        assert_eq!(finished.len(), 1);
        assert_eq!(
            finished[0].session_id, coord_id,
            "addressed to the coord row"
        );
        assert_eq!(
            finished[0].payload["claude_session_id"],
            json!(csid),
            "the ACK needs the local key to stamp finish_synced"
        );
        assert_eq!(finished[0].payload["finished_at"], json!(1));

        assert_eq!(
            reg.unfinish_session(&csid),
            FinishSync::Queued {
                coord_session_id: coord_id
            }
        );
        let pending = reg.inner.outbox.pending().unwrap();
        let last = pending.last().unwrap();
        assert_eq!(last.event_kind, SessionEventKind::Progress.as_str());
        assert_eq!(
            last.payload["session_status"],
            json!("working"),
            "an unmark tells coord the session is working again"
        );
    }

    /// `usage_totals` reaches terminal-hosted sessions too: the row is
    /// addressed through the terminal-plane arm when this registrar's own
    /// index does not know the session, and an unknown session gets no row.
    #[test]
    fn usage_totals_resolve_through_the_terminal_plane() {
        let (reg, _dir) = registrar();
        let pinned = Uuid::new_v4().to_string();
        let terminal_coord_id = Uuid::new_v4();
        {
            let pinned = pinned.clone();
            reg.attach_terminal_coord_lookup(move |csid| {
                (csid == pinned).then_some(terminal_coord_id)
            });
        }
        assert_eq!(
            reg.record_usage_totals(
                &pinned,
                json!({"claude_code_session_id": pinned, "models": []})
            )
            .unwrap(),
            Some(terminal_coord_id)
        );
        let last = reg.inner.outbox.pending().unwrap().pop().unwrap();
        assert_eq!(last.event_kind, SessionEventKind::UsageTotals.as_str());
        assert_eq!(last.session_id, terminal_coord_id);
        assert_eq!(
            reg.record_usage_totals("unknown", json!({"models": []}))
                .unwrap(),
            None,
            "an uncovered session gets no row"
        );
    }

    /// A terminal-hosted `claude` registers through `SessionRegistry`, never
    /// through this registrar, so `reverse` never holds its coord id. The
    /// terminal-plane resolver arm must still address the `Finished` row to
    /// the coord row the terminal mirrors.
    #[test]
    fn finish_for_a_terminal_plane_session_enqueues_a_finished_row() {
        let _env = env_lock();
        std::env::remove_var("QONTINUI_SESSION_AUTOMATION_REGISTER");
        let (reg, _dir) = registrar();
        let pinned = Uuid::new_v4().to_string();
        let terminal_coord_id = Uuid::new_v4();
        {
            let pinned = pinned.clone();
            reg.attach_terminal_coord_lookup(move |csid| {
                (csid == pinned).then_some(terminal_coord_id)
            });
        }
        assert!(
            reg.session_id_for(&pinned).is_none(),
            "precondition: the registrar's own index does not know this session"
        );

        assert_eq!(
            reg.finish_session(&pinned, Some(7)),
            FinishSync::Queued {
                coord_session_id: terminal_coord_id
            }
        );
        let finished: Vec<_> = reg
            .inner
            .outbox
            .pending()
            .unwrap()
            .into_iter()
            .filter(|r| r.event_kind == SessionEventKind::Finished.as_str())
            .collect();
        assert_eq!(finished.len(), 1, "exactly one Finished row");
        assert_eq!(finished[0].session_id, terminal_coord_id);
        assert_eq!(finished[0].payload["claude_session_id"], json!(pinned));
        assert_eq!(finished[0].payload["finished_at"], json!(7));

        // A session neither arm knows still stays local-only.
        assert_eq!(
            reg.finish_session("someone-else", Some(7)),
            FinishSync::LocalOnly(LocalOnlyReason::NoCoordSession)
        );
    }

    /// A terminal-plane mark made before the terminal had a coord row is
    /// delivered when the row is bound — and only an UNSYNCED mark is.
    #[test]
    fn an_owed_terminal_mark_is_delivered_when_the_coord_row_is_bound() {
        let _env = env_lock();
        std::env::remove_var("QONTINUI_SESSION_AUTOMATION_REGISTER");
        let (reg, _dir) = registrar();
        let store_dir = tempfile::tempdir().unwrap();
        let store = Arc::new(
            crate::session::session_lifecycle_store::SessionLifecycleStore::open(
                store_dir.path().join("terminal-sessions.json"),
            )
            .unwrap(),
        );
        reg.attach_lifecycle_store(store.clone());
        let csid = "terminal-marked-early";
        let term = format!("term-{csid}");
        let coord_id = Uuid::new_v4();
        assert!(
            reg.deliver_owed_finish(csid, &term, coord_id).is_empty(),
            "no record — nothing owed"
        );

        store.record_open(crate::session::session_lifecycle_store::test_open_record(
            csid,
        ));
        assert!(
            reg.deliver_owed_finish(csid, &term, coord_id).is_empty(),
            "not finished — nothing owed"
        );

        let at = store
            .set_finished(csid, true, Some("dismissed".to_string()))
            .unwrap()
            .record
            .finished_at;
        assert_eq!(
            reg.deliver_owed_finish(csid, &term, coord_id),
            vec![FinishSync::Queued {
                coord_session_id: coord_id
            }],
            "exactly one write — the pinned record is not delivered twice via its terminal"
        );
        let pending = reg.inner.outbox.pending().unwrap();
        assert_eq!(pending.len(), 1);
        assert_eq!(pending[0].session_id, coord_id);
        assert_eq!(pending[0].event_kind, SessionEventKind::Finished.as_str());
        assert_eq!(pending[0].payload["finished_at"], json!(at));
        assert_eq!(pending[0].payload["finish_reason"], json!("dismissed"));

        store.mark_finish_synced(csid, at);
        assert!(
            reg.deliver_owed_finish(csid, &term, coord_id).is_empty(),
            "an ACKed mark owes coord nothing"
        );
    }

    /// Review (adoption) W1: late delivery resolves and enqueues with the
    /// store's `finish_forward` held, so an unmark cannot interleave between
    /// its read of an unsynced mark and its `Finished` enqueue. Pinned at the
    /// registrar, not only at the store helper: reverting `deliver_owed_to` to
    /// a bare `unsynced_finished_records()` read fails this.
    #[test]
    fn late_delivery_resolves_with_the_forward_serializer_held() {
        let _env = env_lock();
        std::env::remove_var("QONTINUI_SESSION_AUTOMATION_REGISTER");
        let (reg, _dir) = registrar();
        let (store, _store_dir) = attach_store(&reg);
        let held: Arc<std::sync::Mutex<Vec<bool>>> = Default::default();
        {
            let weak = Arc::downgrade(&store);
            let held = held.clone();
            reg.attach_terminal_coord_lookup(move |_csid| {
                let store = weak.upgrade().expect("store alive");
                held.lock().unwrap().push(store.finish_forward_held());
                None
            });
        }
        for id in ["bound-pinned", "other-session"] {
            store.record_open(crate::session::session_lifecycle_store::test_open_record(
                id,
            ));
            store.set_finished(id, true, None).unwrap();
        }
        held.lock().unwrap().clear();

        let coord_id = Uuid::new_v4();
        assert_eq!(
            reg.deliver_owed_finish("bound-pinned", "term-x", coord_id),
            vec![FinishSync::Queued {
                coord_session_id: coord_id
            }]
        );
        let held = held.lock().unwrap();
        assert!(
            !held.is_empty(),
            "the other session's mark was resolved through the terminal lookup"
        );
        assert!(
            held.iter().all(|h| *h),
            "every late-delivery resolution ran under finish_forward: {held:?}"
        );
    }

    /// The terminal-plane lookup exactly as main.rs wires it, minus the PTY:
    /// the PRODUCTION rule (`terminal::manager::resolve_pinned_coord`) over
    /// one live terminal pinned to `pinned` and bound to `coord`.
    fn attach_one_terminal(reg: &AiCoordRegistrar, pinned: &'static str, coord: Uuid) {
        reg.attach_terminal_coord_lookup(move |csid| {
            crate::terminal::manager::resolve_pinned_coord(
                std::iter::once((pinned, Some((coord, 1)))),
                csid,
            )
        });
    }

    /// A lifecycle store attached to `reg`.
    fn attach_store(
        reg: &AiCoordRegistrar,
    ) -> (
        Arc<crate::session::session_lifecycle_store::SessionLifecycleStore>,
        tempfile::TempDir,
    ) {
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(
            crate::session::session_lifecycle_store::SessionLifecycleStore::open(
                dir.path().join("terminal-sessions.json"),
            )
            .unwrap(),
        );
        reg.attach_lifecycle_store(store.clone());
        (store, dir)
    }

    /// Open `id` on `terminal`, recording `adopted_from` through the store's
    /// own writer (what the SessionStart hook does on `source: "clear"`).
    fn open_on(
        store: &crate::session::session_lifecycle_store::SessionLifecycleStore,
        id: &str,
        terminal: &str,
        adopted_from: Option<&str>,
    ) {
        let mut rec = crate::session::session_lifecycle_store::test_open_record(id);
        rec.terminal_id = terminal.to_string();
        store.record_open(rec);
        if let Some(pred) = adopted_from {
            store.mark_adopted_from(id, pred);
        }
    }

    /// Finished rows in the outbox as `(coord row, claude_session_id)`.
    fn finished_rows(reg: &AiCoordRegistrar) -> Vec<(Uuid, String)> {
        reg.inner
            .outbox
            .pending()
            .unwrap()
            .into_iter()
            .filter(|r| r.event_kind == SessionEventKind::Finished.as_str())
            .map(|r| {
                (
                    r.session_id,
                    r.payload["claude_session_id"]
                        .as_str()
                        .unwrap_or_default()
                        .to_string(),
                )
            })
            .collect()
    }

    /// `/clear` in the terminal's PINNED session P adopts Y from P: Y's
    /// finish resolves as P does — the pane's coord row — through both the
    /// forward path and the late bind (behaviour unchanged by recording the
    /// predecessor instead of the terminal).
    #[test]
    fn an_adopted_harness_id_resolves_through_its_predecessor() {
        let _env = env_lock();
        std::env::remove_var("QONTINUI_SESSION_AUTOMATION_REGISTER");
        let (reg, _dir) = registrar();
        let (store, _sdir) = attach_store(&reg);
        let pinned = "pinned-at-spawn";
        let terminal = "term-shared";
        let pane_coord = Uuid::new_v4();
        attach_one_terminal(&reg, pinned, pane_coord);
        open_on(&store, pinned, terminal, None);
        open_on(&store, "cleared-y", terminal, Some(pinned));
        let _ = store.set_finished("cleared-y", true, None).unwrap();
        let y = store.get("cleared-y").unwrap();
        assert_eq!(y.adopted_from.as_deref(), Some(pinned));

        assert_eq!(
            reg.forward_finish_change(&y),
            FinishSync::Queued {
                coord_session_id: pane_coord
            },
            "Y resolves as its predecessor (the pinned session) does"
        );
        assert_eq!(
            reg.finish_session("cleared-y", Some(11)),
            FinishSync::LocalOnly(LocalOnlyReason::NoCoordSession),
            "precondition: by its own id alone the adopted session is unknown"
        );
        let mut unmarked = y.clone();
        unmarked.finished_at = None;
        assert_eq!(
            reg.forward_finish_change(&unmarked),
            FinishSync::Queued {
                coord_session_id: pane_coord
            },
            "its unmark addresses the same row"
        );

        // Late bind: the terminal is (re-)wired to a row; Y's chain resolves
        // to the bound pinned id, so Y's owed mark is delivered there.
        let late_coord = Uuid::new_v4();
        let before = finished_rows(&reg).len();
        assert_eq!(
            reg.deliver_owed_finish(pinned, terminal, late_coord),
            vec![FinishSync::Queued {
                coord_session_id: late_coord
            }],
            "the bind delivers the adopted record's owed mark to the terminal's row"
        );
        let rows = finished_rows(&reg);
        assert_eq!(rows.len(), before + 1);
        assert_eq!(
            rows.into_iter()
                .filter(|(c, _)| *c == late_coord)
                .collect::<Vec<_>>(),
            vec![(late_coord, "cleared-y".to_string())]
        );
    }

    /// Review round 3, M-b. Every restored session is a typed
    /// `claude --resume X` in a pane pinned to some OTHER id P. `/clear` in X
    /// adopts Y from X — so Y's finish belongs on X's coord row, never the
    /// pane's (P's): an ACK from P's row would stamp Y synced while X's row
    /// never showed finished, and an unmark would flip P's row to working.
    /// Also covers the registrar's late delivery: a mark made before X
    /// registered is delivered to X's row when X does.
    #[test]
    fn a_clear_in_a_typed_resume_queues_to_the_resumed_sessions_row_not_the_panes() {
        let _env = env_lock();
        std::env::remove_var("QONTINUI_SESSION_AUTOMATION_REGISTER");
        let (reg, _dir) = registrar();
        let (store, _sdir) = attach_store(&reg);
        let pinned = "pane-p";
        let terminal = "term-pane";
        let pane_coord = Uuid::new_v4();
        attach_one_terminal(&reg, pinned, pane_coord);
        // Non-uuid ids keep the attached store's handle hook network-silent.
        let x = "typed-resume-x";
        open_on(&store, pinned, terminal, None);
        open_on(&store, x, terminal, None);
        open_on(&store, "cleared-y", terminal, Some(x));
        let _ = store.set_finished("cleared-y", true, None).unwrap();
        let y = store.get("cleared-y").unwrap();

        // Before X has a coord row: Y stays local-only, and the pane's bind
        // owes nothing on Y's behalf.
        assert_eq!(
            reg.forward_finish_change(&y),
            FinishSync::LocalOnly(LocalOnlyReason::NoCoordSession),
            "Y must not borrow the pane's row while X is unregistered"
        );
        assert!(
            reg.deliver_owed_finish(pinned, terminal, pane_coord)
                .is_empty(),
            "the pane's bind owes nothing on Y's behalf"
        );
        assert!(finished_rows(&reg).is_empty(), "nothing queued to the pane");

        // X registers (the sniffed typed-resume plane): Y's owed mark is
        // delivered to X's row.
        let x_coord = reg
            .register_sniffed_session(x, "typed resume", None)
            .expect("registered");
        assert_ne!(x_coord, pane_coord);
        assert_eq!(
            finished_rows(&reg),
            vec![(x_coord, "cleared-y".to_string())],
            "registration delivers the mark owed by the session cleared from X"
        );

        assert_eq!(
            reg.forward_finish_change(&y),
            FinishSync::Queued {
                coord_session_id: x_coord
            },
            "Y's finish queues to X's row, NOT the pane's"
        );
        let mut unmarked = y.clone();
        unmarked.finished_at = None;
        assert_eq!(
            reg.forward_finish_change(&unmarked),
            FinishSync::Queued {
                coord_session_id: x_coord
            },
            "and its unmark flips X's row, not the pane's"
        );
        assert!(
            reg.inner
                .outbox
                .pending()
                .unwrap()
                .iter()
                .all(|r| r.session_id != pane_coord),
            "no row of any kind was addressed to the pane"
        );
        assert!(
            reg.deliver_owed_finish(pinned, terminal, pane_coord)
                .is_empty(),
            "a later pane bind still owes nothing for Y"
        );
    }

    /// Two clears: P → Y → Z resolves to the pane row; X → Y2 → Z2 (X a typed
    /// resume with its own row) resolves to X's. The pane's bind delivers Z
    /// and not Z2.
    #[test]
    fn a_chain_of_clears_resolves_through_every_predecessor() {
        let _env = env_lock();
        std::env::remove_var("QONTINUI_SESSION_AUTOMATION_REGISTER");
        let (reg, _dir) = registrar();
        let (store, _sdir) = attach_store(&reg);
        let pinned = "pane-p";
        let pane_coord = Uuid::new_v4();
        attach_one_terminal(&reg, pinned, pane_coord);
        let x = "typed-resume-x";
        let x_coord = reg
            .register_sniffed_session(x, "typed resume", None)
            .expect("registered");

        open_on(&store, pinned, "term-pane", None);
        open_on(&store, "y", "term-pane", Some(pinned));
        open_on(&store, "z", "term-pane", Some("y"));
        open_on(&store, x, "term-other", None);
        open_on(&store, "y2", "term-other", Some(x));
        open_on(&store, "z2", "term-other", Some("y2"));
        let _ = store.set_finished("z", true, None).unwrap();
        let _ = store.set_finished("z2", true, None).unwrap();

        assert_eq!(
            reg.forward_finish_change(&store.get("z").unwrap()),
            FinishSync::Queued {
                coord_session_id: pane_coord
            },
            "P → Y → Z resolves to the pane row"
        );
        assert_eq!(
            reg.forward_finish_change(&store.get("z2").unwrap()),
            FinishSync::Queued {
                coord_session_id: x_coord
            },
            "X → Y2 → Z2 resolves to X's row"
        );

        let late = Uuid::new_v4();
        let before = finished_rows(&reg).len();
        assert_eq!(
            reg.deliver_owed_finish(pinned, "term-pane", late),
            vec![FinishSync::Queued {
                coord_session_id: late
            }],
            "the pane's bind delivers Z only"
        );
        // `pending()` is not in insertion order, so select by row.
        let rows = finished_rows(&reg);
        assert_eq!(rows.len(), before + 1);
        assert_eq!(
            rows.into_iter()
                .filter(|(c, _)| *c == late)
                .collect::<Vec<_>>(),
            vec![(late, "z".to_string())]
        );
    }

    /// The pure chain rule: own row first, predecessors in order, bounded at
    /// `MAX_ADOPTION_DEPTH` hops, and a cycle resolves nothing.
    #[test]
    fn resolve_adoption_chain_walks_predecessors_bounded_and_cycle_safe() {
        let preds: HashMap<&str, &str> = (0..12)
            .map(|i| {
                let id: &'static str = Box::leak(format!("s{i}").into_boxed_str());
                let pred: &'static str = Box::leak(format!("s{}", i + 1).into_boxed_str());
                (id, pred)
            })
            .collect();
        let pred_of = |id: &str| preds.get(id).map(|p| p.to_string());
        let resolve_at =
            |target: &'static str| move |id: &str| (id == target).then(|| id.to_string());
        // Own row wins over any predecessor.
        assert_eq!(
            resolve_adoption_chain("s0", Some("s1"), |id| Some(id.to_string()), pred_of),
            Some("s0".to_string())
        );
        // One hop and the full bound resolve.
        assert_eq!(
            resolve_adoption_chain("s0", Some("s1"), resolve_at("s1"), pred_of),
            Some("s1".to_string())
        );
        assert_eq!(
            resolve_adoption_chain("s0", Some("s1"), resolve_at("s3"), pred_of),
            Some("s3".to_string()),
            "recurses through further predecessors"
        );
        let deepest = format!("s{MAX_ADOPTION_DEPTH}");
        let deepest: &'static str = Box::leak(deepest.into_boxed_str());
        assert_eq!(
            resolve_adoption_chain("s0", Some("s1"), resolve_at(deepest), pred_of),
            Some(deepest.to_string()),
            "MAX_ADOPTION_DEPTH predecessors are followed"
        );
        let beyond: &'static str =
            Box::leak(format!("s{}", MAX_ADOPTION_DEPTH + 1).into_boxed_str());
        assert_eq!(
            resolve_adoption_chain("s0", Some("s1"), resolve_at(beyond), pred_of),
            None,
            "the walk is bounded"
        );
        // No predecessor: only the session itself.
        assert_eq!(
            resolve_adoption_chain("s0", None, resolve_at("s1"), pred_of),
            None
        );
        // A cycle terminates unresolved.
        let cyc: HashMap<&str, &str> = [("a", "b"), ("b", "a")].into_iter().collect();
        let mut calls = 0;
        assert_eq!(
            resolve_adoption_chain(
                "a",
                Some("b"),
                |_: &str| {
                    calls += 1;
                    None::<String>
                },
                |id| cyc.get(id).map(|p| p.to_string()),
            ),
            None
        );
        assert_eq!(
            calls, 2,
            "each link is tried once before the cycle stops it"
        );
    }

    /// Review round 2, M-a. A typed `claude --resume X` in a pane records X
    /// against the pane's terminal, but X has its OWN coord identity
    /// (`register_sniffed_session`) and no predecessor. Before X is registered
    /// its finish must stay local-only — NOT be queued to the pane's row,
    /// whose ACK would stamp X `finish_synced` and so stop `register_inner`
    /// from ever re-offering it to X's real row.
    #[test]
    fn a_typed_resume_record_on_a_terminal_never_borrows_the_terminals_row() {
        let _env = env_lock();
        std::env::remove_var("QONTINUI_SESSION_AUTOMATION_REGISTER");
        let (reg, _dir) = registrar();
        let (store, _sdir) = attach_store(&reg);
        let pinned = "pane-pinned-at-spawn";
        let terminal = "term-pane";
        let pane_coord_id = Uuid::new_v4();
        attach_one_terminal(&reg, pinned, pane_coord_id);
        let x = Uuid::new_v4().to_string();
        open_on(&store, pinned, terminal, None);
        open_on(&store, &x, terminal, None);
        let _ = store.set_finished(&x, true, None).unwrap();
        let sniffed = store.get(&x).unwrap();
        assert!(
            reg.session_id_for(&x).is_none(),
            "precondition: no registrar entry"
        );

        assert_eq!(
            reg.forward_finish_change(&sniffed),
            FinishSync::LocalOnly(LocalOnlyReason::NoCoordSession),
            "a record that merely NAMES the pane is not resolved through it"
        );
        let mut unmarked = sniffed.clone();
        unmarked.finished_at = None;
        assert_eq!(
            reg.forward_finish_change(&unmarked),
            FinishSync::LocalOnly(LocalOnlyReason::NoCoordSession),
            "nor is its unmark"
        );
        assert!(
            reg.deliver_owed_finish(pinned, terminal, pane_coord_id)
                .is_empty(),
            "the pane's bind owes nothing on X's behalf"
        );
        assert!(
            reg.inner.outbox.pending().unwrap().is_empty(),
            "nothing queued to the pane's row"
        );
        assert!(
            !store.get(&x).unwrap().finish_synced,
            "X's mark stays owed, for X's own registration to re-offer"
        );
    }

    // ------------------------------------------------------------------
    // Plan `2026-11-12-transcript-autobind-adopts-a-previous-boot-row-that-
    // a-live-pane-has-replaced`: the pane-row owner, the live-pane adoption
    // (D1), the tenant stamp (D3), the one transfer and its movers (D4) and
    // the re-key seam (D2).
    // ------------------------------------------------------------------

    use crate::claude_session::pane_row_owner::PaneRowFacts;
    use crate::session::coord_identity::RekeySource;

    const PANE_TENANT: Uuid = Uuid::from_u128(0x9a7e_0000_0000_4000_8000_0000_0000_000a);

    /// The live pane rows the registrar's pane-row lookup answers (row →
    /// tenant per D3), mutable by the test.
    fn attach_live_rows(reg: &AiCoordRegistrar) -> Arc<Mutex<HashMap<Uuid, NewSessionTenant>>> {
        let rows: Arc<Mutex<HashMap<Uuid, NewSessionTenant>>> = Default::default();
        let r = rows.clone();
        reg.attach_pane_row_tenant(move |row| {
            r.lock().unwrap().get(&row).map(|t| PaneRowFacts {
                tenant: *t,
                bound_at_ms: Some(1_000),
                bind_seq: Some(1),
            })
        });
        rows
    }

    /// The terminal lookup exactly as main.rs wires it (the production
    /// newest-bound rule), over mutable `(pinned, (row, bind seq))` panes.
    type Panes = Arc<Mutex<Vec<(String, Option<(Uuid, u64)>)>>>;
    fn attach_panes(reg: &AiCoordRegistrar) -> Panes {
        let panes: Panes = Default::default();
        let p = panes.clone();
        reg.attach_terminal_coord_lookup(move |csid| {
            let g = p.lock().unwrap();
            crate::terminal::manager::resolve_pinned_coord(
                g.iter().map(|(pin, b)| (pin.as_str(), *b)),
                csid,
            )
        });
        panes
    }

    fn rows_of_kind(reg: &AiCoordRegistrar, kind: SessionEventKind) -> Vec<OutboxRow> {
        reg.inner
            .outbox
            .pending()
            .unwrap()
            .into_iter()
            .filter(|r| r.event_kind == kind.as_str())
            .collect()
    }

    type OutboxRow = crate::session::local_store::OutboxRecord;

    /// D1 + D4: the pane pinned to P adopted its row R; the seam then saw the
    /// pane's process run X (an in-pane `/resume X`). X's live-pane adoption
    /// TAKES R — the pin is evicted, keeps no row, and closing it queues
    /// nothing for R (X still runs there).
    #[test]
    fn a_live_pane_adoption_evicts_the_pin_the_seam_replaced() {
        let _env = env_lock();
        std::env::remove_var("QONTINUI_SESSION_AUTOMATION_REGISTER");
        let (reg, _dir) = registrar();
        let (p, x) = ("pane-pin-p", "in-pane-resume-x");
        let r = Uuid::new_v4();
        attach_live_rows(&reg)
            .lock()
            .unwrap()
            .insert(r, NewSessionTenant::Undetermined);
        attach_panes(&reg)
            .lock()
            .unwrap()
            .push((p.to_string(), Some((r, 1))));
        assert_eq!(
            reg.bind_transcript_session(p, Some(r), None, ResumeParams::default()),
            Ok(r)
        );
        assert_eq!(reg.live_terminal_row(p).map(|l| l.row), Some(r));

        // The seam advances R's owner to X; X is unbound, so nothing moves.
        assert_eq!(
            reg.note_pane_row(r, x, RekeySource::ProviderRegistry),
            MoveOutcome::Unbound
        );
        assert_eq!(reg.session_id_for(x), None, "the seam never binds");
        assert_eq!(reg.live_terminal_row(x).map(|l| l.row), Some(r));
        assert_eq!(reg.live_terminal_row(p), None, "the pin lost its row");

        assert_eq!(
            reg.bind_transcript_session_on_live_pane(
                x,
                r,
                NewSessionTenant::Undetermined,
                ResumeParams::default()
            ),
            Ok(r)
        );
        assert_eq!(reg.session_id_for(x), Some(r));
        assert_eq!(reg.session_id_for(p), None, "the pin was evicted");
        assert_eq!(reg.task_run_id_for(&r), Some(x.to_string()));
        assert_eq!(
            reg.recorded_row(x).map(|r| r.origin),
            Some(RecordedRowOrigin::Adopted)
        );

        reg.close_session(p);
        assert!(
            reg.inner.outbox.pending().unwrap().is_empty(),
            "closing the evicted pin queues nothing for R"
        );
        assert_eq!(reg.session_id_for(x), Some(r));
    }

    /// The live-pane adoption of a row another id OWNS is refused — the owner
    /// entry is re-validated inside the R6 section.
    #[test]
    fn a_live_pane_adoption_of_a_row_another_id_owns_is_refused() {
        let _env = env_lock();
        std::env::remove_var("QONTINUI_SESSION_AUTOMATION_REGISTER");
        let (reg, _dir) = registrar();
        let r = Uuid::new_v4();
        attach_live_rows(&reg)
            .lock()
            .unwrap()
            .insert(r, NewSessionTenant::Undetermined);
        reg.note_pane_row(r, "owner-y", RekeySource::ProviderRegistry);
        assert_eq!(
            reg.bind_transcript_session_on_live_pane(
                "other-x",
                r,
                NewSessionTenant::Undetermined,
                ResumeParams::default()
            ),
            Err(TranscriptBindRefusal::CoordSessionInUse)
        );
        assert_eq!(reg.session_id_for("other-x"), None);
    }

    /// The typed-resume discriminator (M-a beside the owner rule): a typed
    /// `claude --resume X` registers X's OWN sniffed row S first; the seam
    /// later advances the pane's row R to X; an auto-bind attempt for X then
    /// finds X bound. X stays on S — neither the seam nor the live-pane door
    /// moves a sniffed entry.
    #[test]
    fn a_typed_resume_keeps_its_sniffed_row_after_the_seam_advances_the_pane_owner() {
        let _env = env_lock();
        std::env::remove_var("QONTINUI_SESSION_AUTOMATION_REGISTER");
        let (reg, _dir) = registrar();
        let (p, x) = ("pane-pinned-p", "typed-resume-x");
        let r = Uuid::new_v4();
        attach_live_rows(&reg)
            .lock()
            .unwrap()
            .insert(r, NewSessionTenant::Undetermined);
        attach_panes(&reg)
            .lock()
            .unwrap()
            .push((p.to_string(), Some((r, 1))));

        let s = reg
            .register_sniffed_session(x, "typed resume", None)
            .expect("sniffed");
        assert_ne!(s, r);
        assert_eq!(
            reg.note_pane_row(r, x, RekeySource::ProviderRegistry),
            MoveOutcome::NotEligible
        );
        assert_eq!(
            reg.bind_transcript_session_on_live_pane(
                x,
                r,
                NewSessionTenant::Undetermined,
                ResumeParams::default()
            ),
            Ok(s),
            "an R6 hit: X is already bound, to its own row"
        );
        assert_eq!(reg.session_id_for(x), Some(s));
        assert_eq!(
            reg.finish_session(x, Some(3)),
            FinishSync::Queued {
                coord_session_id: s
            }
        );
    }

    /// D3: the adopted pane row carries the pane row's own tenant, on every
    /// write; an unresolved scope sends no top-level `tenant_id`, records no
    /// tenant, and is never filled with the machine default.
    #[test]
    fn a_live_pane_adoption_stamps_the_pane_rows_tenant() {
        const MACHINE: Uuid = Uuid::from_u128(0x3ac4_0000_0000_4000_8000_0000_0000_0001);
        let _env = env_lock();
        std::env::remove_var("QONTINUI_SESSION_AUTOMATION_REGISTER");
        let (reg, _dir) = registrar_with_tenant(|| Some(MACHINE));
        let (stated, unresolved) = (Uuid::new_v4(), Uuid::new_v4());

        reg.bind_transcript_session_on_live_pane(
            "stated-x",
            stated,
            NewSessionTenant::Stated(PANE_TENANT),
            ResumeParams::default(),
        )
        .unwrap();
        reg.bind_transcript_session_on_live_pane(
            "unresolved-x",
            unresolved,
            NewSessionTenant::Undetermined,
            ResumeParams::default(),
        )
        .unwrap();
        assert_eq!(reg.recorded_tenant("stated-x"), Some(PANE_TENANT));
        assert_eq!(reg.recorded_tenant("unresolved-x"), None);

        reg.heartbeat_on_interaction("stated-x");
        reg.heartbeat_on_interaction("unresolved-x");
        let beats = rows_of_kind(&reg, SessionEventKind::Heartbeat);
        assert_eq!(beats.len(), 2, "{beats:?}");
        for b in &beats {
            if b.session_id == stated {
                assert_eq!(b.payload["tenant_id"], json!(PANE_TENANT));
            } else {
                assert_eq!(b.session_id, unresolved);
                assert!(
                    b.payload.get("tenant_id").is_none(),
                    "an unresolved scope sends no tenant_id, never the machine's: {b:?}"
                );
            }
        }
    }

    /// Two live panes pinned to X during a migration overlap: the live-pane
    /// adoption takes the NEWEST-bound pane's row, whatever order the
    /// manager's map yields them in.
    #[test]
    fn a_live_pane_adoption_takes_the_newest_bound_of_two_pinned_panes() {
        let _env = env_lock();
        std::env::remove_var("QONTINUI_SESSION_AUTOMATION_REGISTER");
        for newest_first in [false, true] {
            let (reg, _dir) = registrar();
            let x = "migrated-x";
            let (old, new) = (Uuid::new_v4(), Uuid::new_v4());
            let live = attach_live_rows(&reg);
            live.lock()
                .unwrap()
                .insert(old, NewSessionTenant::Undetermined);
            live.lock()
                .unwrap()
                .insert(new, NewSessionTenant::Stated(PANE_TENANT));
            let panes = attach_panes(&reg);
            let mut v = vec![
                (x.to_string(), Some((old, 10))),
                (x.to_string(), Some((new, 11))),
            ];
            if newest_first {
                v.reverse();
            }
            *panes.lock().unwrap() = v;

            let l = reg.live_terminal_row(x).expect("a live pane hosts X");
            assert_eq!(l.row, new);
            assert_eq!(l.tenant, NewSessionTenant::Stated(PANE_TENANT));
            assert_eq!(
                reg.bind_transcript_session_on_live_pane(
                    x,
                    l.row,
                    l.tenant,
                    ResumeParams::default()
                ),
                Ok(new)
            );
        }
    }

    /// Q3 Amendment 2: after the transfer evicts the pin P from R, a finish for
    /// P is local-only — never queued to R, where X now runs.
    #[test]
    fn a_finish_for_an_evicted_pin_stays_local_only() {
        let _env = env_lock();
        std::env::remove_var("QONTINUI_SESSION_AUTOMATION_REGISTER");
        let (reg, _dir) = registrar();
        let (store, _sdir) = attach_store(&reg);
        let (p, x) = ("evicted-pin-p", "running-x");
        let r = Uuid::new_v4();
        attach_live_rows(&reg)
            .lock()
            .unwrap()
            .insert(r, NewSessionTenant::Undetermined);
        attach_panes(&reg)
            .lock()
            .unwrap()
            .push((p.to_string(), Some((r, 1))));
        open_on(&store, p, "term-pane", None);
        reg.bind_transcript_session(p, Some(r), None, ResumeParams::default())
            .unwrap();
        reg.note_pane_row(r, x, RekeySource::ProviderRegistry);
        reg.bind_transcript_session_on_live_pane(
            x,
            r,
            NewSessionTenant::Undetermined,
            ResumeParams::default(),
        )
        .unwrap();

        let _ = store.set_finished(p, true, None).unwrap();
        assert_eq!(
            reg.forward_finish_change(&store.get(p).unwrap()),
            FinishSync::LocalOnly(LocalOnlyReason::NoCoordSession),
            "the pin's terminal arm no longer answers the row X owns"
        );
        assert_eq!(
            reg.finish_session(p, Some(1)),
            FinishSync::LocalOnly(LocalOnlyReason::NoCoordSession)
        );
        assert!(finished_rows(&reg).is_empty(), "nothing queued to R");
    }

    /// A `/clear` successor that the seam made the pane row's owner still
    /// resolves through its predecessor's pin: the owner check admits an id
    /// of the record's own chain.
    #[test]
    fn a_clear_successor_that_owns_the_pane_row_resolves_through_the_pin() {
        let _env = env_lock();
        std::env::remove_var("QONTINUI_SESSION_AUTOMATION_REGISTER");
        let (reg, _dir) = registrar();
        let (store, _sdir) = attach_store(&reg);
        let (p, y) = ("pinned-before-clear", "cleared-into-y");
        let r = Uuid::new_v4();
        attach_live_rows(&reg)
            .lock()
            .unwrap()
            .insert(r, NewSessionTenant::Undetermined);
        attach_panes(&reg)
            .lock()
            .unwrap()
            .push((p.to_string(), Some((r, 1))));
        open_on(&store, p, "term-pane", None);
        open_on(&store, y, "term-pane", Some(p));
        reg.note_pane_row(r, y, RekeySource::ProviderRegistry);
        let _ = store.set_finished(y, true, None).unwrap();
        assert_eq!(
            reg.forward_finish_change(&store.get(y).unwrap()),
            FinishSync::Queued {
                coord_session_id: r
            }
        );
    }

    /// Review fix #1: a `/clear` in the pane pinned to P makes it run Y, and
    /// Y's transcript binds to the pane row R through coord's pick before the
    /// seam ticks. P's OLDER transcript is then tailed: the owner rule still
    /// answers R for P by the pin seed alone — which is not evidence of what
    /// the pane runs — so neither P's live-pane adoption nor a finish-time
    /// repair for P may take R from Y. Once the seam names Y, P is refused for
    /// the owner reason.
    #[test]
    fn a_pin_seed_alone_never_takes_the_row_from_a_clear_successor() {
        let _env = env_lock();
        std::env::remove_var("QONTINUI_SESSION_AUTOMATION_REGISTER");
        let (reg, _dir) = registrar();
        let (store, _sdir) = attach_store(&reg);
        let (p, y) = ("pinned-before-clear-p", "cleared-into-y");
        let r = Uuid::new_v4();
        attach_live_rows(&reg)
            .lock()
            .unwrap()
            .insert(r, NewSessionTenant::Undetermined);
        attach_panes(&reg)
            .lock()
            .unwrap()
            .push((p.to_string(), Some((r, 1))));
        reg.bind_transcript_session(y, Some(r), None, ResumeParams::default())
            .unwrap();
        assert_eq!(
            reg.live_terminal_row(p).map(|l| l.row),
            Some(r),
            "precondition: the pin seed answers R for P"
        );

        // P's older transcript: the live-pane adoption is refused (auto-bind
        // defers), and Y keeps R.
        assert_eq!(
            reg.bind_transcript_session_on_live_pane(
                p,
                r,
                NewSessionTenant::Undetermined,
                ResumeParams::default()
            ),
            Err(TranscriptBindRefusal::CoordSessionInUse)
        );
        assert_eq!(reg.session_id_for(p), None);
        assert_eq!(reg.session_id_for(y), Some(r));
        assert_eq!(reg.task_run_id_for(&r), Some(y.to_string()));

        // P bound elsewhere (coord's pick) and finished: the repair does not
        // take R either.
        let stale = Uuid::new_v4();
        reg.bind_transcript_session(p, Some(stale), None, ResumeParams::default())
            .unwrap();
        assert_eq!(
            reg.move_onto_pane_row(p, r, Mover::Repair, NewSessionTenant::Undetermined),
            MoveOutcome::Contested
        );
        open_on(&store, p, "term-pane", None);
        let _ = store.set_finished(p, true, None).unwrap();
        assert_eq!(
            reg.forward_finish_change(&store.get(p).unwrap()),
            FinishSync::Queued {
                coord_session_id: stale
            }
        );
        assert_eq!(reg.session_id_for(y), Some(r), "Y still holds R");
        reg.heartbeat_on_interaction(y);
        assert!(rows_of_kind(&reg, SessionEventKind::Heartbeat)
            .iter()
            .any(|h| h.session_id == r));

        // The seam names Y: R is Y's by an entry now, and P is refused on it.
        assert_eq!(
            reg.note_pane_row(r, y, RekeySource::ProviderRegistry),
            MoveOutcome::Unchanged
        );
        assert_eq!(
            reg.move_onto_pane_row(p, r, Mover::Repair, NewSessionTenant::Undetermined),
            MoveOutcome::NotOwner
        );
        assert_eq!(reg.session_id_for(y), Some(r));
    }

    /// Review fix #2: the bind trigger mints no owner entry; the migration
    /// overlap is covered by the owner rule instead. The old pane's row R_old
    /// carries a seam entry for X; a NEW pane pinned to X is bound to R_new
    /// later. The bind moves X onto R_new; the panes are ranked by bind
    /// instant, so the old pane's re-confirmations cannot take X back while
    /// the new pane is live.
    #[test]
    fn a_newer_pane_for_the_id_outranks_the_old_panes_seam_entry() {
        let _env = env_lock();
        std::env::remove_var("QONTINUI_SESSION_AUTOMATION_REGISTER");
        let (reg, _dir) = registrar();
        let rows: Arc<Mutex<HashMap<Uuid, i64>>> = Default::default();
        {
            let rows = rows.clone();
            reg.attach_pane_row_tenant(move |row| {
                rows.lock().unwrap().get(&row).map(|at| PaneRowFacts {
                    tenant: NewSessionTenant::Undetermined,
                    bound_at_ms: Some(*at),
                    bind_seq: Some(*at as u64),
                })
            });
        }
        let panes = attach_panes(&reg);
        let x = "migrated-session-x";
        let (stale, r_old, r_new) = (Uuid::new_v4(), Uuid::new_v4(), Uuid::new_v4());
        rows.lock().unwrap().insert(r_old, 1);
        panes
            .lock()
            .unwrap()
            .push(("old-pane-pin".to_string(), Some((r_old, 1))));
        reg.bind_transcript_session(x, Some(stale), None, ResumeParams::default())
            .unwrap();
        assert_eq!(
            reg.note_pane_row(r_old, x, RekeySource::ProviderRegistry),
            MoveOutcome::Moved { from: stale }
        );

        // The migration's new pane, pinned to X, bound after the entry began.
        let later = chrono::Utc::now().timestamp_millis() + 60_000;
        rows.lock().unwrap().insert(r_new, later);
        panes
            .lock()
            .unwrap()
            .push((x.to_string(), Some((r_new, 2))));
        reg.on_terminal_coord_bind(x, "term-new", r_new);
        assert_eq!(reg.session_id_for(x), Some(r_new));
        assert_eq!(
            reg.inner.pane_rows.owner_of(r_new),
            None,
            "the bind mints no owner entry"
        );
        assert_eq!(reg.live_terminal_row(x).map(|l| l.row), Some(r_new));

        // Second review (A2): the NEW pane's seam tick runs first, so the
        // entry moves to R_new; then the old pane — still running X —
        // re-confirms, interleaved with the new pane's ticks. The later-bound
        // pane keeps X on every tick: no flip back to R_old.
        assert_eq!(
            reg.note_pane_row(r_new, x, RekeySource::ProviderRegistry),
            MoveOutcome::Unchanged
        );
        assert_eq!(reg.inner.pane_rows.owner_of(r_new).as_deref(), Some(x));
        assert_eq!(reg.inner.pane_rows.owner_of(r_old), None);
        for tick in 0..6 {
            assert_eq!(
                reg.note_pane_row(r_old, x, RekeySource::ProviderRegistry),
                MoveOutcome::NotLivePane,
                "old pane re-confirm, tick {tick}"
            );
            assert_eq!(
                reg.inner.pane_rows.owner_of(r_old),
                None,
                "the old pane's re-confirmation never takes the owner back (tick {tick})"
            );
            assert_eq!(
                reg.note_pane_row(r_new, x, RekeySource::ProviderRegistry),
                MoveOutcome::Unchanged,
                "new pane tick {tick}"
            );
            assert_eq!(reg.session_id_for(x), Some(r_new), "tick {tick}");
            assert_eq!(reg.live_terminal_row(x).map(|l| l.row), Some(r_new));
        }

        // What is NOT guaranteed past the later pane's life: once it closes
        // and is swept, the old pane — the only one left running X — takes X
        // back on its next confirmation.
        rows.lock().unwrap().remove(&r_new);
        panes.lock().unwrap().retain(|(pin, _)| pin != x);
        reg.sweep_closed_pane_rows();
        assert_eq!(reg.inner.pane_rows.owner_of(r_new), None, "swept");
        assert_eq!(
            reg.note_pane_row(r_old, x, RekeySource::ProviderRegistry),
            MoveOutcome::Moved { from: r_new }
        );
        assert_eq!(reg.session_id_for(x), Some(r_old));
    }

    /// Second review (A1): the argv rung names the PIN, not what the pane runs
    /// after a `/clear`. A pane spawned with `--session-id P` runs `/clear`
    /// and is now Y; Y binds the pane row R through coord. Every tick the
    /// provider registry has no valid row, so rung 2 confirms P on R — and P
    /// must neither become R's owner nor evict Y. When the provider registry
    /// then names Y, Y owns R and P is refused for the owner reason.
    #[test]
    fn a_rung2_confirmation_of_the_pin_never_takes_the_row_from_a_clear_successor() {
        let _env = env_lock();
        std::env::remove_var("QONTINUI_SESSION_AUTOMATION_REGISTER");
        let (reg, _dir) = registrar();
        let (p, y) = ("spawned-with-session-id-p", "after-clear-y");
        let r = Uuid::new_v4();
        attach_live_rows(&reg)
            .lock()
            .unwrap()
            .insert(r, NewSessionTenant::Undetermined);
        attach_panes(&reg)
            .lock()
            .unwrap()
            .push((p.to_string(), Some((r, 1))));
        // Y binds R through coord's pick; P's older transcript bound elsewhere.
        reg.bind_transcript_session(y, Some(r), None, ResumeParams::default())
            .unwrap();
        let stale = Uuid::new_v4();
        reg.bind_transcript_session(p, Some(stale), None, ResumeParams::default())
            .unwrap();

        for source in [
            RekeySource::Rung2,
            RekeySource::R2Resume,
            RekeySource::Rung2,
        ] {
            assert_eq!(
                reg.note_pane_row(r, p, source),
                MoveOutcome::Contested,
                "{source:?} confirms the pin: no eviction"
            );
            assert_eq!(
                reg.inner.pane_rows.owner_of(r),
                None,
                "{source:?} never advances the owner"
            );
            assert_eq!(reg.session_id_for(y), Some(r), "Y keeps R");
            assert_eq!(reg.session_id_for(p), Some(stale));
        }

        // The provider registry names what the pane runs now: Y.
        assert_eq!(
            reg.note_pane_row(r, y, RekeySource::ProviderRegistry),
            MoveOutcome::Unchanged
        );
        assert_eq!(reg.inner.pane_rows.owner_of(r).as_deref(), Some(y));
        assert_eq!(
            reg.note_pane_row(r, p, RekeySource::Rung2),
            MoveOutcome::NotLivePane,
            "the pin's row now belongs to Y by an entry"
        );
        assert_eq!(reg.session_id_for(y), Some(r));
        assert!(rows_of_kind(&reg, SessionEventKind::Closed).is_empty());
    }

    /// Second review (A4) / third review (A4): a refused pin-seed take is
    /// counted apart from the generic deferral, once per `(row, session)`
    /// pair however often auto-bind retries it.
    #[test]
    fn a_contested_pin_seed_take_is_counted_once_per_pair() {
        let _env = env_lock();
        std::env::remove_var("QONTINUI_SESSION_AUTOMATION_REGISTER");
        let (reg, _dir) = registrar();
        let r = Uuid::new_v4();
        reg.bind_transcript_session("holder-y", Some(r), None, ResumeParams::default())
            .unwrap();
        let before = pin_seed_takes_ever_deferred();
        for _ in 0..3 {
            assert_eq!(
                reg.bind_transcript_session_on_live_pane(
                    "pin-p",
                    r,
                    NewSessionTenant::Undetermined,
                    ResumeParams::default()
                ),
                Err(TranscriptBindRefusal::CoordSessionInUse)
            );
        }
        assert!(pin_seed_takes_ever_deferred() > before);
        assert!(
            !pane_transfer::note_pin_seed_take_deferred(r, "pin-p"),
            "the pair was recorded once; retries add nothing"
        );
    }

    /// Third review (A1): a retried running-id confirmation for a pane that
    /// has since CLOSED must not displace the id's entry on the pane that runs
    /// it now — here pane B, which reached X by an in-pane `/resume` (it is
    /// not pinned to X).
    #[test]
    fn a_confirmation_for_a_closed_pane_never_displaces_the_live_panes_entry() {
        let _env = env_lock();
        std::env::remove_var("QONTINUI_SESSION_AUTOMATION_REGISTER");
        let (reg, _dir) = registrar();
        let live = attach_live_rows(&reg);
        let x = "resumed-in-pane-b";
        let (r_a, r_b) = (Uuid::new_v4(), Uuid::new_v4());
        live.lock()
            .unwrap()
            .insert(r_b, NewSessionTenant::Undetermined);
        reg.note_pane_row(r_b, x, RekeySource::ProviderRegistry);
        assert_eq!(reg.inner.pane_rows.owner_of(r_b).as_deref(), Some(x));

        // Pane A (closed: no live terminal holds R_A) has a deferred hook
        // re-key for X that fires now.
        assert_eq!(
            reg.note_pane_row(r_a, x, RekeySource::Hook),
            MoveOutcome::NotLivePane
        );
        assert_eq!(
            reg.inner.pane_rows.owner_of(r_a),
            None,
            "never parked on R_A"
        );
        assert_eq!(reg.inner.pane_rows.owner_of(r_b).as_deref(), Some(x));
        assert_eq!(reg.live_terminal_row(x).map(|l| l.row), Some(r_b));
    }

    /// Third review (A2): pane B, pinned to X and bound later, `/clear`ed to Y
    /// (R_B is Y's by an entry). The older pane A still runs X; B's pin must
    /// not block A's advance, or X would be routable nowhere while B lives.
    #[test]
    fn a_later_pin_whose_row_another_id_owns_does_not_block_the_advance() {
        let _env = env_lock();
        std::env::remove_var("QONTINUI_SESSION_AUTOMATION_REGISTER");
        let (reg, _dir) = registrar();
        let rows: Arc<Mutex<HashMap<Uuid, i64>>> = Default::default();
        {
            let rows = rows.clone();
            reg.attach_pane_row_tenant(move |row| {
                rows.lock().unwrap().get(&row).map(|at| PaneRowFacts {
                    tenant: NewSessionTenant::Undetermined,
                    bound_at_ms: Some(*at),
                    bind_seq: Some(*at as u64),
                })
            });
        }
        let panes = attach_panes(&reg);
        let (x, y) = ("still-running-in-a", "b-after-clear");
        let (r_a, r_b) = (Uuid::new_v4(), Uuid::new_v4());
        rows.lock().unwrap().insert(r_a, 100);
        rows.lock().unwrap().insert(r_b, 200);
        panes
            .lock()
            .unwrap()
            .push(("pane-a-pin".to_string(), Some((r_a, 1))));
        panes.lock().unwrap().push((x.to_string(), Some((r_b, 2))));
        reg.note_pane_row(r_b, y, RekeySource::ProviderRegistry);
        assert_eq!(reg.inner.pane_rows.owner_of(r_b).as_deref(), Some(y));

        reg.note_pane_row(r_a, x, RekeySource::ProviderRegistry);
        assert_eq!(
            reg.inner.pane_rows.owner_of(r_a).as_deref(),
            Some(x),
            "B's pin does not outrank A: B runs Y now"
        );
        assert_eq!(reg.live_terminal_row(x).map(|l| l.row), Some(r_a));
    }

    /// The bind trigger does not move X onto a row whose owner entry names
    /// another id: `NotOwner`, nothing evicted, counted.
    #[test]
    fn the_bind_trigger_does_not_move_onto_a_row_another_id_owns() {
        let _env = env_lock();
        std::env::remove_var("QONTINUI_SESSION_AUTOMATION_REGISTER");
        let (reg, _dir) = registrar();
        let (x, y) = ("bound-x", "owner-y");
        let (stale, r) = (Uuid::new_v4(), Uuid::new_v4());
        attach_live_rows(&reg)
            .lock()
            .unwrap()
            .insert(r, NewSessionTenant::Undetermined);
        reg.bind_transcript_session(x, Some(stale), None, ResumeParams::default())
            .unwrap();
        reg.note_pane_row(r, y, RekeySource::ProviderRegistry);
        reg.bind_transcript_session_on_live_pane(
            y,
            r,
            NewSessionTenant::Undetermined,
            ResumeParams::default(),
        )
        .unwrap();

        let before = pane_row_moves_not_owner();
        assert_eq!(
            reg.move_onto_pane_row(x, r, Mover::Bind, NewSessionTenant::Undetermined),
            MoveOutcome::NotOwner
        );
        assert!(pane_row_moves_not_owner() > before, "counted");
        reg.on_terminal_coord_bind(x, "term-x", r);
        assert_eq!(reg.session_id_for(x), Some(stale), "nothing moved");
        assert_eq!(reg.session_id_for(y), Some(r), "nothing evicted");
        assert_eq!(reg.task_run_id_for(&r), Some(y.to_string()));
    }

    /// D4's finish-time repair: X adopted a stale row R′ while its pane is
    /// bound to R, and no seam or bind trigger ran. The finish moves the entry
    /// first, so it and the next heartbeat address R, and the repair is
    /// counted.
    #[test]
    fn a_finish_repairs_a_stale_adoption_onto_the_live_pane_row() {
        let _env = env_lock();
        std::env::remove_var("QONTINUI_SESSION_AUTOMATION_REGISTER");
        let (reg, _dir) = registrar();
        let (store, _sdir) = attach_store(&reg);
        let x = "pane-hosted-x";
        let (stale, r) = (Uuid::new_v4(), Uuid::new_v4());
        attach_live_rows(&reg)
            .lock()
            .unwrap()
            .insert(r, NewSessionTenant::Stated(PANE_TENANT));
        attach_panes(&reg)
            .lock()
            .unwrap()
            .push((x.to_string(), Some((r, 1))));
        open_on(&store, x, "term-pane", None);
        reg.bind_transcript_session(x, Some(stale), None, ResumeParams::default())
            .unwrap();

        let before = registrar_terminal_row_disagreements();
        let _ = store.set_finished(x, true, None).unwrap();
        assert_eq!(
            reg.forward_finish_change(&store.get(x).unwrap()),
            FinishSync::Queued {
                coord_session_id: r
            }
        );
        assert!(registrar_terminal_row_disagreements() > before, "counted");
        assert_eq!(reg.session_id_for(x), Some(r));
        reg.heartbeat_on_interaction(x);
        let beats = rows_of_kind(&reg, SessionEventKind::Heartbeat);
        assert_eq!(beats.len(), 1);
        assert_eq!(beats[0].session_id, r);
        assert_eq!(beats[0].payload["tenant_id"], json!(PANE_TENANT));
        assert!(
            rows_of_kind(&reg, SessionEventKind::Closed).is_empty(),
            "an ADOPTED stale row is left to coord's reaper"
        );
    }

    /// The shape #2711's override asserted the other way: a SNIFFED X beside a
    /// live pane pinned to X keeps its own row — the repair never moves a
    /// sniffed entry.
    #[test]
    fn a_finish_does_not_move_a_sniffed_entry_beside_a_pinned_pane() {
        let _env = env_lock();
        std::env::remove_var("QONTINUI_SESSION_AUTOMATION_REGISTER");
        let (reg, _dir) = registrar();
        let (store, _sdir) = attach_store(&reg);
        let x = "sniffed-x";
        let r = Uuid::new_v4();
        attach_live_rows(&reg)
            .lock()
            .unwrap()
            .insert(r, NewSessionTenant::Undetermined);
        attach_panes(&reg)
            .lock()
            .unwrap()
            .push((x.to_string(), Some((r, 1))));
        open_on(&store, x, "term-pane", None);
        let s = reg
            .register_sniffed_session(x, "typed resume", None)
            .unwrap();
        let _ = store.set_finished(x, true, None).unwrap();
        assert_eq!(
            reg.forward_finish_change(&store.get(x).unwrap()),
            FinishSync::Queued {
                coord_session_id: s
            }
        );
        assert_eq!(reg.session_id_for(x), Some(s));
    }

    /// Taken from #2711 (`a_rebind_observer_moves_heartbeat_progress_and_tenant_to_the_new_row`),
    /// tenant per D3: with NO terminal lookup attached, the coord-bind
    /// observer alone moves every row-keyed write (heartbeat, progress,
    /// finish, the inject resolver) onto the pane row, which reads ADOPTED and
    /// carries the pane row's own tenant — and no `tenant_id` when the pane
    /// row's scope is unresolved.
    #[test]
    fn a_terminal_bind_moves_every_row_keyed_write_onto_the_pane_row() {
        let _env = env_lock();
        std::env::remove_var("QONTINUI_SESSION_AUTOMATION_REGISTER");
        let (reg, _dir) = registrar();
        let live = attach_live_rows(&reg);
        let csid = "respawned-pane-session";
        let (old, new) = (Uuid::new_v4(), Uuid::new_v4());
        live.lock()
            .unwrap()
            .insert(new, NewSessionTenant::Stated(PANE_TENANT));
        reg.bind_transcript_session(
            csid,
            Some(old),
            Some(OWNING_TENANT),
            ResumeParams::default(),
        )
        .unwrap();

        reg.on_terminal_coord_bind(csid, "term-new", new);

        assert_eq!(reg.session_id_for(csid), Some(new));
        assert_eq!(reg.task_run_id_for(&new), Some(csid.to_string()));
        assert_eq!(reg.task_run_id_for(&old), None);
        assert_eq!(reg.recorded_tenant(csid), Some(PANE_TENANT));
        assert_eq!(
            reg.recorded_row(csid).map(|r| r.origin),
            Some(RecordedRowOrigin::Adopted),
            "the pane row was minted elsewhere, never reported as minted here"
        );
        reg.heartbeat_on_interaction(csid);
        reg.progress_on_interaction(csid);
        assert_eq!(
            reg.finish_session(csid, Some(9)),
            FinishSync::Queued {
                coord_session_id: new
            }
        );
        let pending = reg.inner.outbox.pending().unwrap();
        assert_eq!(pending.len(), 3, "{pending:?}");
        for row in &pending {
            assert_eq!(
                row.session_id, new,
                "{} row addressed the old row",
                row.event_kind
            );
            assert_eq!(row.payload["id"], json!(new));
            assert_eq!(
                row.payload["tenant_id"],
                json!(PANE_TENANT),
                "{} row lost the pane row's tenant",
                row.event_kind
            );
        }

        // A pane row whose scope is unresolved: the writes carry no tenant.
        let other = "respawned-unresolved";
        let (old2, new2) = (Uuid::new_v4(), Uuid::new_v4());
        reg.bind_transcript_session(
            other,
            Some(old2),
            Some(OWNING_TENANT),
            ResumeParams::default(),
        )
        .unwrap();
        reg.on_terminal_coord_bind(other, "term-new2", new2);
        assert_eq!(reg.session_id_for(other), Some(new2));
        assert_eq!(reg.recorded_tenant(other), None);
        reg.heartbeat_on_interaction(other);
        let beat = rows_of_kind(&reg, SessionEventKind::Heartbeat)
            .into_iter()
            .find(|r| r.session_id == new2)
            .expect("heartbeat to the pane row");
        assert!(beat.payload.get("tenant_id").is_none(), "{beat:?}");
    }

    /// Taken from #2711: an old row this registrar MINTED has no other closer,
    /// so the transfer closes it — stamped with ITS OWN tenant. A second bind
    /// to the same row is a no-op and closes nothing more.
    #[test]
    fn a_rebind_closes_an_old_row_this_registrar_minted() {
        let _env = env_lock();
        std::env::remove_var("QONTINUI_SESSION_AUTOMATION_REGISTER");
        let (reg, _dir) = registrar();
        let csid = "minted-then-respawned";
        let minted = reg
            .bind_transcript_session(csid, None, Some(OWNING_TENANT), ResumeParams::default())
            .unwrap();
        let new = Uuid::new_v4();
        reg.on_terminal_coord_bind(csid, "term-new", new);
        assert_eq!(
            reg.move_onto_pane_row(csid, new, Mover::Bind, NewSessionTenant::Undetermined),
            MoveOutcome::Unchanged
        );
        let closed = rows_of_kind(&reg, SessionEventKind::Closed);
        assert_eq!(closed.len(), 1, "{closed:?}");
        assert_eq!(closed[0].session_id, minted);
        assert_eq!(closed[0].payload["id"], json!(minted));
        assert_eq!(closed[0].payload["tenant_id"], json!(OWNING_TENANT));
        assert_eq!(reg.session_id_for(csid), Some(new));
    }

    /// Taken from #2711.
    #[test]
    fn rebind_to_the_same_row_is_a_no_op() {
        let _env = env_lock();
        std::env::remove_var("QONTINUI_SESSION_AUTOMATION_REGISTER");
        let (reg, _dir) = registrar();
        let csid = "same-row-session";
        let row = Uuid::new_v4();
        assert_eq!(
            reg.move_onto_pane_row(csid, row, Mover::Bind, NewSessionTenant::Undetermined),
            MoveOutcome::Unbound,
            "a first bind has nothing to move"
        );
        reg.on_terminal_coord_bind(csid, "term", row);
        assert_eq!(reg.session_id_for(csid), None, "and binds nothing");

        reg.bind_transcript_session(
            csid,
            Some(row),
            Some(OWNING_TENANT),
            ResumeParams::default(),
        )
        .unwrap();
        assert_eq!(
            reg.move_onto_pane_row(csid, row, Mover::Bind, NewSessionTenant::Undetermined),
            MoveOutcome::Unchanged
        );
        reg.on_terminal_coord_bind(csid, "term", row);
        assert_eq!(reg.session_id_for(csid), Some(row));
        assert_eq!(reg.task_run_id_for(&row), Some(csid.to_string()));
        assert_eq!(reg.recorded_tenant(csid), Some(OWNING_TENANT));
        assert!(reg.inner.outbox.pending().unwrap().is_empty());
    }

    /// Taken from #2711: main.rs's coord-bind observer calls
    /// `on_terminal_coord_bind` (which moves the entry, then delivers owed
    /// marks), not `deliver_owed_finish` alone. The closure is not reachable
    /// from a unit test, so the wiring is pinned by source scan.
    #[test]
    fn the_coord_bind_observer_rebinds_the_registrar() {
        let main = include_str!("../main.rs");
        let (_, after) = main
            .split_once("term_for_session.attach_coord_bind_observer(")
            .expect("main.rs attaches the coord-bind observer");
        let region: String = after.chars().take(400).collect();
        assert!(
            region.contains("r.on_terminal_coord_bind(pinned, terminal_id, coord_id)"),
            "{region}"
        );
        assert!(!region.contains("r.deliver_owed_finish("), "{region}");
    }

    /// Phase 2: main.rs wires the re-key seam's observer to
    /// `note_pane_row`, and the live-pane-row lookup to the terminal manager
    /// and the session registry (source scan, as above).
    #[test]
    fn the_rekey_observer_is_wired_to_the_registrar() {
        let main = include_str!("../main.rs");
        let (_, after) = main
            .split_once("registry.attach_rekey_observer(")
            .expect("main.rs attaches the re-key observer");
        let region: String = after.chars().take(300).collect();
        assert!(
            region.contains("r.note_pane_row(row, csid, source)"),
            "{region}"
        );
        let (_, after) = main
            .split_once("ai_coord_registrar.attach_pane_row_tenant(")
            .expect("main.rs attaches the pane-row lookup");
        let region: String = after.chars().take(1200).collect();
        assert!(region.contains(".coord_row_bound_at(row)"), "{region}");
        assert!(region.contains(".tenant_scope_of(row)"), "{region}");
        assert!(
            region.contains("return PaneRowLookup::Unknown;"),
            "an unreadable plane must answer Unknown, never Gone: {region}"
        );
    }

    /// Taken from #2711 (vet D5): after the registrar follows a migrated pane
    /// to its new row, the OLD pane's exit close must not close the live row
    /// through the store's close observer. The migration marks the old
    /// terminal superseded, so the store answers `TerminalSuperseded` and
    /// fires nothing; a close racing ahead of the mark is a mis-bound
    /// `NotFound`, which fires nothing either.
    #[test]
    fn closing_the_superseded_pane_after_a_rebind_leaves_the_live_row_open() {
        use crate::session::session_lifecycle_store::{test_open_record, CloseOutcome};
        let _env = env_lock();
        std::env::remove_var("QONTINUI_SESSION_AUTOMATION_REGISTER");
        let (reg, _dir) = registrar();
        let reg = Arc::new(reg);
        let (store, _store_dir) = attach_store(&reg);
        {
            let reg = Arc::downgrade(&reg);
            store.attach_close_observer(move |csid| {
                if let Some(r) = reg.upgrade() {
                    r.close_session(csid);
                }
            });
        }
        // Non-uuid: keeps the attached store's handle hook network-silent.
        let csid = "migrated-pane-session";
        let (old, new) = (Uuid::new_v4(), Uuid::new_v4());
        let on = |terminal: &str| {
            let mut rec = test_open_record(csid);
            rec.terminal_id = terminal.to_string();
            rec.origin =
                Some(crate::session::session_lifecycle_store::ORIGIN_AUTHORITATIVE.to_string());
            rec
        };
        store.record_open(on("term-old"));
        reg.bind_transcript_session(csid, Some(old), None, ResumeParams::default())
            .unwrap();

        // The migration: the record re-keys onto the new pane, which is bound
        // to its freshly minted row; then the old pane is marked and closed.
        store.record_open(on("term-new"));
        reg.on_terminal_coord_bind(csid, "term-new", new);
        store.mark_terminal_superseded("term-old", "term-new");
        assert!(matches!(
            store.record_close_checked(csid, Some("term-old"), "pty-exit"),
            CloseOutcome::TerminalSuperseded { .. }
        ));
        assert!(matches!(
            store.record_close_checked(csid, Some("term-old"), "pty-exit"),
            CloseOutcome::NotFound { .. }
        ));

        assert_eq!(
            reg.session_id_for(csid),
            Some(new),
            "the live row stays bound"
        );
        assert_eq!(store.get(csid).unwrap().state, "open");
        assert!(
            rows_of_kind(&reg, SessionEventKind::Closed).is_empty(),
            "no coord Closed for either row of a live session"
        );
    }

    /// The registry + registrar wired as main.rs wires them: the seam's
    /// observer calls `note_pane_row`, and the live-pane-row lookup answers
    /// the rows in `live` with the registry's own tenant scope.
    fn wire_seam(
        registry: &Arc<crate::session::SessionRegistry>,
        reg: &Arc<AiCoordRegistrar>,
        live: Arc<Mutex<std::collections::HashSet<Uuid>>>,
    ) {
        let r = Arc::downgrade(reg);
        registry.attach_rekey_observer(move |row, csid, source| {
            if let Some(r) = r.upgrade() {
                r.note_pane_row(row, csid, source);
            }
        });
        let sreg = Arc::downgrade(registry);
        reg.attach_pane_row_tenant(move |row| {
            if !live.lock().unwrap().contains(&row) {
                return None;
            }
            Some(PaneRowFacts {
                tenant: crate::claude_session::pane_row_owner::tenant_from_scope(
                    sreg.upgrade()?.tenant_scope_of(row),
                ),
                bound_at_ms: Some(1_000),
                bind_seq: Some(1),
            })
        });
    }

    /// Plan Phase 2 "Done when" — the finding's reproduction. After a runner
    /// restart, auto-bind adopted the PREVIOUS boot's row for X while the pane
    /// hosting X runs on its own new row R. The re-key seam then confirms R
    /// onto X; the session's finish must be queued to R, the pane row.
    #[test]
    fn a_pane_sessions_finish_after_a_restart_lands_on_the_pane_row() {
        use crate::session::coord_identity::{confirm_for_terminal, RekeyOutcome, RekeySource};
        let _amb = crate::test_env::isolated_ambient();
        let _env = env_lock();
        std::env::remove_var("QONTINUI_SESSION_AUTOMATION_REGISTER");
        let sdir = tempfile::tempdir().unwrap();
        let (registry, _soutbox) = crate::session::coord_identity::tests::registry(sdir.path());
        const PIN: &str = "90aea717-0000-4000-8000-000000000001";
        const X: &str = "90aea717-0000-4000-8000-0000000000aa";
        let pane_row = registry
            .register_external_with_lineage(
                crate::session::coord_identity::tests::intent(),
                None,
                Some(PIN.into()),
            )
            .unwrap();
        let (reg, _dir) = registrar();
        let reg = Arc::new(reg);
        let live: Arc<Mutex<std::collections::HashSet<Uuid>>> = Default::default();
        live.lock().unwrap().insert(pane_row);
        wire_seam(&registry, &reg, live);

        // Boot: auto-bind ran ahead of the pane's bind and adopted coord's
        // pick — the previous boot's row, still active.
        let previous_boot_row = Uuid::new_v4();
        reg.bind_transcript_session(X, Some(previous_boot_row), None, ResumeParams::default())
            .unwrap();
        assert_eq!(reg.session_id_for(X), Some(previous_boot_row));

        // The seam confirms the pane row onto X (provider registry).
        assert_eq!(
            confirm_for_terminal(
                &registry,
                "t1",
                Some(pane_row),
                X,
                RekeySource::ProviderRegistry
            ),
            RekeyOutcome::Queued
        );
        assert_eq!(reg.session_id_for(X), Some(pane_row));

        // The finish.
        let (store, _sdir2) = attach_store(&reg);
        {
            let r = Arc::downgrade(&reg);
            store.attach_finish_observer(move |rec| match r.upgrade() {
                Some(r) => r.forward_finish_change(rec),
                None => FinishSync::LocalOnly(LocalOnlyReason::NoForwarder),
            });
        }
        store.record_open(crate::session::session_lifecycle_store::test_open_record(X));
        let out = store.set_finished(X, true, None).unwrap();
        assert_eq!(
            out.coord,
            FinishSync::Queued {
                coord_session_id: pane_row
            },
            "the finish names the pane row, not the previous boot's"
        );
        assert!(
            reg.inner
                .outbox
                .pending()
                .unwrap()
                .iter()
                .all(|r| r.session_id != previous_boot_row),
            "nothing is written to the previous boot's row after the move"
        );
    }

    /// Phase 2: after adopting R′ for X, a seam confirm of the pane row R onto
    /// X moves the entry — through `Queued` and through `AlreadyCurrent`, and
    /// through `confirm_for_session` (the retry doors) as well as
    /// `confirm_for_terminal` — so the finish and the heartbeat address R. An
    /// ADOPTED R′ gets no `Closed`.
    #[test]
    fn a_seam_confirm_moves_an_adopted_entry_onto_the_pane_row() {
        use crate::session::coord_identity::{
            confirm_for_session, confirm_for_terminal, RekeyOutcome, RekeySource,
        };
        let _amb = crate::test_env::isolated_ambient();
        let _env = env_lock();
        std::env::remove_var("QONTINUI_SESSION_AUTOMATION_REGISTER");
        const PIN: &str = "5ea70000-0000-4000-8000-000000000001";
        const X: &str = "5ea70000-0000-4000-8000-0000000000aa";
        const Y: &str = "5ea70000-0000-4000-8000-0000000000bb";
        let sdir = tempfile::tempdir().unwrap();
        let (registry, _o) = crate::session::coord_identity::tests::registry(sdir.path());
        let intent = crate::session::coord_identity::tests::intent;
        let (reg, _dir) = registrar();
        let reg = Arc::new(reg);
        let live: Arc<Mutex<std::collections::HashSet<Uuid>>> = Default::default();
        wire_seam(&registry, &reg, live.clone());

        // Queued, through the terminal door.
        let r1 = registry
            .register_external_with_lineage(intent(), None, Some(PIN.into()))
            .unwrap();
        live.lock().unwrap().insert(r1);
        let stale1 = Uuid::new_v4();
        reg.bind_transcript_session(X, Some(stale1), None, ResumeParams::default())
            .unwrap();
        assert_eq!(
            confirm_for_terminal(&registry, "t1", Some(r1), X, RekeySource::ProviderRegistry),
            RekeyOutcome::Queued
        );
        assert_eq!(reg.session_id_for(X), Some(r1));
        assert_eq!(
            reg.finish_session(X, Some(1)),
            FinishSync::Queued {
                coord_session_id: r1
            }
        );
        reg.heartbeat_on_interaction(X);
        assert!(rows_of_kind(&reg, SessionEventKind::Heartbeat)
            .iter()
            .all(|h| h.session_id == r1));

        // AlreadyCurrent, through the session door: the record already
        // carries Y when the registrar's stale entry appears.
        let r2 = registry
            .register_external_with_lineage(intent(), None, Some(PIN.into()))
            .unwrap();
        assert_eq!(
            confirm_for_session(&registry, r2, Y, RekeySource::ProviderRegistry),
            RekeyOutcome::Queued,
            "the observer fires, but R2 is no live pane yet: nothing moves"
        );
        live.lock().unwrap().insert(r2);
        let stale2 = Uuid::new_v4();
        reg.bind_transcript_session(Y, Some(stale2), None, ResumeParams::default())
            .unwrap();
        assert_eq!(
            confirm_for_session(&registry, r2, Y, RekeySource::ProviderRegistry),
            RekeyOutcome::AlreadyCurrent
        );
        assert_eq!(reg.session_id_for(Y), Some(r2));
        assert_eq!(
            reg.finish_session(Y, Some(2)),
            FinishSync::Queued {
                coord_session_id: r2
            }
        );
        assert!(
            rows_of_kind(&reg, SessionEventKind::Closed).is_empty(),
            "an adopted R′ gets no Closed"
        );
    }

    /// Phase 2: the seam never moves a sniffed or pinned-plane entry, and
    /// never binds an absent one.
    #[test]
    fn the_seam_moves_no_sniffed_or_pinned_entry_and_binds_nothing() {
        let _env = env_lock();
        std::env::remove_var("QONTINUI_SESSION_AUTOMATION_REGISTER");
        let (reg, _dir) = registrar();
        let live = attach_live_rows(&reg);
        let (r1, r2, r3) = (Uuid::new_v4(), Uuid::new_v4(), Uuid::new_v4());
        for r in [r1, r2, r3] {
            live.lock()
                .unwrap()
                .insert(r, NewSessionTenant::Undetermined);
        }
        let s = reg
            .register_sniffed_session("sniffed-x", "typed resume", None)
            .unwrap();
        assert_eq!(
            reg.note_pane_row(r1, "sniffed-x", RekeySource::ProviderRegistry),
            MoveOutcome::NotEligible
        );
        assert_eq!(reg.session_id_for("sniffed-x"), Some(s));

        let p = reg
            .register_session("pinned-task-run", "ai session", None)
            .unwrap();
        assert_eq!(
            reg.note_pane_row(r2, "pinned-task-run", RekeySource::ProviderRegistry),
            MoveOutcome::NotEligible
        );
        assert_eq!(reg.session_id_for("pinned-task-run"), Some(p));

        assert_eq!(
            reg.note_pane_row(r3, "absent-x", RekeySource::ProviderRegistry),
            MoveOutcome::Unbound
        );
        assert_eq!(reg.session_id_for("absent-x"), None);
        assert!(rows_of_kind(&reg, SessionEventKind::Closed).is_empty());
    }

    /// Phase 2 (re-vet): an auto-bind-MINTED `reverse[X] = M` (coord did not
    /// know X when auto-bind ran) is moved onto the pane row, and exactly one
    /// `Closed` is queued for M, stamped with M's tenant; a second confirm
    /// queues nothing more.
    #[test]
    fn the_seam_moves_a_minted_entry_and_closes_the_minted_row_once() {
        let _env = env_lock();
        std::env::remove_var("QONTINUI_SESSION_AUTOMATION_REGISTER");
        let (reg, _dir) = registrar();
        let live = attach_live_rows(&reg);
        let r = Uuid::new_v4();
        live.lock()
            .unwrap()
            .insert(r, NewSessionTenant::Stated(PANE_TENANT));
        let x = "minted-by-autobind";
        let m = reg
            .bind_transcript_session(x, None, Some(OWNING_TENANT), ResumeParams::default())
            .unwrap();

        assert_eq!(
            reg.note_pane_row(r, x, RekeySource::ProviderRegistry),
            MoveOutcome::Moved { from: m }
        );
        assert_eq!(
            reg.note_pane_row(r, x, RekeySource::ProviderRegistry),
            MoveOutcome::Unchanged
        );
        let closed = rows_of_kind(&reg, SessionEventKind::Closed);
        assert_eq!(closed.len(), 1, "{closed:?}");
        assert_eq!(closed[0].session_id, m);
        assert_eq!(closed[0].payload["tenant_id"], json!(OWNING_TENANT));
        assert_eq!(reg.session_id_for(x), Some(r));
        assert_eq!(reg.recorded_tenant(x), Some(PANE_TENANT));
    }

    #[test]
    fn pinned_register_also_forwards_claude_code_session_id() {
        // The addressability fix: coord's `create_session` upserts
        // `coord.agent_sessions(id = claude_code_session_id, device_id)`, and
        // that row is what the mailbox scopes on AND what the fabric handle
        // register must present as `agent_session_id`. Sending it only on the
        // sniffed plane left pinned/agentic sessions unaddressable and their
        // handle register refused 403.
        let _env = env_lock();
        std::env::remove_var("QONTINUI_SESSION_AUTOMATION_REGISTER");
        let (reg, _dir) = registrar();
        let trid = Uuid::new_v4().to_string();

        reg.register_session(&trid, "purpose", None).unwrap();

        let pending = reg.inner.outbox.pending().unwrap();
        assert_eq!(pending.len(), 1);
        // Pinned plane keeps its task_run_id AND now carries the anchor.
        assert_eq!(pending[0].payload["task_run_id"], json!(trid));
        assert_eq!(pending[0].payload["claude_code_session_id"], json!(trid));
    }

    #[test]
    fn non_uuid_anchor_omits_claude_code_session_id() {
        // coord types the field `Option<Uuid>`, so forwarding a non-uuid
        // anchor would fail deserialization of the WHOLE create body and
        // break session registration itself. Omit instead.
        let _env = env_lock();
        std::env::remove_var("QONTINUI_SESSION_AUTOMATION_REGISTER");
        let (reg, _dir) = registrar();

        reg.register_sniffed_session("not-a-uuid", "Terminal 9", None)
            .unwrap();

        let pending = reg.inner.outbox.pending().unwrap();
        assert_eq!(pending.len(), 1);
        assert!(
            pending[0].payload.get("claude_code_session_id").is_none(),
            "a non-uuid anchor must be omitted, not sent and rejected"
        );
    }

    #[test]
    fn reregister_is_idempotent_no_duplicate_started_row() {
        let _env = env_lock();
        std::env::remove_var("QONTINUI_SESSION_AUTOMATION_REGISTER");
        let (reg, _dir) = registrar();
        let trid = Uuid::new_v4().to_string();

        let first = reg.register_session(&trid, "purpose", None).unwrap();
        let second = reg.register_session(&trid, "purpose", None).unwrap();
        assert_eq!(first, second, "re-register returns the same coord id");

        // Still exactly one Started row — R6 idempotency.
        let started = reg
            .inner
            .outbox
            .pending()
            .unwrap()
            .into_iter()
            .filter(|r| r.event_kind == SessionEventKind::Started.as_str())
            .count();
        assert_eq!(started, 1);
    }

    #[test]
    fn sniffed_register_writes_terminal_claude_row_without_task_run_id() {
        let _env = env_lock();
        std::env::remove_var("QONTINUI_SESSION_AUTOMATION_REGISTER");
        let (reg, _dir) = registrar();
        let csid = Uuid::new_v4().to_string();

        let coord_id = reg
            .register_sniffed_session(&csid, "Terminal 3", None)
            .unwrap();

        // Same R4 index, keyed on claude_session_id.
        assert_eq!(
            reg.task_run_id_for(&coord_id).as_deref(),
            Some(csid.as_str())
        );
        assert_eq!(reg.session_id_for(&csid), Some(coord_id));

        // Exactly one Started row: kind terminal_claude (NEVER agentic — coord
        // auto-continues stale agentic sessions, and this is an operator
        // pane), NO task_run_id, and the durable anchor forwarded as
        // claude_code_session_id.
        let pending = reg.inner.outbox.pending().unwrap();
        assert_eq!(pending.len(), 1);
        assert_eq!(pending[0].event_kind, SessionEventKind::Started.as_str());
        assert_eq!(pending[0].payload["kind"], json!("terminal_claude"));
        assert!(pending[0].payload.get("task_run_id").is_none());
        assert_eq!(pending[0].payload["claude_code_session_id"], json!(csid));
        assert_eq!(pending[0].payload["id"], json!(coord_id));
    }

    #[test]
    fn sniffed_reregister_is_idempotent_no_duplicate_started_row() {
        // R6 for the sniffed plane: a re-sniff of the same live session (the
        // operator re-types the resume line, or a restore storm re-observes
        // it) must not re-register — one Started row per session per process.
        let _env = env_lock();
        std::env::remove_var("QONTINUI_SESSION_AUTOMATION_REGISTER");
        let (reg, _dir) = registrar();
        let csid = Uuid::new_v4().to_string();

        let first = reg
            .register_sniffed_session(&csid, "Terminal 1", None)
            .unwrap();
        let second = reg
            .register_sniffed_session(&csid, "Terminal 1", None)
            .unwrap();
        assert_eq!(first, second, "re-sniff returns the same coord id");

        let started = reg
            .inner
            .outbox
            .pending()
            .unwrap()
            .into_iter()
            .filter(|r| r.event_kind == SessionEventKind::Started.as_str())
            .count();
        assert_eq!(started, 1);
    }

    #[test]
    fn sniffed_and_pinned_planes_share_one_dedupe_keyspace() {
        // The pinned plane's task_run_id IS its claude_session_id, so a
        // session that registered as pinned must no-op when the sniff later
        // observes the same id (and vice versa) — no duplicate coord row.
        let _env = env_lock();
        std::env::remove_var("QONTINUI_SESSION_AUTOMATION_REGISTER");
        let (reg, _dir) = registrar();
        let id = Uuid::new_v4().to_string();

        let pinned = reg.register_session(&id, "purpose", None).unwrap();
        let sniffed = reg
            .register_sniffed_session(&id, "Terminal 2", None)
            .unwrap();
        assert_eq!(pinned, sniffed, "one coord identity across both planes");
        assert_eq!(reg.inner.outbox.pending().unwrap().len(), 1);
    }

    #[test]
    fn sniffed_disabled_gate_registers_nothing() {
        let _env = env_lock();
        std::env::set_var("QONTINUI_SESSION_AUTOMATION_REGISTER", "0");
        let (reg, _dir) = registrar();
        let csid = Uuid::new_v4().to_string();
        assert!(reg
            .register_sniffed_session(&csid, "Terminal 1", None)
            .is_none());
        assert!(reg.inner.outbox.pending().unwrap().is_empty());
        assert!(reg.session_id_for(&csid).is_none());
        std::env::remove_var("QONTINUI_SESSION_AUTOMATION_REGISTER");
    }

    #[test]
    fn concurrent_sniffed_registers_serialize_to_one_started_row() {
        // Review W1: `spawn_register_typed_resume` dispatches a detached task
        // per typed line, so a restore storm can race N registrations of ONE
        // claude_session_id. The atomic check-and-reserve must serialize
        // them: whatever the interleaving, exactly one Started row is
        // written and every racer returns the same coord id.
        let _env = env_lock();
        std::env::remove_var("QONTINUI_SESSION_AUTOMATION_REGISTER");
        let (reg, _dir) = registrar();
        let csid = Uuid::new_v4().to_string();

        let barrier = Arc::new(std::sync::Barrier::new(2));
        let ids: Vec<Option<Uuid>> = std::thread::scope(|s| {
            let handles: Vec<_> = (0..2)
                .map(|_| {
                    let reg = reg.clone();
                    let csid = csid.clone();
                    let barrier = barrier.clone();
                    s.spawn(move || {
                        barrier.wait();
                        reg.register_sniffed_session(&csid, "Terminal 1", None)
                    })
                })
                .collect();
            handles.into_iter().map(|h| h.join().unwrap()).collect()
        });

        let first = ids[0].expect("racer 0 must resolve a coord id");
        assert!(
            ids.iter().all(|i| *i == Some(first)),
            "every racer must observe the same coord id: {ids:?}"
        );
        let started = reg
            .inner
            .outbox
            .pending()
            .unwrap()
            .into_iter()
            .filter(|r| r.event_kind == SessionEventKind::Started.as_str())
            .count();
        assert_eq!(started, 1, "exactly one Started row despite the race");
        assert_eq!(reg.session_id_for(&csid), Some(first));
        assert_eq!(reg.task_run_id_for(&first).as_deref(), Some(csid.as_str()));
    }

    #[test]
    fn handle_hook_fires_on_fresh_register_and_sniffed_r6_hit_only() {
        // Review W3: a sniffed R6 hit (hand-resume of an already-registered
        // session) must REFIRE the handle hook so the server-side rebind
        // re-points the handle's terminal_id at the new pane; a pinned R6
        // hit must NOT (unchanged pinned semantics). Counter increments
        // pre-store-gate, so this stays network-silent (no store attached).
        let _env = env_lock();
        std::env::remove_var("QONTINUI_SESSION_AUTOMATION_REGISTER");
        let (reg, _dir) = registrar();
        let id = Uuid::new_v4().to_string();

        // Fresh pinned registration fires the hook once.
        reg.register_session(&id, "purpose", None).unwrap();
        assert_eq!(reg.handle_hook_fire_count(), 1);

        // Pinned re-register (R6 hit) does NOT refire.
        reg.register_session(&id, "purpose", None).unwrap();
        assert_eq!(reg.handle_hook_fire_count(), 1);

        // Sniffed R6 hit on the SAME session (operator hand-resumed the
        // pinned session) REFIRES the rebind.
        reg.register_sniffed_session(&id, "Terminal 2", None)
            .unwrap();
        assert_eq!(reg.handle_hook_fire_count(), 2);

        // Fresh sniffed registration of a different session fires once more.
        let other = Uuid::new_v4().to_string();
        reg.register_sniffed_session(&other, "Terminal 3", None)
            .unwrap();
        assert_eq!(reg.handle_hook_fire_count(), 3);

        // Sniffed re-sniff hit also refires (rebind is idempotent).
        reg.register_sniffed_session(&other, "Terminal 3", None)
            .unwrap();
        assert_eq!(reg.handle_hook_fire_count(), 4);
    }

    #[test]
    fn a_mark_made_before_registration_is_delivered_when_the_session_registers() {
        // Review W2: a finished mark set while the session had no R4 entry
        // enqueued nothing. Registration must deliver the write it still owes,
        // queued after `Started`. A non-uuid anchor keeps the attached store's
        // handle hook network-silent (it returns before spawning).
        let _env = env_lock();
        std::env::remove_var("QONTINUI_SESSION_AUTOMATION_REGISTER");
        let (reg, _dir) = registrar();
        let store_dir = tempfile::tempdir().unwrap();
        let store = Arc::new(
            crate::session::session_lifecycle_store::SessionLifecycleStore::open(
                store_dir.path().join("terminal-sessions.json"),
            )
            .unwrap(),
        );
        reg.attach_lifecycle_store(store.clone());
        let csid = "not-a-uuid-marked-early";
        store.record_open(
            crate::session::session_lifecycle_store::TerminalSessionRecord {
                resume_flags: None,
                claude_session_id: csid.to_string(),
                config_dir: None,
                working_dir: Some("C:/repo".to_string()),
                page_id: "default".to_string(),
                zone_index: 0,
                title: Some("Terminal 1".to_string()),
                terminal_id: "term-1".to_string(),
                opened_at: 0,
                last_seen_at: 0,
                state: "open".to_string(),
                closed_at: None,
                close_reason: None,
                provider: crate::session::session_lifecycle_store::DEFAULT_PROVIDER.to_string(),
                lane: crate::session::session_lifecycle_store::SessionLane::Pty,
                origin: None,
                restore_pending_at: None,
                awaiting_account_since: None,
                confirmed_at: None,
                handle: None,
                account_label: None,
                account_wrapper: None,
                session_name: None,
                name_source: None,
                tenant_id: None,
                task_run_id: None,
                bypass_permissions: None,
                restored_from_boot_at: None,
                restore_tier: None,
                finished_at: None,
                wind_down_outcome: None,
                wind_down_at: None,
                wind_down_arm: None,
                finish_reason: None,
                finish_synced: false,
                finish_coord_session_id: None,
                finish_coord_readdressed: false,
                spawn_device_default: None,
                adopted_from: None,
                last_session_start_at: None,
                gate_id: None,
                gate_consuming_device_id: None,
                gate_bound_boot_ms: None,
                pane_native_terminal: None,
                spawn: None,
                run: Default::default(),
                gate_dispatched_at: None,
            },
        );
        let finished_at = store
            .set_finished(csid, true, None)
            .unwrap()
            .record
            .finished_at;

        assert!(
            reg.inner.outbox.pending().unwrap().is_empty(),
            "no coord row yet — nothing can be enqueued"
        );

        let coord_id = reg
            .register_sniffed_session(csid, "Terminal 1", None)
            .unwrap();

        let kinds: Vec<String> = reg
            .inner
            .outbox
            .pending()
            .unwrap()
            .into_iter()
            .filter(|r| r.session_id == coord_id)
            .map(|r| r.event_kind)
            .collect();
        assert_eq!(
            kinds,
            vec![
                SessionEventKind::Started.as_str().to_string(),
                SessionEventKind::Finished.as_str().to_string(),
            ],
            "the owed Finished write follows Started"
        );
        let pending = reg.inner.outbox.pending().unwrap();
        assert_eq!(
            pending.last().unwrap().payload["finished_at"],
            json!(finished_at)
        );
    }

    #[test]
    fn store_close_observer_closes_sniffed_coord_row() {
        // Review W2 end-to-end (minus Tauri): wire a lifecycle store's close
        // observer to close_session the way main.rs does, register a sniffed
        // session, then record_close the record — the coord row must get a
        // Closed outbox row and the index must evict.
        let _amb = crate::test_env::isolated_ambient();
        std::env::remove_var("QONTINUI_SESSION_AUTOMATION_REGISTER");
        let (reg, _dir) = registrar();
        let store_dir = tempfile::tempdir().unwrap();
        let store = Arc::new(
            crate::session::session_lifecycle_store::SessionLifecycleStore::open(
                store_dir.path().join("terminal-sessions.json"),
            )
            .unwrap(),
        );
        {
            // main.rs wires this through a Weak to avoid the Arc cycle; the
            // test uses a plain clone (registrar is cheap-to-clone shared
            // state, and the test scope owns both ends).
            let reg_for_obs = reg.clone();
            store.attach_close_observer(move |csid| reg_for_obs.close_session(csid));
        }

        let csid = Uuid::new_v4().to_string();
        store.record_open(
            crate::session::session_lifecycle_store::TerminalSessionRecord {
                resume_flags: None,
                claude_session_id: csid.clone(),
                config_dir: None,
                working_dir: Some("C:/repo".to_string()),
                page_id: "default".to_string(),
                zone_index: 0,
                title: Some("Terminal 1".to_string()),
                terminal_id: "term-1".to_string(),
                opened_at: 0,
                last_seen_at: 0,
                state: "open".to_string(),
                closed_at: None,
                close_reason: None,
                provider: crate::session::session_lifecycle_store::DEFAULT_PROVIDER.to_string(),
                lane: crate::session::session_lifecycle_store::SessionLane::Pty,
                origin: None,
                restore_pending_at: None,
                awaiting_account_since: None,
                confirmed_at: None,
                handle: None,
                account_label: None,
                account_wrapper: None,
                session_name: None,
                name_source: None,
                tenant_id: None,
                task_run_id: None,
                bypass_permissions: None,
                restored_from_boot_at: None,
                restore_tier: None,
                finished_at: None,
                wind_down_outcome: None,
                wind_down_at: None,
                wind_down_arm: None,
                finish_reason: None,
                finish_synced: false,
                finish_coord_session_id: None,
                finish_coord_readdressed: false,
                spawn_device_default: None,
                adopted_from: None,
                last_session_start_at: None,
                gate_id: None,
                gate_consuming_device_id: None,
                gate_bound_boot_ms: None,
                pane_native_terminal: None,
                spawn: None,
                run: Default::default(),
                gate_dispatched_at: None,
            },
        );
        let coord_id = reg
            .register_sniffed_session(&csid, "Terminal 1", None)
            .unwrap();

        store.record_close(&csid, "poll-dead");

        // Index evicted + a Closed row enqueued for the coord id.
        assert!(reg.session_id_for(&csid).is_none());
        let closed =
            reg.inner.outbox.pending().unwrap().into_iter().any(|r| {
                r.event_kind == SessionEventKind::Closed.as_str() && r.session_id == coord_id
            });
        assert!(closed, "record_close must propagate to a coord Closed row");

        // A repeat close is a no-op (observer only fires on a REAL
        // transition): still exactly one Closed row.
        store.record_close(&csid, "poll-dead");
        let closed_count = reg
            .inner
            .outbox
            .pending()
            .unwrap()
            .into_iter()
            .filter(|r| r.event_kind == SessionEventKind::Closed.as_str())
            .count();
        assert_eq!(closed_count, 1);
    }

    #[test]
    fn sniffed_close_emits_closed_row_and_evicts_index() {
        // close_session is keyed on the same claude_session_id keyspace, so
        // a sniffed registration can be closed by the same path.
        let _env = env_lock();
        std::env::remove_var("QONTINUI_SESSION_AUTOMATION_REGISTER");
        let (reg, _dir) = registrar();
        let csid = Uuid::new_v4().to_string();
        let coord_id = reg
            .register_sniffed_session(&csid, "Terminal 1", None)
            .unwrap();
        reg.close_session(&csid);
        assert!(reg.session_id_for(&csid).is_none());
        let closed =
            reg.inner.outbox.pending().unwrap().into_iter().any(|r| {
                r.event_kind == SessionEventKind::Closed.as_str() && r.session_id == coord_id
            });
        assert!(closed);
    }

    #[test]
    fn heartbeat_only_after_register_and_keyed_by_session() {
        let _env = env_lock();
        std::env::remove_var("QONTINUI_SESSION_AUTOMATION_REGISTER");
        let (reg, _dir) = registrar();
        let trid = Uuid::new_v4().to_string();

        // Heartbeat before registration is a no-op (no row).
        reg.heartbeat_on_interaction(&trid);
        assert!(reg
            .inner
            .outbox
            .pending()
            .unwrap()
            .iter()
            .all(|r| r.event_kind != SessionEventKind::Heartbeat.as_str()));

        let coord_id = reg.register_session(&trid, "purpose", None).unwrap();
        reg.heartbeat_on_interaction(&trid);

        let hb: Vec<_> = reg
            .inner
            .outbox
            .pending()
            .unwrap()
            .into_iter()
            .filter(|r| r.event_kind == SessionEventKind::Heartbeat.as_str())
            .collect();
        assert_eq!(hb.len(), 1, "exactly one interaction heartbeat");
        assert_eq!(hb[0].session_id, coord_id);
    }

    #[test]
    fn progress_only_after_register_and_keyed_by_session() {
        let _env = env_lock();
        std::env::remove_var("QONTINUI_SESSION_AUTOMATION_REGISTER");
        let (reg, _dir) = registrar();
        let trid = Uuid::new_v4().to_string();

        // Progress before registration is a no-op (no row) — this is also how
        // the kill switch disables it (unregistered → no R4 index entry).
        reg.progress_on_interaction(&trid);
        assert!(reg
            .inner
            .outbox
            .pending()
            .unwrap()
            .iter()
            .all(|r| r.event_kind != SessionEventKind::Progress.as_str()));

        let coord_id = reg.register_session(&trid, "purpose", None).unwrap();
        reg.progress_on_interaction(&trid);

        let prog: Vec<_> = reg
            .inner
            .outbox
            .pending()
            .unwrap()
            .into_iter()
            .filter(|r| r.event_kind == SessionEventKind::Progress.as_str())
            .collect();
        assert_eq!(prog.len(), 1, "exactly one interaction progress row");
        assert_eq!(prog[0].session_id, coord_id);
        // Minimal body advances the work axis; coord stamps last_progress_at.
        assert_eq!(prog[0].payload["session_status"], json!("working"));
    }

    #[test]
    fn progress_disabled_gate_is_noop() {
        let _env = env_lock();
        std::env::set_var("QONTINUI_SESSION_AUTOMATION_REGISTER", "0");
        let (reg, _dir) = registrar();
        let trid = Uuid::new_v4().to_string();
        // Disabled → register is a no-op → no index entry → progress no-ops.
        assert!(reg.register_session(&trid, "purpose", None).is_none());
        reg.progress_on_interaction(&trid);
        assert!(reg.inner.outbox.pending().unwrap().is_empty());
        std::env::remove_var("QONTINUI_SESSION_AUTOMATION_REGISTER");
    }

    #[test]
    fn close_emits_closed_row_and_evicts_index() {
        let _env = env_lock();
        std::env::remove_var("QONTINUI_SESSION_AUTOMATION_REGISTER");
        let (reg, _dir) = registrar();
        let trid = Uuid::new_v4().to_string();

        let coord_id = reg.register_session(&trid, "purpose", None).unwrap();
        reg.close_session(&trid);

        // Index evicted both ways.
        assert!(reg.task_run_id_for(&coord_id).is_none());
        assert!(reg.session_id_for(&trid).is_none());

        // A Closed row was written for the coord id.
        let closed =
            reg.inner.outbox.pending().unwrap().into_iter().any(|r| {
                r.event_kind == SessionEventKind::Closed.as_str() && r.session_id == coord_id
            });
        assert!(closed, "a Closed outbox row must be emitted on close");
    }

    #[test]
    fn report_commits_enqueues_commit_report_row() {
        let _env = env_lock();
        std::env::remove_var("QONTINUI_COMMIT_LINEAGE_REPORT");
        let (reg, _dir) = registrar();

        reg.report_commits(
            "qontinui/qontinui-runner",
            "feat/x",
            vec!["sha1".into(), "sha2".into()],
        );

        let pending = reg.inner.outbox.pending().unwrap();
        assert_eq!(pending.len(), 1);
        let row = &pending[0];
        assert_eq!(row.event_kind, SessionEventKind::CommitReport.as_str());
        assert_eq!(row.payload["repo"], json!("qontinui/qontinui-runner"));
        assert_eq!(row.payload["branch"], json!("feat/x"));
        assert_eq!(row.payload["shas"], json!(["sha1", "sha2"]));
        // No session id is carried in the body — coord resolves it server-side.
        assert!(row.payload.get("agent_session_id").is_none());
    }

    #[test]
    fn report_commits_per_branch_seq_lane_is_deterministic() {
        let _env = env_lock();
        std::env::remove_var("QONTINUI_COMMIT_LINEAGE_REPORT");
        let (reg, _dir) = registrar();

        reg.report_commits("o/r", "main", vec!["a".into()]);
        reg.report_commits("o/r", "main", vec!["b".into()]);
        let pending = reg.inner.outbox.pending().unwrap();
        // Both reports for the same (repo, branch) share one seq lane (same
        // synthetic session id), so seqs are 1 then 2.
        assert_eq!(pending.len(), 2);
        assert_eq!(pending[0].session_id, pending[1].session_id);
        assert_eq!(pending[0].seq, 1);
        assert_eq!(pending[1].seq, 2);
    }

    #[test]
    fn report_commits_skips_empty_shas() {
        let _env = env_lock();
        std::env::remove_var("QONTINUI_COMMIT_LINEAGE_REPORT");
        let (reg, _dir) = registrar();
        reg.report_commits("o/r", "main", vec![]);
        reg.report_commits("o/r", "main", vec!["   ".into()]);
        assert!(reg.inner.outbox.pending().unwrap().is_empty());
    }

    #[test]
    fn report_commits_disabled_gate_is_noop() {
        let _env = env_lock();
        std::env::set_var("QONTINUI_COMMIT_LINEAGE_REPORT", "0");
        let (reg, _dir) = registrar();
        reg.report_commits("o/r", "main", vec!["a".into()]);
        assert!(reg.inner.outbox.pending().unwrap().is_empty());
        std::env::remove_var("QONTINUI_COMMIT_LINEAGE_REPORT");
    }

    /// Phase 9 of plan
    /// `2026-09-18-notifications-are-agent-actions-and-alerts-are-agent-work`:
    /// the notification body rides the outbox VERBATIM on the lane it was
    /// given — coord's body is `deny_unknown_fields`, so nothing may be added.
    #[test]
    fn report_agent_notification_enqueues_the_body_verbatim() {
        let _env = env_lock();
        std::env::remove_var("QONTINUI_AGENT_ACTION_NOTIFY");
        let (reg, _dir) = registrar();
        let lane = Uuid::new_v4();
        let body = json!({
            "action": "force_push",
            "artifact": "feat/x",
            "reversible": "restore",
            "repo": "o/r",
            "undo": "1a2b3c4",
        });

        reg.report_agent_notification(lane, body.clone());

        let pending = reg.inner.outbox.pending().unwrap();
        assert_eq!(pending.len(), 1);
        assert_eq!(
            pending[0].event_kind,
            SessionEventKind::AgentNotification.as_str()
        );
        assert_eq!(pending[0].session_id, lane);
        assert_eq!(pending[0].payload, body);
    }

    #[test]
    fn report_agent_notification_disabled_gate_is_noop() {
        let _env = env_lock();
        std::env::set_var("QONTINUI_AGENT_ACTION_NOTIFY", "off");
        let (reg, _dir) = registrar();
        reg.report_agent_notification(Uuid::new_v4(), json!({"action": "publish"}));
        assert!(reg.inner.outbox.pending().unwrap().is_empty());
        std::env::remove_var("QONTINUI_AGENT_ACTION_NOTIFY");
    }

    #[test]
    fn agent_logs_gate_defaults_on_and_only_falsy_disables() {
        let _env = env_lock();
        std::env::remove_var("QONTINUI_AGENT_LOGS_FROM_SESSIONS");
        // Default (unset) is ON — the feature is standard after the rollout
        // burn-in; deployed runners need no per-environment config.
        assert!(agent_logs_from_sessions_enabled());

        // Only an explicit falsy value disables it (the ops kill-switch).
        for off in ["0", "false", "off", "no", "FALSE", "Off", "No"] {
            std::env::set_var("QONTINUI_AGENT_LOGS_FROM_SESSIONS", off);
            assert!(
                !agent_logs_from_sessions_enabled(),
                "value {off:?} must disable the gate (kill-switch)"
            );
        }
        // Unset, truthy, empty, or unrecognized all leave it ON.
        for on in ["1", "true", "on", "yes", "", "garbage"] {
            std::env::set_var("QONTINUI_AGENT_LOGS_FROM_SESSIONS", on);
            assert!(
                agent_logs_from_sessions_enabled(),
                "value {on:?} must leave the gate ON (only explicit falsy disables)"
            );
        }
        std::env::remove_var("QONTINUI_AGENT_LOGS_FROM_SESSIONS");
    }

    #[test]
    fn emitter_off_gate_yields_no_emitter() {
        let _env = env_lock();
        std::env::set_var("QONTINUI_AGENT_LOGS_FROM_SESSIONS", "0");
        assert!(AgentLogEmitter::start(Uuid::new_v4(), "a-session", None).is_none());
        std::env::remove_var("QONTINUI_AGENT_LOGS_FROM_SESSIONS");
    }

    /// A private emitter service whose coord base never resolves, so a flush
    /// returns before building a client or opening a socket. It refreshes its
    /// own leaked gauge rather than the process-wide one, so concurrent tests
    /// never read each other's queues.
    fn offline_service() -> (EmitterService, &'static std::sync::atomic::AtomicUsize) {
        fn no_coord() -> Option<String> {
            None
        }
        let gauge: &'static std::sync::atomic::AtomicUsize =
            Box::leak(Box::new(std::sync::atomic::AtomicUsize::new(0)));
        let service =
            EmitterService::spawn(no_coord, gauge).expect("the test box can spawn one thread");
        (service, gauge)
    }

    /// Poll a service's gauge until it reads `expected` or the wait runs out.
    /// The bound is two flush intervals: the service refreshes the gauge after
    /// every pass, and a close is acted on in the pass that receives it, so
    /// anything longer means the close was not honoured.
    fn wait_for_live_agents(gauge: &std::sync::atomic::AtomicUsize, expected: usize) -> bool {
        let deadline = std::time::Instant::now() + AGENT_LOG_FLUSH_INTERVAL * 2;
        let read = || gauge.load(std::sync::atomic::Ordering::Relaxed);
        while std::time::Instant::now() < deadline {
            if read() == expected {
                return true;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        read() == expected
    }

    /// Threads of this process whose `comm` starts with `prefix` (Linux only:
    /// procfs is the one place a thread NAME is readable without a handle).
    /// The kernel truncates `comm` to 15 bytes, so the old per-session
    /// `agent-log-emit-<uuid>` threads read exactly `agent-log-emit-` and the
    /// service's `agent-log-emitter` reads `agent-log-emitt` — distinguishable.
    #[cfg(target_os = "linux")]
    fn threads_named(prefix: &str) -> Option<usize> {
        let tasks = std::fs::read_dir("/proc/self/task").ok()?;
        Some(
            tasks
                .flatten()
                .filter_map(|t| std::fs::read_to_string(t.path().join("comm")).ok())
                .filter(|comm| comm.trim_end().starts_with(prefix))
                .count(),
        )
    }

    /// Regression for the swallowed `Close` (plan
    /// `2026-08-28-runner-thread-and-socket-leak-wedges-the-accept-path`).
    ///
    /// `close()` sends `Entry(session_closed)` then `Close` back to back. The
    /// old per-session `drain_loop` received the entry, then coalesced the
    /// burst with `while let Ok(EmitMsg::Entry(e)) = rx.try_recv()` — which
    /// pulled the `Close` off the channel and, because the pattern did not
    /// match it, discarded it. With coord unreachable the entry was requeued
    /// forever and the thread, its client and its runtime lived until process
    /// exit. Against that loop this test would have timed out with the agent's
    /// queue still held; against the service the `Close(agent_id)` arm drops
    /// the queue in the same pass, whatever the final flush's outcome.
    #[test]
    fn close_after_emit_drops_the_agents_queue() {
        let (service, gauge) = offline_service();
        let agent = Uuid::new_v4();
        let device = Some(Uuid::new_v4());
        let handle =
            AgentLogEmitter::with_service(&service, agent, device, None, LogSession::default());

        handle.emit("info", "stdout", Some(json!({ "text": "hello" })));
        assert!(
            wait_for_live_agents(gauge, 1),
            "the entry must open the agent's queue before the close is sent — \
             otherwise the assertion below would pass on the gauge's initial 0"
        );
        handle.close();

        assert!(
            wait_for_live_agents(gauge, 0),
            "the service still holds {} queue(s) two flush intervals after close()",
            gauge.load(std::sync::atomic::Ordering::Relaxed)
        );

        // A line after the close opens a fresh queue (coord is unreachable
        // here, so it is retained), and another close drops it again — the
        // close arm is not one-shot per agent.
        handle.emit("info", "stdout", Some(json!({ "text": "late" })));
        assert!(
            wait_for_live_agents(gauge, 1),
            "a post-close entry must open a queue"
        );
        handle.close();
        assert!(
            wait_for_live_agents(gauge, 0),
            "a second close must drop the fresh queue"
        );
    }

    /// Regression for the thread-per-session leak: 50 handles must add at
    /// most the service's own threads, never one per handle.
    ///
    /// On Linux the assertion is STRUCTURAL, read from `/proc/self/task/*/comm`:
    /// after 50 handles have emitted and closed, no thread named with the old
    /// per-session prefix `agent-log-emit-` exists at all. That cannot be
    /// false-failed by a neighbouring test spawning threads of its own, and it
    /// is red against the old design by construction (50 `agent-log-emit-<uuid>`
    /// threads).
    ///
    /// The reads are ORDERED, and the order is the point (coord finding
    /// `186eca22`). Rust std applies `Builder::name` inside the child, before
    /// its closure runs, so until the service thread is first scheduled its
    /// `comm` is inherited and matches no prefix — under CPU contention a read
    /// taken right after `spawn()` saw no `agent-log-emitt` thread at all. So
    /// the test first proves THIS service's thread has run a pass: a sentinel
    /// handle emits one line and the service's own gauge must reach 1. The
    /// gauge is per-service while thread names are process-wide — a
    /// neighbouring test's offline service also carries `agent-log-emitter`,
    /// so a poll on the name would prove nothing about this one. The negative
    /// checks are then read only after every handle has been closed AND the
    /// service has absorbed those closes (the gauge back at 0) — the latest
    /// point the test can observe before reading names.
    /// They stay point-in-time, not a proof: a per-handle thread that exists
    /// but has never been scheduled still carries an inherited `comm` that no
    /// prefix here matches — the `family` read is a prefix match too, and on
    /// Linux there is no count-based backstop behind it.
    ///
    /// Elsewhere, where thread names are unreadable, the fallback is
    /// the process thread count within `baseline + 2` — `+1` for this test's
    /// private `agent-log-emitter` thread and one of headroom for the reqwest
    /// runtime the production service builds lazily (this offline service never
    /// does) — retried a bounded number of times because the reading is
    /// process-wide and a neighbour's short-lived thread can push one sample
    /// over.
    #[test]
    fn fifty_handles_add_no_thread_each() {
        #[cfg(target_os = "linux")]
        {
            let (service, gauge) = offline_service();
            // Sync on THIS service's gauge before reading any name: the gauge
            // reaching 1 means the service thread has run a pass, and a thread
            // that has run is already named.
            let open = || {
                let session = LogSession::default();
                AgentLogEmitter::with_service(&service, Uuid::new_v4(), None, None, session)
            };
            let sentinel = open();
            sentinel.emit("info", "stdout", Some(json!({ "text": "sentinel" })));
            assert!(
                wait_for_live_agents(gauge, 1),
                "the service thread never ran a pass — the sentinel's queue did not open \
                 within two flush intervals"
            );
            assert!(
                threads_named("agent-log-emitt").is_some_and(|n| n >= 1),
                "the service thread itself must exist while the service is alive"
            );

            let handles: Vec<AgentLogEmitter> = (0..50).map(|_| open()).collect();
            for handle in &handles {
                handle.started("thread-count regression");
                handle.stream_line("one line");
                handle.close();
            }
            // Close the sentinel LAST and wait for 0: every send came from this
            // thread, so the channel's FIFO order means the gauge cannot reach
            // 0 until all 50 closes and the sentinel's have been absorbed.
            sentinel.close();
            assert!(
                wait_for_live_agents(gauge, 0),
                "{} queue(s) still held after every handle and the sentinel closed",
                gauge.load(std::sync::atomic::Ordering::Relaxed)
            );
            let per_session =
                threads_named("agent-log-emit-").expect("/proc/self/task is readable on Linux");
            assert_eq!(
                per_session, 0,
                "{per_session} thread(s) carry the per-session prefix — the emitter is \
                 spawning per handle again"
            );
            // Family backstop: whatever suffix a per-handle thread might carry
            // under the `agent-log` prefix, 50 handles must not have produced
            // anything like 50 emitter-family threads. Other tests hold a
            // handful of offline services at most.
            let family = threads_named("agent-log").expect("procfs readable");
            assert!(
                family < 50,
                "{family} agent-log* threads — one per handle again under a new name?"
            );
            drop(sentinel);
            drop(handles);
            drop(service);
        }
        #[cfg(not(target_os = "linux"))]
        {
            const ATTEMPTS: usize = 3;
            let mut readings: Vec<(usize, usize)> = Vec::new();
            for _ in 0..ATTEMPTS {
                let Some(baseline) = crate::health_monitor::thread_count_reading() else {
                    eprintln!("thread count is UNREADABLE on this platform — bound not asserted");
                    return;
                };
                let (service, gauge) = offline_service();
                let open = |_| {
                    let session = LogSession::default();
                    AgentLogEmitter::with_service(&service, Uuid::new_v4(), None, None, session)
                };
                let handles: Vec<AgentLogEmitter> = (0..50).map(open).collect();
                for handle in &handles {
                    handle.started("thread-count regression");
                    handle.stream_line("one line");
                    handle.close();
                }
                assert!(
                    wait_for_live_agents(gauge, 0),
                    "{} queue(s) still held after every handle closed",
                    gauge.load(std::sync::atomic::Ordering::Relaxed)
                );
                let after = (0..10)
                    .filter_map(|_| {
                        std::thread::sleep(Duration::from_millis(20));
                        crate::health_monitor::thread_count_reading()
                    })
                    .min()
                    .expect("the thread count was readable a moment ago");
                if after <= baseline + 2 {
                    return;
                }
                readings.push((baseline, after));
                // Dropping `service` disconnects its channel and ends its
                // thread, so the next attempt starts from a clean slate.
                drop(handles);
                drop(service);
            }
            panic!(
                "thread count exceeded baseline + 2 on every attempt for 50 handles \
                 (baseline, after): {readings:?} — the emitter is spawning per handle again"
            );
        }
    }

    /// The service keys queues by the entry's own `agent_session_id`, caps
    /// each at `AGENT_LOG_QUEUE_CAP` dropping the OLDEST, and flags an agent
    /// for an immediate flush once its queue reaches a batch.
    #[test]
    fn absorb_queues_per_agent_caps_fifo_and_flags_full() {
        let mk = |agent: Uuid, n: usize| LogEntry {
            level: "info".to_string(),
            event: format!("e{n}"),
            payload: None,
            agent_session_id: Some(agent),
            device_id: None,
            tenant_id: None,
            occurred_at: None,
            session: Arc::default(),
        };
        let (a, b) = (Uuid::new_v4(), Uuid::new_v4());
        let mut queues = AgentQueues::new();
        let (mut full, mut closed) = (Vec::new(), Vec::new());

        for n in 0..AGENT_LOG_QUEUE_CAP + 3 {
            absorb(
                &mut queues,
                EmitMsg::Entry(mk(a, n)),
                &mut full,
                &mut closed,
            );
        }
        absorb(
            &mut queues,
            EmitMsg::Entry(mk(b, 0)),
            &mut full,
            &mut closed,
        );
        absorb(&mut queues, EmitMsg::Close(b), &mut full, &mut closed);

        assert_eq!(
            queues.len(),
            1,
            "the closed agent's queue is detached from the map at absorb time"
        );
        assert_eq!(queues[&a].len(), AGENT_LOG_QUEUE_CAP, "capped");
        assert_eq!(
            queues[&a].front().unwrap().event,
            "e3",
            "oldest dropped first"
        );
        assert_eq!(
            full,
            vec![a],
            "only the agent that reached a batch is flagged, once"
        );
        assert_eq!(closed.len(), 1, "one detached queue");
        assert_eq!(closed[0].0, b);
        assert_eq!(
            closed[0].1.len(),
            1,
            "it carries the entry sent before the close"
        );

        let mut dropped = Vec::new();
        absorb(
            &mut queues,
            EmitMsg::Entry(LogEntry {
                agent_session_id: None,
                ..mk(a, 0)
            }),
            &mut full,
            &mut dropped,
        );
        assert_eq!(queues.len(), 1, "an unstamped entry opens no queue");
    }

    /// The process-wide budget: over `AGENT_LOG_TOTAL_CAP`, the oldest entry
    /// of the LARGEST queue is dropped, and other queues are untouched.
    #[test]
    fn total_cap_drops_oldest_from_the_largest_queue() {
        let mk = |agent: Uuid, n: usize| LogEntry {
            level: "info".to_string(),
            event: format!("e{n}"),
            payload: None,
            agent_session_id: Some(agent),
            device_id: None,
            tenant_id: None,
            occurred_at: None,
            session: Arc::default(),
        };
        let (big, mid, small) = (Uuid::new_v4(), Uuid::new_v4(), Uuid::new_v4());
        let mut queues = AgentQueues::new();
        // big + mid + small = cap + 2, with big the largest by a margin.
        let big_len = AGENT_LOG_TOTAL_CAP / 2 + 2;
        let mid_len = AGENT_LOG_TOTAL_CAP / 4;
        let small_len = AGENT_LOG_TOTAL_CAP - big_len - mid_len + 2;
        queues.insert(big, (0..big_len).map(|n| mk(big, n)).collect());
        queues.insert(mid, (0..mid_len).map(|n| mk(mid, n)).collect());
        queues.insert(small, (0..small_len).map(|n| mk(small, n)).collect());
        assert!(
            big_len > mid_len && big_len > small_len,
            "fixture: big is largest"
        );

        enforce_total_cap(&mut queues);

        let total: usize = queues.values().map(std::collections::VecDeque::len).sum();
        assert_eq!(total, AGENT_LOG_TOTAL_CAP, "trimmed to exactly the budget");
        assert_eq!(
            queues[&big].len(),
            big_len - 2,
            "the largest queue lost the two"
        );
        assert_eq!(
            queues[&big].front().unwrap().event,
            "e2",
            "and it lost them from the FRONT (oldest first)"
        );
        assert_eq!(queues[&mid].len(), mid_len, "other queues untouched");
        assert_eq!(queues[&small].len(), small_len, "other queues untouched");
    }

    /// `requeue_front` restores a failed batch to the front in order and, over
    /// the per-agent cap, drops the OLDEST — the same policy as `absorb`. In
    /// the service the drain and the requeue happen back to back on one thread,
    /// so the trim is unreachable there; this guards the invariant for any
    /// caller that requeues into a queue that grew in between.
    #[test]
    fn requeue_front_restores_order_and_drops_oldest_on_overflow() {
        let mk = |n: usize| LogEntry {
            level: "info".to_string(),
            event: format!("e{n}"),
            payload: None,
            agent_session_id: None,
            device_id: None,
            tenant_id: None,
            occurred_at: None,
            session: Arc::default(),
        };
        // A queue already at the cap, holding e3..; a failed batch e0,e1,e2
        // comes back to the front.
        let mut queue: std::collections::VecDeque<LogEntry> =
            (3..AGENT_LOG_QUEUE_CAP + 3).map(mk).collect();
        requeue_front(&mut queue, vec![mk(0), mk(1), mk(2)]);
        assert_eq!(queue.len(), AGENT_LOG_QUEUE_CAP, "trimmed back to the cap");
        assert_eq!(
            queue.front().unwrap().event,
            "e3",
            "the three OLDEST were dropped"
        );
        assert_eq!(
            queue.back().unwrap().event,
            format!("e{}", AGENT_LOG_QUEUE_CAP + 2),
            "the newest survive"
        );
    }

    /// A coord base that refuses the connection is a TRANSPORT failure: the
    /// batch is requeued intact and the caller is told to stop for the pass.
    /// The port is one a listener was bound to and then dropped, so the
    /// connect is refused immediately — no timeout is paid and no socket is
    /// left open.
    #[test]
    fn flush_batch_reports_transport_failure_and_requeues() {
        // `attach_device_auth_blocking` walks the real credential seam; keep it
        // off the host's secure storage like the other env-touching tests in
        // this module. (The OS keychain is out of reach of any test binary —
        // `auth::deny_os_keychain_for_this_test_process`.)
        let _env = env_lock();
        // Restore on exit (value or absence): a storage dir left pointing at
        // this tempdir would outlive it.
        let _restore = crate::test_env::EnvVarRestore::capture(&["QONTINUI_SECURE_STORAGE_DIR"]);
        let storage = tempfile::tempdir().expect("tempdir");
        std::env::set_var("QONTINUI_SECURE_STORAGE_DIR", storage.path());
        // The port was bound and released a moment ago; a sibling test binding
        // 127.0.0.1:0 could in principle land on it before the connect, which
        // would answer instead of refusing. One in the ephemeral range per
        // concurrent bind — noted, not guarded.
        let port = {
            let l = std::net::TcpListener::bind("127.0.0.1:0").expect("bind an ephemeral port");
            l.local_addr().unwrap().port()
        };
        let base = format!("http://127.0.0.1:{port}");
        let agent = Uuid::new_v4();
        let mut queue: std::collections::VecDeque<LogEntry> = (0..3)
            .map(|n| LogEntry {
                level: "info".to_string(),
                event: format!("e{n}"),
                payload: None,
                agent_session_id: Some(agent),
                device_id: None,
                tenant_id: None,
                occurred_at: None,
                session: Arc::default(),
            })
            .collect();
        let mut client = None;

        assert_eq!(
            flush_batch(&mut client, Some(&base), agent, &mut queue),
            Flush::TransportFailed
        );
        assert_eq!(queue.len(), 3, "requeued intact");
        assert_eq!(queue.front().unwrap().event, "e0", "in original order");
        assert!(
            client.is_some(),
            "the client was built on this (the caller's) thread"
        );

        let mut empty = std::collections::VecDeque::new();
        assert_eq!(
            flush_batch(&mut client, Some(&base), agent, &mut empty),
            Flush::Skipped,
            "nothing to send is Skipped, never a transport verdict"
        );
        assert_eq!(
            flush_batch(&mut client, None, agent, &mut queue),
            Flush::Skipped,
            "no coord base is Skipped"
        );
    }

    #[test]
    fn log_entry_serializes_to_coord_wire_shape() {
        let agent = Uuid::new_v4();
        let device = Uuid::new_v4();
        let tenant = Uuid::new_v4();
        let entry = LogEntry {
            level: "info".to_string(),
            event: "stdout".to_string(),
            payload: Some(json!({ "text": "hello" })),
            agent_session_id: Some(agent),
            device_id: Some(device),
            tenant_id: Some(tenant),
            occurred_at: None,
            session: Arc::default(),
        };
        let v = serde_json::to_value(&entry).unwrap();
        // Required non-empty fields coord validates.
        assert_eq!(v["level"], json!("info"));
        assert_eq!(v["event"], json!("stdout"));
        assert_eq!(v["payload"]["text"], json!("hello"));
        assert_eq!(v["agent_session_id"], json!(agent));
        assert_eq!(v["device_id"], json!(device));
        // Phase 8b item 7 — explicit tenant attribution on the wire.
        assert_eq!(v["tenant_id"], json!(tenant));
        // `occurred_at` omitted (skip_serializing_if None) so coord stamps now().
        assert!(v.get("occurred_at").is_none());
    }

    /// Phase 8b — a None tenant_id is omitted (pre-8b wire shape preserved
    /// for unpaired runners; coord's fallback chain still resolves).
    #[test]
    fn log_entry_omits_none_tenant_id() {
        let entry = LogEntry {
            level: "info".to_string(),
            event: "stdout".to_string(),
            payload: None,
            agent_session_id: None,
            device_id: None,
            tenant_id: None,
            occurred_at: None,
            session: Arc::default(),
        };
        let v = serde_json::to_value(&entry).unwrap();
        assert!(v.get("tenant_id").is_none());
    }

    #[test]
    fn requeue_front_preserves_order_and_honors_cap() {
        let mk = |n: usize| LogEntry {
            level: "info".to_string(),
            event: format!("e{n}"),
            payload: None,
            agent_session_id: None,
            device_id: None,
            tenant_id: None,
            occurred_at: None,
            session: Arc::default(),
        };
        let mut q: std::collections::VecDeque<LogEntry> = std::collections::VecDeque::new();
        q.push_back(mk(100)); // an existing tail entry
                              // Requeue a failed batch [1,2,3] — must land at the FRONT in order.
        requeue_front(&mut q, vec![mk(1), mk(2), mk(3)]);
        let events: Vec<String> = q.iter().map(|e| e.event.clone()).collect();
        assert_eq!(events, vec!["e1", "e2", "e3", "e100"]);
    }

    #[test]
    fn disabled_gate_registers_nothing() {
        let _env = env_lock();
        std::env::set_var("QONTINUI_SESSION_AUTOMATION_REGISTER", "0");
        let (reg, _dir) = registrar();
        let trid = Uuid::new_v4().to_string();

        assert!(reg.register_session(&trid, "purpose", None).is_none());
        assert!(reg.inner.outbox.pending().unwrap().is_empty());
        assert!(reg.session_id_for(&trid).is_none());

        std::env::remove_var("QONTINUI_SESSION_AUTOMATION_REGISTER");
    }

    // ------------------------------------------------------------------
    // Plan `2026-11-12-transcript-autobind-adopts-a-previous-boot-row-that-
    // a-live-pane-has-replaced` D5 (Phase 3): a move re-offers a finish
    // another row ACKed, on #2704's record.
    // ------------------------------------------------------------------

    use super::finish_reoffer::{race_after_decision, ReofferOutcome};

    /// A registrar and store wired as main.rs wires them (the store's finish
    /// observer forwards to the registrar), with mutable live pane rows
    /// (row → the pane's bind instant, unix ms) and pinned panes.
    struct ReofferRig {
        reg: Arc<AiCoordRegistrar>,
        store: Arc<crate::session::session_lifecycle_store::SessionLifecycleStore>,
        live: Arc<Mutex<HashMap<Uuid, i64>>>,
        panes: Panes,
        dirs: (tempfile::TempDir, tempfile::TempDir),
    }

    fn reoffer_rig() -> ReofferRig {
        let (reg, dir) = registrar();
        let reg = Arc::new(reg);
        let (store, sdir) = attach_store(&reg);
        let weak = Arc::downgrade(&reg);
        store.attach_finish_observer(move |rec| match weak.upgrade() {
            Some(r) => r.forward_finish_change(rec),
            None => FinishSync::LocalOnly(LocalOnlyReason::NoForwarder),
        });
        let live: Arc<Mutex<HashMap<Uuid, i64>>> = Default::default();
        let l = live.clone();
        reg.attach_pane_row_tenant(move |row| {
            l.lock().unwrap().get(&row).map(|at| PaneRowFacts {
                tenant: NewSessionTenant::Undetermined,
                bound_at_ms: Some(*at),
                bind_seq: Some(1),
            })
        });
        let panes = attach_panes(&reg);
        ReofferRig {
            reg,
            store,
            live,
            panes,
            dirs: (dir, sdir),
        }
    }

    impl ReofferRig {
        /// The drain delivered every pending row, and `row` was OBSERVED
        /// reading `finished` for `x`'s mark at `at` (#2704's ACK stamp).
        fn ack(&self, x: &str, at: i64, row: Uuid) {
            let keys: Vec<(Uuid, i64)> = self
                .reg
                .inner
                .outbox
                .pending()
                .unwrap()
                .into_iter()
                .map(|r| (r.session_id, r.seq))
                .collect();
            self.reg.inner.outbox.ack(&keys).unwrap();
            self.store.mark_finish_synced_on(x, Some(at), Some(row));
        }

        /// `x` adopts the stale row R′ through auto-bind, is marked finished
        /// there, and R′ ACKs it. Returns `(R′, finished_at)`.
        fn finished_on_stale(&self, x: &str) -> (Uuid, i64) {
            open_on(&self.store, x, "term-pane", None);
            let stale = Uuid::new_v4();
            self.reg
                .bind_transcript_session(x, Some(stale), None, ResumeParams::default())
                .unwrap();
            let out = self.store.set_finished(x, true, None).unwrap();
            assert_eq!(
                out.coord,
                FinishSync::Queued {
                    coord_session_id: stale
                }
            );
            let at = out.record.finished_at.unwrap();
            self.ack(x, at, stale);
            let rec = self.store.get(x).unwrap();
            assert!(rec.finish_synced);
            assert_eq!(rec.finish_coord_session_id, Some(stale));
            (stale, at)
        }

        /// A live pane pinned to `x`, bound to `row` at `bound_at_ms`.
        fn show_pane(&self, x: &str, row: Uuid, bound_at_ms: i64) {
            self.live.lock().unwrap().insert(row, bound_at_ms);
            self.panes
                .lock()
                .unwrap()
                .push((x.to_string(), Some((row, 1))));
        }

        /// The mark's `(finish_synced, finish_coord_session_id)`.
        fn mark(&self, x: &str) -> (bool, Option<Uuid>) {
            let rec = self.store.get(x).unwrap();
            (rec.finish_synced, rec.finish_coord_session_id)
        }
    }

    /// D5 through the seam: X's finish was ACKed by the stale row R′ its
    /// auto-bind adopted; the seam then repoints X onto its pane row R. One
    /// `Finished` is queued to R, and the mark reads unsynced — naming R as
    /// the row it was sent to — until R's own observed ACK stamps it.
    #[test]
    fn a_finish_acked_by_a_stale_row_is_re_offered_to_the_pane_row_on_repoint() {
        let _env = env_lock();
        std::env::remove_var("QONTINUI_SESSION_AUTOMATION_REGISTER");
        let rig = reoffer_rig();
        let x = "reoffer-seam-x";
        let (stale, at) = rig.finished_on_stale(x);
        let r = Uuid::new_v4();
        rig.show_pane(x, r, 1_000);

        let before = registrar_finish_reoffers();
        assert_eq!(
            rig.reg.note_pane_row(r, x, RekeySource::Rung2),
            MoveOutcome::Moved { from: stale }
        );
        assert_eq!(finished_rows(&rig.reg), vec![(r, x.to_string())]);
        assert!(registrar_finish_reoffers() > before, "counted");
        assert_eq!(rig.mark(x), (false, Some(r)), "unsynced until R ACKs");

        // The next tick finds the mark already sent to R: nothing more.
        assert_eq!(
            rig.reg.note_pane_row(r, x, RekeySource::Rung2),
            MoveOutcome::Unchanged
        );
        assert_eq!(finished_rows(&rig.reg).len(), 1);

        rig.ack(x, at, r);
        assert_eq!(rig.mark(x), (true, Some(r)));
    }

    /// D5 review (MAJOR 1): the bind trigger on the REAL timestamp path. A
    /// pane pinned to X is bound to R after R′ ACKed X's finish, through
    /// `TerminalManager::bind_coord_session` wired as main.rs wires it. The
    /// bind stamps the pane's bind instant at the bind itself, so X's
    /// ownership of R begins after the finish: the bind moves the entry, but
    /// neither it nor any later seam tick re-offers the finish (the bind
    /// trigger is not a re-offer caller for exactly this reason).
    #[test]
    fn a_pane_bound_after_the_finish_never_has_it_re_offered() {
        let _env = env_lock();
        std::env::remove_var("QONTINUI_SESSION_AUTOMATION_REGISTER");
        let (reg, _dir) = registrar();
        let reg = Arc::new(reg);
        let (store, _sdir) = attach_store(&reg);
        {
            let weak = Arc::downgrade(&reg);
            store.attach_finish_observer(move |rec| match weak.upgrade() {
                Some(r) => r.forward_finish_change(rec),
                None => FinishSync::LocalOnly(LocalOnlyReason::NoForwarder),
            });
        }
        let tm = Arc::new(crate::terminal::manager::TerminalManager::new());
        {
            let tm = Arc::downgrade(&tm);
            reg.attach_terminal_coord_lookup(move |csid| {
                tm.upgrade()?.coord_session_id_for_pinned(csid)
            });
        }
        {
            let tm = Arc::downgrade(&tm);
            reg.attach_pane_row_tenant(move |row| {
                let Some(binding) = tm.upgrade().and_then(|t| t.coord_row_bound_at(row)) else {
                    return PaneRowLookup::Unknown;
                };
                let Some((bound_at_ms, bind_seq)) = binding else {
                    return PaneRowLookup::Gone;
                };
                PaneRowLookup::Live(PaneRowFacts {
                    tenant: NewSessionTenant::Undetermined,
                    bound_at_ms: Some(bound_at_ms),
                    bind_seq: Some(bind_seq),
                })
            });
        }
        {
            let weak = Arc::downgrade(&reg);
            tm.attach_coord_bind_observer(move |pinned, terminal_id, coord_id| {
                if let Some(r) = weak.upgrade() {
                    r.on_terminal_coord_bind(pinned, terminal_id, coord_id);
                }
            });
        }
        // `make_test_session`'s spawn-time pin.
        let x = "test-pinned-session";
        open_on(&store, x, "term-x", None);
        let stale = Uuid::new_v4();
        reg.bind_transcript_session(x, Some(stale), None, ResumeParams::default())
            .unwrap();
        let at = store
            .set_finished(x, true, None)
            .unwrap()
            .record
            .finished_at
            .unwrap();
        let keys: Vec<(Uuid, i64)> = reg
            .inner
            .outbox
            .pending()
            .unwrap()
            .into_iter()
            .map(|r| (r.session_id, r.seq))
            .collect();
        reg.inner.outbox.ack(&keys).unwrap();
        store.mark_finish_synced_on(x, Some(at), Some(stale));

        let session = Arc::new(crate::terminal::session::tests::make_test_session(
            Arc::new(Mutex::new(Vec::new())),
        ));
        tm.insert_for_test("term-x", session.clone());
        let r = Uuid::new_v4();
        tm.bind_coord_session(&session, r);
        assert_eq!(reg.session_id_for(x), Some(r), "the bind moved the entry");
        let owned = reg
            .live_terminal_row(x)
            .and_then(|l| l.owned_since_ms)
            .expect("the pin seed carries the real bind instant");
        assert!(owned >= at, "stamped at the bind: {owned} < {at}");

        for source in [RekeySource::Rung2, RekeySource::Hook] {
            assert_eq!(reg.note_pane_row(r, x, source), MoveOutcome::Unchanged);
        }
        assert_eq!(
            reg.reoffer_finish_to(x, r),
            ReofferOutcome::OwnedAfterFinish
        );
        assert!(finished_rows(&reg).is_empty());
        let rec = store.get(x).unwrap();
        assert!(rec.finish_synced, "the mark keeps R′'s ACK");
        assert_eq!(rec.finish_coord_session_id, Some(stale));
    }

    /// D5 review (MAJOR 2): a hook-grade source first confirms X on the row of
    /// the pane PINNED to X only after X's finish. The pane has run X since
    /// it was bound (no other id was ever seen there), so ownership dates
    /// from the bind and the finish R′ ACKed is re-offered to R.
    #[test]
    fn a_hook_confirming_x_on_its_own_pinned_row_after_the_finish_still_re_offers() {
        let _env = env_lock();
        std::env::remove_var("QONTINUI_SESSION_AUTOMATION_REGISTER");
        let rig = reoffer_rig();
        let x = "reoffer-hook-x";
        let (stale, at) = rig.finished_on_stale(x);
        let r = Uuid::new_v4();
        rig.show_pane(x, r, 1_000);

        assert_eq!(
            rig.reg.note_pane_row(r, x, RekeySource::Hook),
            MoveOutcome::Moved { from: stale }
        );
        assert_eq!(finished_rows(&rig.reg), vec![(r, x.to_string())]);
        assert_eq!(rig.mark(x), (false, Some(r)));
        rig.ack(x, at, r);
        assert_eq!(rig.mark(x), (true, Some(r)));
    }

    /// Round-2 review: X is pinned and bound before its finish, R′ ACKs it;
    /// an in-pane `/clear` successor P is seen on R through rung 2 ONLY;
    /// then `/resume X` and the hook confirms X. X runs again, so the finish
    /// R′ ACKed must not be re-offered to R — the row's history carries P
    /// although P never advanced the owner.
    #[test]
    fn a_clear_successor_seen_only_through_rung2_keeps_a_resumed_finish_off_the_pane_row() {
        let _env = env_lock();
        std::env::remove_var("QONTINUI_SESSION_AUTOMATION_REGISTER");
        let rig = reoffer_rig();
        let x = "reoffer-clear-resume-x";
        let (stale, _) = rig.finished_on_stale(x);
        let r = Uuid::new_v4();
        rig.show_pane(x, r, 1_000);

        let p = "clear-successor-p";
        rig.reg.note_pane_row(r, p, RekeySource::Rung2);
        assert_eq!(
            rig.reg.inner.pane_rows.owner_of(r),
            None,
            "rung 2 never advances the owner"
        );
        assert_eq!(
            rig.reg.note_pane_row(r, x, RekeySource::Hook),
            MoveOutcome::Moved { from: stale }
        );
        assert!(
            finished_rows(&rig.reg).is_empty(),
            "no finish onto a resumed session"
        );
        assert_eq!(rig.mark(x), (true, Some(stale)));
        assert_eq!(
            rig.reg.reoffer_finish_to(x, r),
            ReofferOutcome::OwnedAfterFinish
        );
    }

    /// One re-address target, two triggers (D5 beside the finish heal's
    /// re-address, plan `2026-11-07-...` Phase 4): a mark the heal
    /// re-addressed to the row coord OBSERVED as live is never re-offered to
    /// the pane row — not while the heal's re-send is in flight, and not after
    /// that row confirms — so the two cannot ping-pong. The registrar's
    /// unsynced routing keeps sending it to the heal's row.
    #[test]
    fn a_heal_readdressed_finish_is_never_re_offered_to_the_pane_row() {
        let _env = env_lock();
        std::env::remove_var("QONTINUI_SESSION_AUTOMATION_REGISTER");
        let rig = reoffer_rig();
        let x = "reoffer-heal-x";
        let (stale, at) = rig.finished_on_stale(x);
        // The heal re-addresses the synced mark to C, coord's live row.
        let c = Uuid::new_v4();
        assert!(rig
            .store
            .note_finish_readdressed(x, at, c, true, Some(stale)));
        let r = Uuid::new_v4();
        rig.show_pane(x, r, 1_000);

        assert_eq!(
            rig.reg.note_pane_row(r, x, RekeySource::Rung2),
            MoveOutcome::Moved { from: stale }
        );
        assert!(
            finished_rows(&rig.reg).is_empty(),
            "nothing re-offered to R"
        );
        assert_eq!(rig.mark(x), (false, Some(c)));
        assert_eq!(
            rig.reg.reoffer_finish_to(x, r),
            ReofferOutcome::HealReaddressed
        );

        // The retry door (a reason-less re-finish of the unsynced mark) sends
        // to the heal's row, although the registrar's entry is on R.
        assert_eq!(
            rig.store.set_finished(x, true, None).unwrap().coord,
            FinishSync::Queued {
                coord_session_id: c
            }
        );
        assert_eq!(finished_rows(&rig.reg), vec![(c, x.to_string())]);

        // C confirms. Later ticks still leave the heal's row alone.
        rig.ack(x, at, c);
        assert_eq!(rig.mark(x), (true, Some(c)));
        for _ in 0..2 {
            assert_eq!(
                rig.reg.note_pane_row(r, x, RekeySource::Rung2),
                MoveOutcome::Unchanged
            );
        }
        assert!(finished_rows(&rig.reg).is_empty());
        assert_eq!(rig.mark(x), (true, Some(c)));
    }

    /// A heal re-address that lands between the re-offer's decision and its
    /// door wins: the door re-reads the flag under `finish_forward`.
    #[test]
    fn a_heal_readdress_racing_the_re_offer_wins() {
        let _env = env_lock();
        std::env::remove_var("QONTINUI_SESSION_AUTOMATION_REGISTER");
        let rig = reoffer_rig();
        let x = "reoffer-heal-race-x";
        let (stale, at) = rig.finished_on_stale(x);
        let r = Uuid::new_v4();
        rig.show_pane(x, r, 1_000);
        let c = Uuid::new_v4();
        let store = rig.store.clone();
        race_after_decision(move || {
            assert!(store.note_finish_readdressed(x, at, c, true, Some(stale)));
        });

        assert_eq!(
            rig.reg.reoffer_finish_to(x, r),
            ReofferOutcome::HealReaddressed
        );
        assert!(finished_rows(&rig.reg).is_empty());
        assert_eq!(rig.mark(x), (false, Some(c)));
    }

    /// Round-3 review: the boot sweep's UNSYNCED path. The heal reads the mark
    /// (its own row the stale R′, a drop left it unsynced) and decides to
    /// re-address it to H, the row coord names; before its re-address lands,
    /// the pane-row re-offer queues the finish to R. The heal's compare-and-
    /// set on the row it read refuses (`MarkChanged`): nothing is sent to H,
    /// the mark keeps R, and no `Finished` is left pending to two rows.
    #[test]
    fn a_heal_re_address_over_a_mark_the_re_offer_moved_is_refused() {
        use crate::session::finish_heal::{apply_heal_observed, HealOutcome, Observations};
        let _env = env_lock();
        std::env::remove_var("QONTINUI_SESSION_AUTOMATION_REGISTER");
        let rig = reoffer_rig();
        let x = "reoffer-heal-interleave-x";
        open_on(&rig.store, x, "term-pane", None);
        let stale = Uuid::new_v4();
        rig.reg
            .bind_transcript_session(x, Some(stale), None, ResumeParams::default())
            .unwrap();
        let at = rig
            .store
            .set_finished(x, true, None)
            .unwrap()
            .record
            .finished_at
            .unwrap();
        // The drain delivered it, coord's row never read `finished`: the
        // unconfirmed drop records R′ as the sent row and leaves it unsynced.
        let keys: Vec<(Uuid, i64)> = rig
            .reg
            .inner
            .outbox
            .pending()
            .unwrap()
            .into_iter()
            .map(|o| (o.session_id, o.seq))
            .collect();
        rig.reg.inner.outbox.ack(&keys).unwrap();
        rig.store.note_finish_sent_row(x, Some(at), stale);
        assert_eq!(rig.mark(x), (false, Some(stale)));

        // 1. The boot sweep reads the mark.
        let snapshot = rig.store.get(x).unwrap();

        // 2. The pane-row re-offer moves it onto R and queues the finish.
        let r = Uuid::new_v4();
        rig.show_pane(x, r, 1_000);
        assert_eq!(
            rig.reg.note_pane_row(r, x, RekeySource::Rung2),
            MoveOutcome::Moved { from: stale }
        );
        assert_eq!(finished_rows(&rig.reg), vec![(r, x.to_string())]);
        assert_eq!(rig.mark(x), (false, Some(r)));

        // 3. The heal, over its earlier snapshot, finds coord naming H —
        // active, NULL, registered before the finish — and re-addresses.
        let h = Uuid::new_v4();
        let before = chrono::DateTime::<chrono::Utc>::from_timestamp_millis(at - 60_000)
            .unwrap()
            .to_rfc3339();
        let fetch = crate::mcp::session_work_status::fetch_from_body_for_test(
            json!({
                "statuses": {x: {"session_status": null, "since": null,
                                 "coord_session_id": h.to_string(), "state": "active",
                                 "started_at": before}},
                "unknown": [], "invalid": [], "input_truncated": false,
                "sessionBridgeColumnPresent": true
            }),
            1,
        );
        let ids = vec![x.to_string()];
        let port: &dyn crate::session::finish_heal::HealPort = rig.reg.as_ref();
        let out = apply_heal_observed(
            &rig.store,
            Some(port),
            std::slice::from_ref(&snapshot),
            &Observations::from_fetch(&ids, &fetch),
            at + 1_000,
            true,
        );
        assert_eq!(out, vec![(x.to_string(), HealOutcome::MarkChanged)]);

        // 4. Nothing went to H; the mark keeps R, and is not flagged.
        assert_eq!(finished_rows(&rig.reg), vec![(r, x.to_string())]);
        assert_eq!(rig.mark(x), (false, Some(r)));
        assert!(!rig.store.get(x).unwrap().finish_coord_readdressed);
        // A heal that read the CURRENT target would still be allowed.
        assert!(rig.store.note_finish_readdressed(x, at, h, false, Some(r)));
    }

    /// The other direction: after a re-offer moved the mark onto R, the
    /// registrar's unsynced routing (the retry door) sends to R through the
    /// in-process resolution — the re-offer sets no override flag — and a
    /// later heal re-address to coord's row replaces it, after which the
    /// re-offer stands aside.
    #[test]
    fn a_re_offered_finish_routes_to_the_pane_row_until_the_heal_names_another() {
        let _env = env_lock();
        std::env::remove_var("QONTINUI_SESSION_AUTOMATION_REGISTER");
        let rig = reoffer_rig();
        let x = "reoffer-then-heal-x";
        let (stale, at) = rig.finished_on_stale(x);
        let r = Uuid::new_v4();
        rig.show_pane(x, r, 1_000);
        assert_eq!(
            rig.reg.note_pane_row(r, x, RekeySource::Rung2),
            MoveOutcome::Moved { from: stale }
        );
        assert!(!rig.store.get(x).unwrap().finish_coord_readdressed);
        assert_eq!(
            rig.store.set_finished(x, true, None).unwrap().coord,
            FinishSync::Queued {
                coord_session_id: r
            }
        );

        // The heal later finds coord naming C as the live row.
        let c = Uuid::new_v4();
        assert!(rig.store.note_finish_readdressed(x, at, c, false, Some(r)));
        assert_eq!(
            rig.reg.note_pane_row(r, x, RekeySource::Rung2),
            MoveOutcome::Unchanged
        );
        assert_eq!(rig.mark(x), (false, Some(c)), "the heal's row stands");
        assert!(finished_rows(&rig.reg).iter().all(|(row, _)| *row == r));
    }

    /// D5 through the finish-time repair: the operator re-states X's finish
    /// (a restamp) after R′ ACKed it. The repair moves X onto R inside the
    /// finish observer, the forward itself is the one `Finished` to R, and
    /// R is recorded as the row it was sent to — so the next seam tick
    /// queues nothing more.
    #[test]
    fn a_finish_acked_by_a_stale_row_reaches_the_pane_row_through_the_finish_time_repair() {
        let _env = env_lock();
        std::env::remove_var("QONTINUI_SESSION_AUTOMATION_REGISTER");
        let rig = reoffer_rig();
        let x = "reoffer-repair-x";
        let (_stale, at) = rig.finished_on_stale(x);
        let r = Uuid::new_v4();
        rig.show_pane(x, r, 1_000);

        let before = registrar_terminal_row_disagreements();
        let out = rig
            .store
            .set_finished(x, true, Some("restated".into()))
            .unwrap();
        assert_eq!(
            out.coord,
            FinishSync::Queued {
                coord_session_id: r
            }
        );
        assert!(registrar_terminal_row_disagreements() > before, "repaired");
        let at2 = out.record.finished_at.unwrap();
        assert_ne!(at2, at, "a restamp");
        assert_eq!(finished_rows(&rig.reg), vec![(r, x.to_string())]);
        assert_eq!(rig.mark(x), (false, Some(r)));

        assert_eq!(
            rig.reg.note_pane_row(r, x, RekeySource::Rung2),
            MoveOutcome::Unchanged
        );
        assert_eq!(finished_rows(&rig.reg).len(), 1, "no second Finished");

        rig.ack(x, at2, r);
        assert_eq!(rig.mark(x), (true, Some(r)));
    }

    /// D5 through the live-pane adoption: after a restart the registrar knows
    /// nothing of X, while its durable mark reads synced by R′. Auto-bind
    /// adopts the pane row R and re-offers the finish there.
    #[test]
    fn a_finish_acked_by_a_stale_row_is_re_offered_on_a_live_pane_adoption() {
        let _env = env_lock();
        std::env::remove_var("QONTINUI_SESSION_AUTOMATION_REGISTER");
        let rig = reoffer_rig();
        let x = "reoffer-adopt-x";
        open_on(&rig.store, x, "term-pane", None);
        let out = rig.store.set_finished(x, true, None).unwrap();
        let at = out.record.finished_at.unwrap();
        let stale = Uuid::new_v4();
        rig.store.mark_finish_synced_on(x, Some(at), Some(stale));
        let r = Uuid::new_v4();
        rig.show_pane(x, r, 1_000);

        assert_eq!(
            rig.reg.bind_transcript_session_on_live_pane(
                x,
                r,
                NewSessionTenant::Undetermined,
                ResumeParams::default()
            ),
            Ok(r)
        );
        assert_eq!(finished_rows(&rig.reg), vec![(r, x.to_string())]);
        assert_eq!(rig.mark(x), (false, Some(r)));
    }

    /// A stale row's ACK that drains AFTER the move: the move's own re-offer
    /// finds the finish still in flight and does nothing; the next
    /// `AlreadyCurrent` tick re-offers it, exactly once over two ticks.
    #[test]
    fn a_stale_rows_ack_draining_after_the_move_is_re_offered_once() {
        let _env = env_lock();
        std::env::remove_var("QONTINUI_SESSION_AUTOMATION_REGISTER");
        let rig = reoffer_rig();
        let x = "reoffer-late-ack-x";
        open_on(&rig.store, x, "term-pane", None);
        let stale = Uuid::new_v4();
        rig.reg
            .bind_transcript_session(x, Some(stale), None, ResumeParams::default())
            .unwrap();
        let at = rig
            .store
            .set_finished(x, true, None)
            .unwrap()
            .record
            .finished_at
            .unwrap();
        let r = Uuid::new_v4();
        rig.show_pane(x, r, 1_000);

        assert_eq!(
            rig.reg.note_pane_row(r, x, RekeySource::Rung2),
            MoveOutcome::Moved { from: stale }
        );
        assert_eq!(rig.mark(x), (false, None), "still in flight to R′");
        assert_eq!(
            finished_rows(&rig.reg),
            vec![(stale, x.to_string())],
            "nothing re-offered while in flight"
        );

        rig.ack(x, at, stale);
        for _ in 0..2 {
            assert_eq!(
                rig.reg.note_pane_row(r, x, RekeySource::Rung2),
                MoveOutcome::Unchanged
            );
        }
        assert_eq!(finished_rows(&rig.reg), vec![(r, x.to_string())]);
        assert_eq!(rig.mark(x), (false, Some(r)));
    }

    /// The revival guard: a mark whose `finished_at` precedes X's ownership
    /// of R is not re-offered — neither for an in-pane `/resume` (a
    /// running-id source advances R's owner to X only now) nor for a pane
    /// bound to R after the finish. The mark keeps its ACK.
    #[test]
    fn a_finish_that_precedes_the_ownership_of_the_pane_row_is_not_re_offered() {
        let _env = env_lock();
        std::env::remove_var("QONTINUI_SESSION_AUTOMATION_REGISTER");
        let rig = reoffer_rig();

        // In-pane resume: R's pane runs another pin; the hook-grade source
        // names X there only after X's finish.
        let x1 = "revived-in-pane";
        let (stale1, _) = rig.finished_on_stale(x1);
        let r1 = Uuid::new_v4();
        rig.show_pane("the-panes-own-pin", r1, 1_000);
        assert_eq!(
            rig.reg.note_pane_row(r1, x1, RekeySource::ProviderRegistry),
            MoveOutcome::Moved { from: stale1 }
        );
        assert!(finished_rows(&rig.reg).is_empty());
        assert_eq!(rig.mark(x1), (true, Some(stale1)));

        // Resumed into a new pane, bound after the finish.
        let x2 = "revived-into-a-new-pane";
        let (stale2, at2) = rig.finished_on_stale(x2);
        let r2 = Uuid::new_v4();
        rig.show_pane(x2, r2, at2 + 60_000);
        rig.reg.on_terminal_coord_bind(x2, "term-new", r2);
        assert_eq!(rig.reg.session_id_for(x2), Some(r2));
        assert!(finished_rows(&rig.reg).is_empty());
        assert_eq!(rig.mark(x2), (true, Some(stale2)));

        // An ownership instant the owner rule cannot state is never read as
        // "before the finish".
        assert_eq!(
            rig.reg.reoffer_finish_to(x2, Uuid::new_v4()),
            super::finish_reoffer::ReofferOutcome::OwnershipUnknown
        );
    }

    /// An unmark racing the re-offer — landing after its decision, before its
    /// door — leaves no `Finished` queued: the door re-reads the mark under
    /// `finish_forward`. Only the unmark's own `working` is queued, and a
    /// later tick queues nothing. An unmark-and-re-mark in the same window
    /// leaves only the new mark's own forward.
    #[test]
    fn an_unmark_racing_the_re_offer_leaves_nothing_queued() {
        let _env = env_lock();
        std::env::remove_var("QONTINUI_SESSION_AUTOMATION_REGISTER");
        let rig = reoffer_rig();
        let x = "reoffer-race-x";
        let (stale, _) = rig.finished_on_stale(x);
        let r = Uuid::new_v4();
        rig.show_pane(x, r, 1_000);
        let store = rig.store.clone();
        race_after_decision(move || {
            store.set_finished(x, false, None).unwrap();
        });

        assert_eq!(
            rig.reg.note_pane_row(r, x, RekeySource::Rung2),
            MoveOutcome::Moved { from: stale }
        );
        assert!(finished_rows(&rig.reg).is_empty());
        let working = rows_of_kind(&rig.reg, SessionEventKind::Progress);
        assert_eq!(working.len(), 1, "{working:?}");
        assert_eq!(working[0].session_id, r);
        assert_eq!(working[0].payload["session_status"], json!("working"));
        assert_eq!(rig.store.get(x).unwrap().finished_at, None);
        assert_eq!(rig.mark(x), (false, None));
        assert_eq!(
            rig.reg.note_pane_row(r, x, RekeySource::Rung2),
            MoveOutcome::Unchanged
        );
        assert!(finished_rows(&rig.reg).is_empty());

        // Unmark and re-mark between the decision and the door.
        let rig = reoffer_rig();
        let y = "reoffer-race-y";
        let (stale, at) = rig.finished_on_stale(y);
        let r = Uuid::new_v4();
        rig.show_pane(y, r, 1_000);
        // Belt and braces: the store already stamps a re-mark after an unmark
        // past the cleared stamp (`restamp_at`). Waiting for the wall clock to
        // pass `at` as well keeps this test about the re-offer race rather
        // than about the store's stamping, which its own tests cover.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while chrono::Utc::now().timestamp_millis() <= at {
            assert!(
                std::time::Instant::now() < deadline,
                "wall clock did not pass the first mark's finished_at ({at}) within 5s"
            );
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
        let store = rig.store.clone();
        race_after_decision(move || {
            store.set_finished(y, false, None).unwrap();
            store.set_finished(y, true, None).unwrap();
        });
        assert_eq!(
            rig.reg.note_pane_row(r, y, RekeySource::Rung2),
            MoveOutcome::Moved { from: stale }
        );
        let rows = rig.reg.inner.outbox.pending().unwrap();
        let finishes: Vec<_> = rows
            .iter()
            .filter(|o| o.event_kind == SessionEventKind::Finished.as_str())
            .collect();
        assert_eq!(finishes.len(), 1, "only the new mark's own: {rows:?}");
        assert_eq!(finishes[0].session_id, r);
        assert_ne!(finishes[0].payload["finished_at"], json!(at));
    }

    /// The re-offer's dedupe: a `Finished` for this very mark already pending
    /// to the pane row is not queued again; the stamp is withdrawn and R is
    /// recorded, so R's ACK of the pending row stamps it.
    #[test]
    fn a_finish_already_pending_to_the_pane_row_is_not_queued_twice() {
        let _env = env_lock();
        std::env::remove_var("QONTINUI_SESSION_AUTOMATION_REGISTER");
        let rig = reoffer_rig();
        let x = "reoffer-pending-x";
        let (_stale, at) = rig.finished_on_stale(x);
        let r = Uuid::new_v4();
        rig.show_pane(x, r, 1_000);
        rig.reg.enqueue_finished(x, r, Some(at), None);

        assert_eq!(
            rig.reg.reoffer_finish_to(x, r),
            ReofferOutcome::AlreadyQueued
        );
        assert_eq!(finished_rows(&rig.reg), vec![(r, x.to_string())]);
        assert_eq!(rig.mark(x), (false, Some(r)));
        rig.ack(x, at, r);
        assert_eq!(rig.mark(x), (true, Some(r)));
    }

    /// A failed outbox write: the stamp is withdrawn but R is NOT recorded,
    /// so the next attempt re-offers once the outbox writes again.
    #[test]
    fn a_failed_outbox_write_leaves_the_re_offer_for_the_next_tick() {
        let _env = env_lock();
        std::env::remove_var("QONTINUI_SESSION_AUTOMATION_REGISTER");
        let rig = reoffer_rig();
        let x = "reoffer-outbox-x";
        let (stale, _) = rig.finished_on_stale(x);
        let r = Uuid::new_v4();
        rig.show_pane(x, r, 1_000);
        // A directory where the outbox file belongs: every append fails.
        let path = rig.dirs.0.path().join("outbox.jsonl");
        let _ = std::fs::remove_file(&path);
        std::fs::create_dir(&path).unwrap();

        assert_eq!(rig.reg.reoffer_finish_to(x, r), ReofferOutcome::NotQueued);
        assert_eq!(
            rig.mark(x),
            (false, Some(stale)),
            "the stamp is withdrawn, the row not recorded"
        );

        std::fs::remove_dir(&path).unwrap();
        assert_eq!(
            rig.reg.reoffer_finish_to(x, r),
            ReofferOutcome::Reoffered { from: stale }
        );
        assert_eq!(finished_rows(&rig.reg), vec![(r, x.to_string())]);
        assert_eq!(rig.mark(x), (false, Some(r)));
    }

    /// Two re-offers of one mark that both pass their decision at once queue
    /// exactly one `Finished`: the door is one `finish_forward` section, and
    /// the loser re-reads the mark naming R.
    #[test]
    fn two_concurrent_re_offers_of_one_mark_queue_one_finish() {
        let _env = env_lock();
        std::env::remove_var("QONTINUI_SESSION_AUTOMATION_REGISTER");
        let rig = reoffer_rig();
        let x = "reoffer-concurrent-x";
        let (stale, _) = rig.finished_on_stale(x);
        let r = Uuid::new_v4();
        rig.show_pane(x, r, 1_000);
        let barrier = Arc::new(std::sync::Barrier::new(2));

        let outcomes: Vec<ReofferOutcome> = std::thread::scope(|s| {
            let handles: Vec<_> = (0..2)
                .map(|_| {
                    let b = barrier.clone();
                    let reg = &rig.reg;
                    s.spawn(move || {
                        // Both threads hold their decision until both have one.
                        race_after_decision(move || {
                            b.wait();
                        });
                        reg.reoffer_finish_to(x, r)
                    })
                })
                .collect();
            handles.into_iter().map(|h| h.join().unwrap()).collect()
        });
        assert!(
            outcomes.contains(&ReofferOutcome::Reoffered { from: stale })
                && outcomes.contains(&ReofferOutcome::AlreadyOnRow),
            "{outcomes:?}"
        );
        assert_eq!(finished_rows(&rig.reg), vec![(r, x.to_string())]);
        assert_eq!(rig.mark(x), (false, Some(r)));
    }
}
