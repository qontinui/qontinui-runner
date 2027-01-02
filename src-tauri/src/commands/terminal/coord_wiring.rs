//! The post-create coord wiring every terminal create door shares.
//!
//! Plan `2026-11-05-remote-session-end-reaches-the-target-but-cannot-end-a-real-session`,
//! Phase 4. A pane is only addressable by coord — and so only ENDable from
//! another device — once its `terminal_shell` row exists and its coord session
//! id is bound onto the [`crate::terminal::session::TerminalSession`]
//! (`GET /terminals/{id}/coord-session` reads exactly that binding; a remote
//! end's attach-grant mint is keyed by it). That wiring used to live inline in
//! the `terminal_create` Tauri command, and the two HTTP create doors — the
//! invoke proxy's `terminal_create` arm (`mcp/tauri_proxy.rs`) and
//! `POST /terminals` (`mcp/terminals.rs`) — called `TerminalManager::create`
//! and returned, so every pane they made had no coord row and a remote end
//! of it answered `not_found`. There was never a gate behind that: it was a
//! copy that stopped short. Every create door now calls
//! [`finish_terminal_create`] (or, for the backend gate-continuation spawn,
//! its binding half [`bind_registered_coord_session`]), so they cannot drift apart again.
//!
//! # What is shared, and what stays per door
//!
//! [`wire_coord_session_decided`] — the part that needs no webview and no
//! `AppHandle`, which is why it takes the managers directly and is unit
//! testable: the pane-store resume or the fresh `register_external*`, the
//! pane-store put, [`TerminalManager::bind_coord_session`], the on-exit coord
//! close hook, and the output pipe — under the door's tenant decision, piping
//! an output receiver the caller subscribed earlier. [`wire_coord_session`] is
//! the same step undecided, subscribing at the bind.
//!
//! [`finish_terminal_create`] — the above, plus parking the isolated edit
//! context, subscribing the pane's output, the tenant decision
//! ([`decide_terminal_tenant`], which waits up to [`TERMINAL_TENANT_BUDGET`]
//! on the create's critical path), the repo-detection emit and the git
//! credential helper. Repo
//! detection is the only step that needs an `AppHandle` (it emits an event to
//! the webview); every HTTP door holds one (`ApiState.app_handle`), so all of
//! them get it. With no handle (a unit test) it is skipped. Nothing here needs
//! a webview WINDOW — an emit with no window listening is a no-op.
//!
//! Webview-only, and deliberately NOT here: the pane-key identity
//! ([`CoordRegistration::PaneKeyed`]). Its key is the create-time triple the
//! frontend round-trips on restore (`page_id`, `title`, the original
//! `working_dir`, the window label), so only the Tauri command can honestly
//! claim one. An HTTP door has no window and no restore round-trip, and two
//! headless creates with the same title and cwd would collapse onto one coord
//! row; those doors register fresh ([`CoordRegistration::FreshPinned`]).
//!
//! # Every create door, and how it stands
//!
//! | Door | Calls |
//! |---|---|
//! | `terminal_create` Tauri command | [`finish_terminal_create`], `PaneKeyed` |
//! | invoke proxy `terminal_create` arm | [`finish_terminal_create`], `FreshPinned` |
//! | `POST /terminals` | [`finish_terminal_create`], `FreshPinned` |
//! | `POST /steward/{kind}/start` (`mcp/steward.rs`) | [`finish_terminal_create`], `FreshPinned` |
//! | `create_terminal_session_backend` (gate continuations) | its own lineage register, then [`bind_registered_coord_session`] |
//! | relay remote create (`mcp/backend_relay.rs`) | `register_external_confirmed`, then [`wire_registry_hook`] (liveness checked before the pipe) |
//! | holder boot-sweep adoption (`commands::terminal::rebind_adopted_terminal`) | `resume_external` of the recorded binding, then [`bind_registered_coord_session`] |
//!
//! The steward create path is NOT exempt, and never was on purpose: a steward
//! pane is a terminal-hosted agent session like any other, nothing in
//! `mcp/steward.rs` argued for leaving it without a coord row, and without one
//! it could not be ended remotely either. It registers like the HTTP doors.
//!
//! The backend gate-continuation spawn shares only the binding half (it is
//! synchronous, and registers with its own lineage). It already
//! carries its own lineage (`CoordSessionLineage` off the capture hint) and its
//! own durable lifecycle record, and it has never run repo detection or the
//! credential helper: a coord-spawned continuation has no operator to answer an
//! "unregistered repo" prompt, and widening its git credential surface is a
//! separate decision from this plan's.
//!
//! The remote-CREATE path (`mcp/backend_relay.rs`) registers through
//! `register_external_confirmed`, a different contract (the id is reported
//! only once coord has confirmed the row), and is out of this module's scope.
//! It stays on the device default deliberately.
//!
//! # Which tenant the row is registered under
//!
//! Plan
//! `2026-11-27-terminal-sessions-are-registered-under-the-machine-pin-not-their-workspace-tenant`.
//! A pane nobody chose a tenant for used to be stamped with the MACHINE PIN
//! (`session::stamp_session_tenant` filling a `None`), while its coord-mcp, its
//! SessionStart policy and its Stop-hook readers all act as the tenant its
//! WORKSPACE decides — one session, two tenants. The doors now decide the row's
//! tenant from the workspace once, before registration, with the resolver the
//! AI door and the proxy use ([`decide_terminal_tenant`] →
//! `session::resolve_new_session_tenant_answer_declaration_first_in`), and hand the decision to
//! the registry, which never re-fills a decided "no tenant" with the pin.
//!
//! | Door | Tenant |
//! |---|---|
//! | `terminal_create` Tauri command | caller's spawn tenant, else decided from its `working_dir` |
//! | invoke proxy `terminal_create` arm | caller's `tenantId`, else decided from its `workingDir` |
//! | `POST /terminals` | caller's `tenantId`, else decided from its `workingDir` |
//! | `POST /steward/{kind}/start` | undecided → the machine pin: it passes no working dir and a deliberate `None` tenant (a steward runs under the device default) |
//! | `create_terminal_session_backend` | decided from its `working_dir` ([`decide_terminal_tenant_blocking`]) |
//!
//! The decision keys on the `working_dir` the door PASSED to
//! [`finish_terminal_create`], never on the pane's live cwd, which is what
//! leaves the steward unchanged. A single-bound device skips the workspace read
//! (its one binding is the only credential the writes can present). On every
//! door the credential-store probe runs FIRST and OUTSIDE the budget (as
//! `policy_tenant::resolve_shell_pane_policy_tenant`'s does), so a slow probe
//! never turns a single-bound device's create into `Undetermined`; only the
//! workspace read is bounded by [`TERMINAL_TENANT_BUDGET`]. A timeout, or a machine-row answer the repo read did not
//! settle, is `Undetermined`: no tenant is stamped, never the default.
//! The lifecycle record (`TerminalSessionRecord.tenant_id`) is NOT stamped with
//! the decision: it stays the caller-chosen spawn tenant only.
//!
//! The pane's PTY is already running while the decision is made, and its output
//! is a broadcast with no replay, so [`finish_terminal_create`] subscribes the
//! output receiver BEFORE deciding and hands it to the bind, so what the pane
//! prints during the wait is not dropped by the broadcast. Whether it reaches
//! COORD is another matter: coord refuses a session's output until that
//! session's `started` row has drained (the drain loop's next tick), so output
//! the pipe posts before then is answered NotFound and dropped. A pane that
//! EXITED during the wait has its output drained by a pipe that flushes and
//! ends on its own, bounded by [`EXITED_PANE_DRAIN_BUDGET`] (1 s) and aborted
//! on expiry, before the row is closed ([`close_unbound_pane`]); that flush
//! therefore reaches coord only for a resumed row coord already has, never for
//! a fresh registration.
//!
//! # The holder-pane binding, and the boot sweep's adoption
//!
//! Plan `2026-10-21-graceful-runner-restart-detaches-holder-panes-instead-of-killing-them`,
//! D8. A HOLDER-backed pane can outlive this runner (a handoff restart detaches
//! it; a crash leaves it), and the next runner's boot sweep adopts it under the
//! same terminal id. For that adoption to resume the pane's coord row — in its
//! OWN tenant — the binding is recorded by terminal id in the pane store
//! ([`TerminalCoordBinding`]) when the hook is installed, and forgotten on the
//! pane's REAL exit. The waiter never runs the hook on a handoff detach (a
//! detach is not an exit), so a handed-off pane keeps both its row and its
//! binding. The adoption itself is `commands::terminal::rebind_adopted_terminal`,
//! which resumes the row and then calls [`bind_registered_coord_session`].

use std::future::Future;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use tracing::{info, warn};
use uuid::Uuid;

use crate::session::pane_store::{PaneKey, PaneSessionStore, TerminalCoordBinding};
use crate::session::{
    Intent, NewSessionTenant, NewSessionTenantAnswer, ResumePin, SessionError, SessionKind,
    SessionRegistry,
};
use crate::terminal::TerminalManager;

/// How long a terminal create waits for its tenant decision before
/// registering with `Undetermined` — the workspace read only, on every door:
/// the credential-store probe runs before it, outside the budget. The same
/// 3 s as
/// [`crate::mcp::policy_tenant::SHELL_PANE_TENANT_BUDGET`], for the same
/// reason: an operator is waiting for the tab, and the registration is on the
/// create's critical path ([`wire_coord_session_decided`], via
/// [`finish_terminal_create`]), so this budget is added to the create
/// response — not a cap on it: the multi-bound credential-store probe runs
/// before it, unbounded, and a pane that exited during the wait adds up to
/// [`EXITED_PANE_DRAIN_BUDGET`] for its output drain. Every create that reaches the read — no
/// caller-chosen tenant, and a working dir — pays the probe (a read of the
/// credential store); only a multi-bound one pays the workspace read, which is
/// near-free when warm: the pane's nonce mint already started the same cached,
/// single-flight repo read. A miss costs the row its tenant, not the terminal —
/// and for the row's LIFE: a pane created while the decision misses the budget
/// keeps a tenant-less row (nothing re-decides it), while its coord-mcp, which
/// waits its own longer budget, may settle to the workspace's tenant.
///
/// What a tenant-less row's writes present is NOT decided here. They go
/// `TenantScope::Unresolved`, and the credential seam's D2 degrade
/// (`auth::select_scoped_bearer_lazy_result`) keys on a DIFFERENT predicate
/// than this decision: `auth::device_binding_count()` (the bindings
/// `paired_user.json` lists; an unreadable file counts one), where this
/// decision keys on `coord_mcp::device_is_multi_bound()` (the HELD credential
/// slots; an unreadable store counts as multi-bound). Where the file lists
/// several bindings, the tenant-less create is pushed UNAUTHENTICATED, coord's
/// `401` is ACK-dropped, and the pane has NO coord row at all for its life —
/// not merely no tenant. Where the decision saw several held slots but the
/// file lists one (or cannot be read), the create presents the DEFAULT slot,
/// but its body carries an explicit null tenant (see
/// `SessionRegistry::register_external_with_lineage_decided`), which coord's
/// create refuses — so again no row, and never one under the pin. Either way
/// every tenant-less outcome here (a budget miss, an unsettled repo, a
/// refusal, a door that could not wait) costs the pane its row, and its git
/// push credential helper until a tenant is decided. Each create
/// pays its own read (`repo_tenant` keeps answers, never failures), so a coord
/// blip affects the panes created during it. And because the session
/// still exists locally, every later row it emits — heartbeat, state_change,
/// output, closed — is pushed for the pane's life and answered 404 (coord has
/// no such row) — until the re-decision path posts it: an `Undetermined`
/// (never a `Refused`) fresh create is re-read in the background
/// ([`spawn_tenant_redecision`]), and the first decided tenant re-posts the
/// withheld `started` row under the same id.
pub(crate) const TERMINAL_TENANT_BUDGET: Duration =
    crate::mcp::policy_tenant::SHELL_PANE_TENANT_BUDGET;

/// The tenant a terminal create decided for its coord row, with a static
/// label for the log line saying which arm decided it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct TerminalTenantDecision {
    /// `None` = undecided: the registry fills a missing intent tenant from the
    /// machine pin, as before. `Some(d)` is stamped verbatim, never re-filled.
    pub(crate) decided: Option<NewSessionTenant>,
    /// Which arm decided: the resolver's row (`declared`, `repo`,
    /// `binding_pin`, `live_pin`, `jwt_claim`, `default_slot`, `unresolvable`,
    /// `refused`, `undetermined`), or one of this module's — `unsettled`
    /// (multi-bound, a machine-row answer the repo read did not settle),
    /// `timeout`, `cannot_wait`
    /// (a synchronous door on a current-thread runtime),
    /// `skipped_single_bound`, `caller_chosen`, `no_working_dir`, and
    /// `undecided` (a caller that made no decision: [`wire_coord_session`]).
    pub(crate) tier: &'static str,
    /// Whether the repo answer settled; `None` when no read finished.
    pub(crate) repo_settled: Option<bool>,
}

impl TerminalTenantDecision {
    /// No decision: the registry keeps today's stamp.
    pub(crate) const fn undecided(tier: &'static str) -> Self {
        Self {
            decided: None,
            tier,
            repo_settled: None,
        }
    }

    const fn decided(
        tenant: NewSessionTenant,
        tier: &'static str,
        repo_settled: Option<bool>,
    ) -> Self {
        Self {
            decided: Some(tenant),
            tier,
            repo_settled,
        }
    }
}

/// Pure: the arms decided without reading anything. A caller-chosen spawn
/// tenant always wins (the registry stamps `intent.tenant_id` as given), and a
/// door that passed no working dir — the steward — keeps today's stamp.
/// `Ok(dir)` means the workspace read decides.
fn terminal_tenant_without_read(
    spawn_tenant: Option<Uuid>,
    working_dir: Option<&str>,
) -> Result<PathBuf, TerminalTenantDecision> {
    if spawn_tenant.is_some() {
        return Err(TerminalTenantDecision::undecided("caller_chosen"));
    }
    match working_dir.map(str::trim).filter(|d| !d.is_empty()) {
        Some(dir) => Ok(PathBuf::from(dir)),
        None => Err(TerminalTenantDecision::undecided("no_working_dir")),
    }
}

/// Pure: a MULTI-BOUND device's decision from the resolver's answer. When the
/// repo tier did not settle, a MACHINE-ROW answer is what the resolver fell
/// through to, and on a device holding several tenants that is UNKNOWN, not the
/// machine row — recording it would re-create the defect on every slow coord
/// read. An answer the workspace declaration (or a refusal) decided stands: the
/// repo read could not have changed it. The same rule as the proxy's
/// `coord_mcp::repo_unsettled_refusal`, which replaces only machine-row
/// decisions.
pub(crate) fn terminal_tenant_from_answer(
    answer: NewSessionTenantAnswer,
) -> TerminalTenantDecision {
    if !answer.repo_settled && answer.machine_row {
        return TerminalTenantDecision::decided(
            NewSessionTenant::Undetermined,
            "unsettled",
            Some(false),
        );
    }
    TerminalTenantDecision::decided(answer.tenant, answer.tier, Some(answer.repo_settled))
}

/// The decision for one terminal create, every input injected:
/// [`terminal_tenant_without_read`], then — only when a read is needed — the
/// `multi_bound` probe, UNBOUNDED (single-bound skips the workspace read and
/// keeps today's stamp however slow the probe is), then the `read`, bounded
/// by `budget` (a timeout is `Undetermined`), then
/// [`terminal_tenant_from_answer`].
pub(crate) async fn decide_terminal_tenant_with<M, F, R>(
    spawn_tenant: Option<Uuid>,
    working_dir: Option<&str>,
    multi_bound: M,
    read: F,
    budget: Duration,
) -> TerminalTenantDecision
where
    M: Future<Output = bool>,
    F: FnOnce(PathBuf) -> R,
    R: Future<Output = NewSessionTenantAnswer>,
{
    let dir = match terminal_tenant_without_read(spawn_tenant, working_dir) {
        Ok(dir) => dir,
        Err(decision) => return decision,
    };
    if !multi_bound.await {
        return TerminalTenantDecision::undecided("skipped_single_bound");
    }
    match tokio::time::timeout(budget, read(dir)).await {
        Ok(answer) => terminal_tenant_from_answer(answer),
        Err(_) => TerminalTenantDecision::decided(NewSessionTenant::Undetermined, "timeout", None),
    }
}

/// The live workspace read: the authority order the AI door and the coord-mcp
/// proxy decide by, with the workspace declaration read FIRST — a declaration
/// decides without waiting for the (slower) repo read
/// (`session::resolve_new_session_tenant_answer_declaration_first_in`).
async fn live_workspace_read(dir: PathBuf) -> NewSessionTenantAnswer {
    crate::session::resolve_new_session_tenant_answer_declaration_first_in(&dir).await
}

/// The tenant decision a create door registers its pane under: the live
/// reads behind [`decide_terminal_tenant_with`] — the credential store's
/// multi-bound answer (unbounded) and
/// `session::resolve_new_session_tenant_answer_declaration_first_in`, the
/// authority order the AI door and the coord-mcp proxy decide by (bounded by
/// [`TERMINAL_TENANT_BUDGET`]).
pub(crate) async fn decide_terminal_tenant(
    spawn_tenant: Option<Uuid>,
    working_dir: Option<&str>,
) -> TerminalTenantDecision {
    decide_terminal_tenant_with(
        spawn_tenant,
        working_dir,
        crate::mcp::policy_tenant::device_multi_bound(),
        live_workspace_read,
        TERMINAL_TENANT_BUDGET,
    )
    .await
}

/// [`decide_terminal_tenant`] for a SYNCHRONOUS door
/// (`create_terminal_session_backend`), shaped like
/// `policy_tenant::resolve_shell_pane_policy_tenant`: the arms that read
/// nothing first; then the credential-store probe
/// (`coord_mcp::device_is_multi_bound`) called directly and OUTSIDE the budget
/// — this is already a synchronous context, so it is not nested in a
/// `spawn_blocking` — where a single-bound device keeps today's stamp; then the
/// workspace read, and only it, bounded by [`TERMINAL_TENANT_BUDGET`], through
/// `block_in_place` + `block_on` on a
/// multi-thread runtime and Tauri's runtime when there is none. A
/// current-thread runtime cannot be waited on from inside itself, so there a
/// multi-bound device is `Undetermined` (`cannot_wait`), never the default.
///
/// Its callers include the INLINE resume paths (`spawn_resumed_pane`, called
/// from async code by the resume door, account migration and respawn), so
/// there the probe and the `block_in_place` run on a runtime worker thread.
/// Those paths cannot hand in a decision they already hold:
/// `create_terminal_session_backend` keeps its signature, and respawn's
/// `new_session_policy_tenant` is the spawn-time POLICY-body tenant (`None` on
/// several non-decision arms), not a registration decision.
///
/// On a multi-bound device this blocking decision STACKS with
/// `TerminalSession::spawn`'s own 3 s `resolve_shell_pane_policy_tenant`
/// bridge, so an inline resume or respawn loop can hold a worker for roughly
/// 6 s per pane, serially.
pub(crate) fn decide_terminal_tenant_blocking(
    spawn_tenant: Option<Uuid>,
    working_dir: Option<&str>,
) -> TerminalTenantDecision {
    if let Err(decision) = terminal_tenant_without_read(spawn_tenant, working_dir) {
        return decision;
    }
    if !crate::coord_mcp::device_is_multi_bound() {
        return TerminalTenantDecision::undecided("skipped_single_bound");
    }
    // Built here, polled only by the arm that can wait. Its timer is created
    // inside the future, so it is built on whichever runtime polls it.
    let decide = decide_terminal_tenant_with(
        spawn_tenant,
        working_dir,
        std::future::ready(true),
        live_workspace_read,
        TERMINAL_TENANT_BUDGET,
    );
    match tokio::runtime::Handle::try_current() {
        Ok(handle) if handle.runtime_flavor() == tokio::runtime::RuntimeFlavor::MultiThread => {
            tokio::task::block_in_place(|| handle.block_on(decide))
        }
        Ok(_) => {
            TerminalTenantDecision::decided(NewSessionTenant::Undetermined, "cannot_wait", None)
        }
        Err(_) => tauri::async_runtime::block_on(decide),
    }
}

/// When a withheld row's tenant is read again: after each delay in turn,
/// counted from the previous read. About 50 minutes in all, then the pane
/// keeps its tenant-less local session as before.
pub(crate) const TENANT_REDECISION_BACKOFF: [Duration; 5] = [
    Duration::from_secs(15),
    Duration::from_secs(60),
    Duration::from_secs(240),
    Duration::from_secs(900),
    Duration::from_secs(1800),
];

/// The budget of each re-read: ten times the create's, because nobody waits on
/// this one.
pub(crate) const TENANT_REDECISION_BUDGET: Duration = Duration::from_secs(30);

/// What one re-read of a withheld row's tenant tells the re-decision loop.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Redecision {
    /// A tenant was decided: post the row under it.
    Post(Uuid),
    /// Still transient: read again after the next delay.
    Retry,
    /// A standing answer with no tenant (`Refused`, or the machine states
    /// none): the row stays withheld, exactly as a create that decided it.
    Stop,
}

/// Pure: the loop's move for one re-read's decision.
pub(crate) fn redecision_step(decision: TerminalTenantDecision) -> Redecision {
    match decision.decided {
        Some(NewSessionTenant::Stated(t)) => Redecision::Post(t),
        Some(NewSessionTenant::Undetermined) => Redecision::Retry,
        // `None` is an undecided arm (single-bound now, no working dir): the
        // create would have stamped the machine pin, which this path never
        // substitutes for a withheld decision.
        Some(NewSessionTenant::Refused | NewSessionTenant::Unstated) | None => Redecision::Stop,
    }
}

/// The re-decision path for a row a create WITHHELD because its tenant was
/// `Undetermined`: re-read the workspace's tenant on
/// [`TENANT_REDECISION_BACKOFF`], each read bounded by
/// [`TENANT_REDECISION_BUDGET`], and on the first decided tenant post the
/// withheld `started` row under it
/// ([`SessionRegistry::post_withheld_row_with_tenant`]). Stops on a standing
/// answer, when the session closes (the registry then refuses the post), or
/// when the delays run out. Off the create's critical path.
///
/// `helper_dir` is where to install the git push credential helper once the
/// row is posted ([`install_credential_helper`]); `None` installs none.
pub(crate) fn spawn_tenant_redecision(
    registry: &Arc<SessionRegistry>,
    coord_id: Uuid,
    working_dir: Option<String>,
    helper_dir: Option<String>,
    door: &'static str,
) {
    // Weak: a re-decision waiting out its delays must not keep the registry alive.
    let weak = Arc::downgrade(registry);
    let task = async move {
        for (attempt, delay) in TENANT_REDECISION_BACKOFF.iter().enumerate() {
            tokio::time::sleep(*delay).await;
            let Some(registry) = weak.upgrade() else {
                return;
            };
            let live = registry
                .describe_by_id(coord_id)
                .is_ok_and(|d| !matches!(d.state, crate::session::SessionState::Closed));
            if !live {
                return;
            }
            // The whole read is bounded, the credential-store probe included:
            // unlike the create, nothing here needs the probe to finish.
            let decision = tokio::time::timeout(
                TENANT_REDECISION_BUDGET,
                decide_terminal_tenant_with(
                    None,
                    working_dir.as_deref(),
                    crate::mcp::policy_tenant::device_multi_bound(),
                    live_workspace_read,
                    TENANT_REDECISION_BUDGET,
                ),
            )
            .await
            .unwrap_or(TerminalTenantDecision::decided(
                NewSessionTenant::Undetermined,
                "timeout",
                None,
            ));
            match redecision_step(decision) {
                Redecision::Retry => continue,
                Redecision::Stop => {
                    info!(
                        coord_session = %coord_id,
                        door,
                        attempt = attempt + 1,
                        tenant_tier = decision.tier,
                        "terminal create: the withheld row's tenant re-read as a standing \
                         no-tenant answer — the row stays withheld"
                    );
                    return;
                }
                Redecision::Post(tenant) => {
                    let posted = registry.post_withheld_row_with_tenant(coord_id, tenant);
                    let install = matches!(posted, Ok(true));
                    match posted {
                        Ok(true) => info!(
                            coord_session = %coord_id,
                            door,
                            attempt = attempt + 1,
                            %tenant,
                            tenant_tier = decision.tier,
                            "terminal create: the withheld row's tenant was re-decided — its \
                             started row is re-posted under it"
                        ),
                        Ok(false) => info!(
                            coord_session = %coord_id,
                            door,
                            attempt = attempt + 1,
                            %tenant,
                            tenant_tier = decision.tier,
                            "terminal create: the withheld row's tenant was re-decided, but the \
                             session closed or already carries a tenant — nothing re-posted"
                        ),
                        Err(e) => warn!(
                            coord_session = %coord_id,
                            door,
                            error = %e,
                            "terminal create: the withheld row's tenant was re-decided but the \
                             started row could not be queued"
                        ),
                    }
                    if let Some(dir) = helper_dir.as_deref().filter(|_| install) {
                        install_credential_helper(Some(&registry), dir, coord_id).await;
                    }
                    return;
                }
            }
        }
        warn!(
            coord_session = %coord_id,
            door,
            "terminal create: the withheld row's tenant stayed undetermined through every \
             re-read — the pane keeps no coord row"
        );
    };
    // Off a tokio worker (a synchronous door), Tauri's runtime carries it, as
    // `decide_terminal_tenant_blocking` falls back to.
    match tokio::runtime::Handle::try_current() {
        Ok(handle) => {
            handle.spawn(task);
        }
        Err(_) => {
            tauri::async_runtime::spawn(task);
        }
    }
}

/// How a freshly created pane gets its coord session row.
pub(crate) enum CoordRegistration {
    /// The Tauri command's pane identity: RESUME the coord row persisted for
    /// `pane_key` if there is one and no other pane is bound to it (falling
    /// back to a fresh register when coord has GC'd it), otherwise register
    /// fresh — and persist the resulting id over `pane_key` so the next runner
    /// start resumes the same row. Keyed by the pane's pinned harness session
    /// id either way.
    PaneKeyed {
        pane_store: Arc<PaneSessionStore>,
        pane_key: PaneKey,
    },
    /// Register a fresh row keyed by the pane's pinned harness session id, no
    /// coord parent. The HTTP doors: they have no restore round-trip, so no
    /// pane key (see the module doc).
    FreshPinned,
}

/// The `terminal_shell` intent a create door declares to coord. `title` is the
/// purpose when it is at least 3 characters, else `default_purpose`.
#[allow(clippy::too_many_arguments)]
pub(crate) fn terminal_shell_intent(
    title: Option<&str>,
    default_purpose: &str,
    repo: Option<String>,
    work_unit_slug: Option<String>,
    correlation_topic: Option<String>,
    working_dir: Option<&str>,
    tenant_id: Option<Uuid>,
) -> Intent {
    let purpose = title
        .filter(|t| t.trim().len() >= 3)
        .map(str::to_string)
        .unwrap_or_else(|| default_purpose.to_string());
    let (share_output, redact_secrets) = super::intent_sharing_from_settings();
    Intent {
        kind: SessionKind::TerminalShell,
        purpose,
        repo,
        branch: None,
        work_unit_slug,
        // Accept-only on `Intent`; the runner never emits the legacy key.
        plan_slug: None,
        correlation_topic,
        // Deliberately None on these create paths — a PRESENT `page_id` is the
        // coord-side "this is a gate continuation" marker.
        page_id: None,
        declared_paths: working_dir
            .map(std::path::PathBuf::from)
            .into_iter()
            .collect(),
        share_output,
        redact_secrets,
        // `None` → the registry stamps the device default.
        tenant_id,
    }
}

/// Register (or resume) the coord session row for terminal `terminal_id` and
/// wire it onto the pane: pane-store put, `bind_coord_session`, the on-exit
/// coord close hook, the holder-pane binding in `binding_store` (see
/// [`wire_coord_hook`]), and the output pipe. Returns the coord session id, or
/// `None` when registration failed (logged; the terminal is unaffected — a
/// coord hiccup must never fail a spawn).
///
/// Takes the managers rather than an `AppHandle` so it runs from any door and
/// from a unit test. See the module doc for which door calls what.
///
/// DELIBERATELY ON THE CRITICAL PATH of every create (Phase 6, §4 Q2 of the
/// spawn-latency plan — do not move it into a `tokio::spawn`):
/// `attach_output_pipe` subscribes to a live broadcast of PTY output, so
/// deferring it drops the session's first bytes, and the binding plus the
/// `set_on_exit` close hook must move together WITH registration or a PTY that
/// exits first leaves a coord ghost. `register_external*` is synchronous and
/// does no HTTP (it queues an outbox row); `resume_external` additionally does
/// a live `PATCH /sessions/:id` probe.
///
/// The row's tenant is UNDECIDED here (the registry fills a missing
/// `intent.tenant_id` from the machine pin), and the output receiver is
/// subscribed at the bind. The create doors go through
/// [`wire_coord_session_decided`], via [`finish_terminal_create`]; this one
/// keeps its base signature for its existing (test) callers. It is not gated
/// to test builds: the source-pin tests read everything before a file's first
/// test-only attribute as its production code, and this fn sits above
/// [`finish_terminal_create`]. Like every path through
/// [`wire_coord_session_decided`], it closes the row of a pane that is already
/// dead or gone when it binds — and still answers `Some(id)` for that closed
/// row, since its base signature carries no closed flag.
pub(crate) async fn wire_coord_session(
    terminal_manager: &TerminalManager,
    registry: &Arc<SessionRegistry>,
    terminal_id: &str,
    intent: Intent,
    registration: CoordRegistration,
    binding_store: Option<Arc<PaneSessionStore>>,
    door: &'static str,
) -> Option<Uuid> {
    wire_coord_session_decided(
        terminal_manager,
        registry,
        terminal_id,
        intent,
        registration,
        TerminalTenantDecision::undecided("undecided"),
        None,
        binding_store,
        door,
    )
    .await
    .map(|wired| wired.id)
}

/// The coord row a create wired, and whether it was CLOSED during the wiring
/// (the pane exited or was closed before, or during, its bind) — a closed row
/// has no live pane behind it, so nothing more is set up for it — or WITHHELD
/// (a fresh create whose decision withholds the tenant, which coord refuses,
/// so coord never has the row).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct WiredRow {
    pub(crate) id: Uuid,
    pub(crate) closed: bool,
    pub(crate) withheld: bool,
    /// A withheld row whose decision was the TRANSIENT `Undetermined` (a
    /// timeout, an unsettled repo, a door that could not wait), not a
    /// standing refusal: the create door re-decides it in the background
    /// ([`spawn_tenant_redecision`]) and posts the row once a tenant reads.
    pub(crate) redecide: bool,
}

/// The git push credential helper a create installs right away, as
/// `(working dir, coord row id)`. None for a WITHHELD row: the push token is
/// minted from the default-slot device credential, which a fresh pane whose
/// tenant is refused or not yet decided must not hold. (An `Undetermined`
/// resume is not withheld, since its row may exist, and installs as before.)
/// For a transient `Undetermined` fresh create
/// the re-decision installs it once a tenant reads
/// ([`spawn_tenant_redecision`]).
fn helper_install_at_create(
    wired: Option<WiredRow>,
    working_dir: Option<String>,
) -> Option<(String, Uuid)> {
    let row = wired.filter(|row| !row.withheld)?;
    Some((working_dir?, row.id))
}

/// Install the git push credential helper for coord row `sid`, and remove it
/// again if the session closed meanwhile: `close_by_id` marks the record
/// Closed before it cleans up, so a close that ran first is seen here and one
/// that runs later cleans up the finished install. An unknown id is not treated
/// as closed, since a create whose registration failed has no record.
async fn install_credential_helper(registry: Option<&Arc<SessionRegistry>>, dir: &str, sid: Uuid) {
    let session_id_str = sid.to_string();
    crate::credential_helper::setup_credential_helper(dir, &session_id_str).await;
    let closed = registry.is_some_and(|registry| {
        registry
            .describe_by_id(sid)
            .is_ok_and(|d| matches!(d.state, crate::session::SessionState::Closed))
    });
    if closed {
        // Off this worker: the cleanup runs git children.
        crate::credential_helper::spawn_cleanup_credential_helper_within(
            session_id_str,
            Duration::from_secs(1),
        );
    }
}

/// [`wire_coord_session`] under a tenant decision, with an optional
/// pre-subscribed output receiver.
///
/// `tenant` is the door's decision ([`decide_terminal_tenant`]), taken as a
/// parameter so a test can inject one at this seam without the real
/// credential store. It reaches the registry's stamp on the fresh register,
/// the resume, and the resume's fresh fallback; a caller-chosen
/// `intent.tenant_id` still wins over it.
///
/// `early_output` is the pane's output receiver when the caller subscribed it
/// BEFORE a wait that preceded this call (see [`finish_terminal_create`]);
/// `None` subscribes at the bind.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn wire_coord_session_decided(
    terminal_manager: &TerminalManager,
    registry: &Arc<SessionRegistry>,
    terminal_id: &str,
    intent: Intent,
    registration: CoordRegistration,
    tenant: TerminalTenantDecision,
    early_output: Option<PaneOutput>,
    binding_store: Option<Arc<PaneSessionStore>>,
    door: &'static str,
) -> Option<WiredRow> {
    // The decision as the registry applies it: a caller-chosen spawn tenant
    // wins, so the decision then governs neither the stamp nor `withheld`.
    let decided_tenant = tenant.decided.filter(|_| intent.tenant_id.is_none());
    // Key the row by the harness session id the identity seam pinned this PTY
    // child to (inside `create`, which runs before this on every door).
    // Without it the registry falls back to the RUNNER's own ambient id, which
    // no child ever runs under, so coord's scoped `coord_report_status` could
    // never resolve the row. `None` only when the terminal vanished between
    // spawn and here.
    let pinned_session_id = terminal_manager
        .get(terminal_id)
        .map(|session| session.pinned_session_id().to_string());

    // The row this create tried to resume. `resume_external_decided` may still
    // answer a FRESH id (a GC'd row, a row re-homed to the decided tenant, or a
    // `Refused` decision — an `Undetermined` one keeps the persisted id), so
    // "resumed" is read off its answer.
    let mut resume_of: Option<Uuid> = None;
    let mut persist_to: Option<(Arc<PaneSessionStore>, PaneKey)> = None;
    // Held from before the bound-row check until the pane is bound, so a
    // concurrent same-key create cannot pass the check across the
    // `resume_external` await. Released right after the bind below.
    let mut resume_claim: Option<crate::session::pane_store::ResumeClaim> = None;
    let registration: Result<Uuid, SessionError> = match registration {
        CoordRegistration::PaneKeyed {
            pane_store,
            pane_key,
        } => {
            // A persisted row another pane is still bound to is not this pane's
            // to resume: two panes with one `(page_id, title, working_dir,
            // window)` triple open at once would share one coord row — the
            // first pane's exit hook closes the second's row, and a remote end
            // of that row resolves to nothing (`resolve_coord_terminal_id`
            // requires exactly one live pane). Register fresh instead. An unreadable
            // terminal map is UNKNOWN and takes the same fresh arm: one extra
            // row is recoverable, a shared one is not. Finding 77046422.
            //
            // The check is taken under a resume claim on the row: another
            // create in this process mid-resume of the same row holds it,
            // and that is treated as a live holder (it will be bound the
            // moment its await returns).
            let persisted = match pane_store.get(&pane_key) {
                Some(prior_id) => match pane_store.claim_resume(prior_id) {
                    None => {
                        warn!(
                            terminal_id = %terminal_id,
                            coord_session = %prior_id,
                            door,
                            "terminal create: another create is resuming the pane key's \
                             persisted coord row right now (or the claim set is unreadable) \
                             — registering a fresh row instead of resuming it"
                        );
                        None
                    }
                    Some(claim) => match terminal_manager.coord_row_bound_at(prior_id) {
                        Some(None) => {
                            resume_claim = Some(claim);
                            persist_to = Some((pane_store, pane_key));
                            Some(prior_id)
                        }
                        held_or_unknown => {
                            // An EXITED holder lingers in the map, still bound,
                            // until its tab closes — and closing it closes the row
                            // again, so even a dead holder's row is not safe to
                            // share. But it will never be resumed by that pane, so
                            // the key moves to this pane's fresh row; a live holder
                            // (or an unreadable map) keeps the key.
                            let holder_alive = held_or_unknown.is_none()
                                || live_pane_holds(terminal_manager, prior_id);
                            if !holder_alive {
                                persist_to = Some((pane_store, pane_key));
                            }
                            warn!(
                                terminal_id = %terminal_id,
                                coord_session = %prior_id,
                                door,
                                held = held_or_unknown.is_some(),
                                holder_alive,
                                "terminal create: the pane key's persisted coord row is still bound \
                                 to another pane (or the terminal map is unreadable) — registering \
                                 a fresh row instead of resuming it"
                            );
                            None
                        }
                    },
                },
                None => {
                    persist_to = Some((pane_store, pane_key));
                    None
                }
            };
            match persisted {
                // R2 — RESUME the pane's prior coord row: PATCH the EXISTING
                // row (state=active + heartbeat) so a runner restart no longer
                // orphans it and mints a duplicate. A persisted-but-GC'd row
                // falls back to a fresh register inside `resume_external`.
                //
                // The pin is UNCONFIRMED: this pane was spawned a moment ago
                // and no harness runs in it yet. A restore types `claude
                // --resume <id>` into it, and that harness keeps `<id>` — so
                // the resumed row is NOT re-keyed to the pin (it would bind a
                // phantom); the hook / provider registry / rung 2 re-key it
                // to the id the harness actually runs.
                Some(prior_id) => {
                    use tracing::Instrument;
                    resume_of = Some(prior_id);
                    registry
                        .resume_external_decided(
                            prior_id,
                            intent,
                            pinned_session_id.map(ResumePin::Unconfirmed),
                            decided_tenant,
                        )
                        .instrument(tracing::debug_span!(
                            "terminal_spawn.coord_register",
                            terminal_id = %terminal_id,
                            resume = true
                        ))
                        .await
                }
                None => {
                    let _span = tracing::debug_span!(
                        "terminal_spawn.coord_register",
                        terminal_id = %terminal_id,
                        resume = false
                    )
                    .entered();
                    registry.register_external_with_lineage_decided(
                        intent,
                        None,
                        pinned_session_id,
                        decided_tenant,
                    )
                }
            }
        }
        CoordRegistration::FreshPinned => {
            let _span = tracing::debug_span!(
                "terminal_spawn.coord_register",
                terminal_id = %terminal_id,
                resume = false
            )
            .entered();
            registry.register_external_with_lineage_decided(
                intent,
                None,
                pinned_session_id,
                decided_tenant,
            )
        }
    };

    let coord_id = match registration {
        Ok(coord_id) => coord_id,
        Err(e) => {
            warn!(
                terminal_id = %terminal_id,
                door,
                error = %e,
                "terminal create: coord session registration failed — terminal unaffected"
            );
            return None;
        }
    };

    // Read BEFORE the bind. A pane that exited (or was closed) during the waits
    // above — the tenant decision, a resume probe — was not bound when its PTY
    // waiter ran, so no exit hook will ever close its row:
    // [`close_unbound_pane`] does. An exited pane still in the map is only
    // BOUND to the row (so its tab names it); it gets no output pipe and no
    // exit hook, so the drain pipe is the only one writing its output.
    let pane_gone = match terminal_manager.get(terminal_id) {
        None => Some(true),
        Some(session) if session.has_really_exited() => {
            terminal_manager.bind_coord_session(&session, coord_id);
            Some(false)
        }
        Some(_) => None,
    };
    // `Some(removed)` when the row was closed during the wiring.
    let closed: Option<bool> = match pane_gone {
        Some(removed) => {
            // `resume_claim` stays held across the drain: a removed pane is not
            // in the map, so the claim is all that stops a racing same-key
            // create from resuming the row this is closing.
            close_unbound_pane(registry, terminal_id, coord_id, removed, early_output, door).await;
            Some(removed)
        }
        None => {
            bind_registered_coord_session_with_output(
                terminal_manager,
                registry,
                terminal_id,
                coord_id,
                early_output,
                binding_store.clone(),
                door,
            );
            // A pane that exited (or was removed from the map) between the
            // read above and the bind's `set_on_exit` had its waiter fire with
            // no hook: close its row (idempotent if the hook ran too). Only
            // `close_by_id` runs for it, and it ABORTS the pipe the bind just
            // attached, so whatever that pane printed last and the pipe had
            // not yet flushed is lost (no drain here: the receiver is already
            // the bound pipe's).
            let gone_in_bind = match terminal_manager.get(terminal_id) {
                None => Some(true),
                Some(session) if session.has_really_exited() => Some(false),
                Some(_) => None,
            };
            if let Some(removed) = gone_in_bind {
                // The exit hook never ran for it, so the holder-pane binding
                // the bind recorded is forgotten here: the pane is gone for
                // good, and no adoption may resume its closed row.
                if let Some(store) = &binding_store {
                    store.remove_terminal(terminal_id);
                }
                if let Err(e) = registry.close_by_id(coord_id) {
                    warn!(
                        terminal_id = %terminal_id,
                        coord_session = %coord_id,
                        door,
                        removed,
                        error = %e,
                        "terminal create: the pane exited or was closed during its bind, and \
                         closing the row failed"
                    );
                }
            }
            gone_in_bind
        }
    };
    // The row is now visible as bound in the terminal map, so the map check
    // alone protects it from here on.
    drop(resume_claim);

    // Persist (or refresh) the pane → coord-id mapping so the NEXT restart
    // resumes this same row. On the GC'd-fallback path `coord_id` is a fresh
    // id replacing the stale one. AFTER the bind: a same-key create that
    // reads the key from here on finds the row already bound and registers
    // fresh. Written before the bind, a fresh row would be visible under the
    // key with no pane bound to it and no claim on it, and a racing create
    // could resume it.
    //
    // A transient `Undetermined` never reaches here with a fresh id in place of
    // a persisted row: `resume_external_decided` resumes that row
    // optimistically, so the key keeps naming it. Only a standing decision (a
    // refusal, a re-home to the decided tenant) or a GC'd row moves the key.
    // A pane removed from the map has no tab to restore: its id is not
    // persisted under the pane key.
    if let Some((pane_store, pane_key)) = persist_to.filter(|_| closed != Some(true)) {
        pane_store.put(&pane_key, coord_id);
    }
    let withheld = matches!(
        decided_tenant,
        Some(NewSessionTenant::Refused | NewSessionTenant::Undetermined)
    );
    if let Some(removed) = closed {
        let what = if removed {
            "terminal create: coord row closed — the pane was closed during create"
        } else {
            "terminal create: coord row closed — the pane exited during create"
        };
        info!(
            terminal_id = %terminal_id,
            coord_session = %coord_id,
            door,
            removed,
            tenant = ?registry.tenant_scope_of(coord_id),
            tenant_decision = ?decided_tenant,
            tenant_tier = tenant.tier,
            repo_settled = ?tenant.repo_settled,
            "{what}"
        );
    } else if withheld {
        info!(
            terminal_id = %terminal_id,
            coord_session = %coord_id,
            door,
            resumed = resume_of == Some(coord_id),
            tenant = ?registry.tenant_scope_of(coord_id),
            tenant_decision = ?decided_tenant,
            tenant_tier = tenant.tier,
            repo_settled = ?tenant.repo_settled,
            "{}",
            if resume_of == Some(coord_id) {
                "terminal create: coord row resumed without a tenant — no tenant decided; its \
                 re-activation goes Unresolved"
            } else {
                "terminal create: coord row withheld — no tenant decided; coord will refuse the \
                 create"
            }
        );
    } else {
        info!(
            terminal_id = %terminal_id,
            coord_session = %coord_id,
            door,
            resumed = resume_of == Some(coord_id),
            tenant = ?registry.tenant_scope_of(coord_id),
            tenant_decision = ?decided_tenant,
            tenant_tier = tenant.tier,
            repo_settled = ?tenant.repo_settled,
            "terminal create: coord session ready"
        );
    }
    Some(WiredRow {
        id: coord_id,
        closed: closed.is_some(),
        // An Undetermined RESUME reuses a persisted id coord may still have; only
        // a fresh create's row is one coord will never hold.
        withheld: withheld && resume_of != Some(coord_id),
        redecide: decided_tenant == Some(NewSessionTenant::Undetermined)
            && resume_of != Some(coord_id),
    })
}

/// Close the row of a pane that exited (`removed: false`) or was closed
/// (`removed: true`) before its bind, after draining its pre-subscribed
/// output.
///
/// Only `close_by_id` runs: the exit hook's other effects — the operator-touch
/// `session_exit` trigger and the gate-continuation exit notify — do not fire
/// for an exit before the bind.
///
/// The drain: `early_output`'s buffered chunks (often the exit reason) are
/// moved into a channel whose sender is dropped ([`drain_pane_output`]), and
/// a pipe reads them, makes its final flush on `Closed` and ends on its own.
/// It is awaited for [`EXITED_PANE_DRAIN_BUDGET`]; on expiry it is ABORTED, so
/// whatever it had not posted is dropped and nothing outlives the close. The
/// flush reaches coord only for a row coord ALREADY HAS (a resumed one): a
/// fresh registration's `started` row is still queued in the outbox until
/// the drain loop's next tick, so coord answers the output POST NotFound and
/// the pipe drops it.
///
/// Answers how the drain ended: `None` with no output to drain (a session that
/// does not share its output has none for coord), `Some(true)` when the pipe
/// ended on its own (on `Closed`), `Some(false)` when it was aborted at the
/// budget.
async fn close_unbound_pane(
    registry: &Arc<SessionRegistry>,
    terminal_id: &str,
    coord_id: Uuid,
    removed: bool,
    early_output: Option<PaneOutput>,
    door: &'static str,
) -> Option<bool> {
    let mut drain_ended = None;
    if let Some(mut early) = early_output.filter(|_| registry.shares_output(coord_id)) {
        let drained = drain_pane_output(&mut early);
        let mut pipe = crate::session::output_pipe::spawn(
            registry.coord_sync().clone(),
            coord_id,
            drained,
            true,
            registry.tenant_scope_of(coord_id),
        );
        let ended = tokio::time::timeout(EXITED_PANE_DRAIN_BUDGET, &mut pipe)
            .await
            .is_ok();
        drain_ended = Some(ended);
        if !ended {
            pipe.abort();
            warn!(
                terminal_id = %terminal_id,
                coord_session = %coord_id,
                door,
                "terminal create: the exited pane's output did not flush within the drain \
                 budget; the drain was aborted and the row is closed anyway"
            );
        }
    }
    if let Err(e) = registry.close_by_id(coord_id) {
        warn!(
            terminal_id = %terminal_id,
            coord_session = %coord_id,
            door,
            removed,
            error = %e,
            "terminal create: the pane exited or was closed before its coord row was \
             bound, and closing the row failed"
        );
    }
    drain_ended
}

/// Where a terminal's coord exit hook sends its two coord-facing effects —
/// the session close and the operator-touch `session_exit` trigger. Behind a
/// trait so the hook [`coord_exit_hook`] builds is tested without a live
/// [`SessionRegistry`].
pub(crate) trait CoordExitTarget: Send + Sync {
    /// Close coord session `coord_id` (idempotent).
    fn close_session(&self, coord_id: Uuid, door: &'static str);
    /// The operator-touch `session_exit` trigger for a genuine non-zero exit.
    fn session_exit(&self, coord_id: Uuid, pinned_session_id: &str, code: Option<i32>);
}

impl CoordExitTarget for SessionRegistry {
    fn close_session(&self, coord_id: Uuid, door: &'static str) {
        // Shares the idempotent `close_by_id` path with `terminal_close`, so a
        // double-close (exit + explicit close) is a no-op.
        if let Err(e) = self.close_by_id(coord_id) {
            warn!(
                coord_session = %coord_id,
                door,
                error = %e,
                "terminal exit hook: coord session close failed"
            );
        }
    }
    fn session_exit(&self, coord_id: Uuid, pinned_session_id: &str, code: Option<i32>) {
        // Trigger 4 (session_exit) — plan
        // 2026-08-27-operator-touch-observation-runner-emitter, Phase B2.
        crate::session::operator_touch::emit_session_exit_if_nonzero(
            self,
            coord_id,
            Some(pinned_session_id),
            code,
        );
    }
}

/// The intent fields a terminal's coord row was registered with that an
/// ADOPTION must resume it with ([`TerminalCoordBinding`] minus the id). The
/// tenant above all: a resume probe under the wrong tenant's credential 404s
/// and re-registers the session as a NEW row in the default tenant.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct CoordBindingIntent {
    pub tenant_id: Option<Uuid>,
    pub repo: Option<String>,
    pub work_unit_slug: Option<String>,
    pub correlation_topic: Option<String>,
}

impl CoordBindingIntent {
    /// The fields of `intent` an adoption must carry over.
    pub(crate) fn of(intent: &Intent) -> Self {
        CoordBindingIntent {
            tenant_id: intent.tenant_id,
            repo: intent.repo.clone(),
            work_unit_slug: intent.work_unit_slug.clone(),
            correlation_topic: intent.correlation_topic.clone(),
        }
    }

    fn binding(&self, coord_id: Uuid) -> TerminalCoordBinding {
        TerminalCoordBinding {
            coord_id,
            tenant_id: self.tenant_id,
            repo: self.repo.clone(),
            work_unit_slug: self.work_unit_slug.clone(),
            correlation_topic: self.correlation_topic.clone(),
        }
    }

    pub(crate) fn from_binding(b: &TerminalCoordBinding) -> Self {
        CoordBindingIntent {
            tenant_id: b.tenant_id,
            repo: b.repo.clone(),
            work_unit_slug: b.work_unit_slug.clone(),
            correlation_topic: b.correlation_topic.clone(),
        }
    }
}

/// The ONE coord exit hook every terminal create door installs, and the boot
/// sweep's adoption of a holder pane too. On the pane's REAL exit (the waiter
/// never runs it on a handoff detach — plan
/// `2026-10-21-graceful-runner-restart-detaches-holder-panes-instead-of-killing-them`,
/// D3): close the coord row; forget the terminal's coord binding an adoption
/// would resume (the terminal is gone for good); tell the continuation
/// registry (a gate continuation, or a boot-restored one per plan 2026-10-03
/// D3, is registered against THIS terminal, so its death must reach the same
/// producer — a no-op for any terminal the registry does not hold, i.e. every
/// ordinary tab); then the operator-touch `session_exit` trigger.
///
/// `rt` is the tokio runtime the continuation's capacity re-poll spawns on:
/// the waiter thread that fires the hook has none, so it is captured where the
/// hook is installed.
pub(crate) fn coord_exit_hook(
    target: Arc<dyn CoordExitTarget>,
    terminal_id: String,
    pinned_session_id: String,
    binding_store: Option<Arc<PaneSessionStore>>,
    rt: Option<tokio::runtime::Handle>,
    door: &'static str,
) -> Box<dyn Fn(Uuid, crate::terminal::session::PaneExitFacts) + Send + Sync> {
    Box::new(move |coord_id, exit| {
        target.close_session(coord_id, door);
        if let Some(store) = &binding_store {
            store.remove_terminal(&terminal_id);
        }
        crate::agent_runtime::notify_continuation_terminal_exit(
            &terminal_id,
            rt.as_ref(),
            Some(exit),
        );
        target.session_exit(coord_id, &pinned_session_id, exit.agent_exit_code());
    })
}

/// Bind `session` to coord row `coord_id` and install the shared
/// [`coord_exit_hook`] over any [`CoordExitTarget`]. For a HOLDER-backed pane
/// — the one kind a later adoption can bring back — the binding is also
/// recorded in `binding_store` under the terminal id, with `binding`'s intent.
/// No output pipe: see [`bind_registered_coord_session`].
///
/// Captures the current tokio runtime for the hook (see [`coord_exit_hook`]);
/// every caller runs under one.
pub(crate) fn wire_coord_hook(
    terminal_manager: &TerminalManager,
    session: &crate::terminal::session::TerminalSession,
    target: Arc<dyn CoordExitTarget>,
    coord_id: Uuid,
    binding: &CoordBindingIntent,
    binding_store: Option<Arc<PaneSessionStore>>,
    door: &'static str,
) {
    terminal_manager.bind_coord_session(session, coord_id);
    if let Some(store) = &binding_store {
        if session.is_holder_backed() {
            store.put_terminal(session.id(), binding.binding(coord_id));
        }
    }
    session.set_on_exit(coord_exit_hook(
        target,
        session.id().to_string(),
        // Fixed at spawn — safe to capture as an owned String.
        session.pinned_session_id().to_string(),
        binding_store,
        tokio::runtime::Handle::try_current().ok(),
        door,
    ));
}

/// [`wire_coord_hook`] over the real [`SessionRegistry`]: the binding is read
/// back from the registry's record of `coord_id`, whose intent the registry
/// has already stamped with the tenant the row actually lives in (the spawn's
/// choice, or the device default) — not from what the caller asked for, which
/// may be `None`. No output pipe: for a door that must check liveness between
/// installing the hook and attaching the pipe (the relay's remote create).
pub(crate) fn wire_registry_hook(
    terminal_manager: &TerminalManager,
    session: &crate::terminal::session::TerminalSession,
    registry: &Arc<SessionRegistry>,
    coord_id: Uuid,
    binding_store: Option<Arc<PaneSessionStore>>,
    door: &'static str,
) {
    let binding = registry
        .describe_by_id(coord_id)
        .map(|d| CoordBindingIntent::of(&d.intent))
        .unwrap_or_default();
    let target: Arc<dyn CoordExitTarget> = registry.clone();
    wire_coord_hook(
        terminal_manager,
        session,
        target,
        coord_id,
        &binding,
        binding_store,
        door,
    );
}

/// The pane store a door records the holder-pane binding in, from managed
/// state. `None` with no handle (a unit test) or before `setup()` managed it.
pub(crate) fn binding_store_of(
    app_handle: Option<&tauri::AppHandle>,
) -> Option<Arc<PaneSessionStore>> {
    use tauri::Manager;
    app_handle
        .and_then(|h| h.try_state::<Arc<PaneSessionStore>>())
        .map(|s| s.inner().clone())
}

/// Whether a terminal whose process is still running is bound to coord row
/// `row`. An exited pane lingers in the map, bound, until its tab closes; it
/// will never resume the row, so the pane key may move off it.
fn live_pane_holds(terminal_manager: &TerminalManager, row: Uuid) -> bool {
    terminal_manager
        .sessions_snapshot()
        .iter()
        .any(|(_, s)| s.is_alive() && s.coord_session_id() == Some(row))
}

/// How long a create waits for an EXITED pane's buffered output to flush to
/// coord before closing its row (see [`wire_coord_session_decided`]).
pub(crate) const EXITED_PANE_DRAIN_BUDGET: Duration = Duration::from_secs(1);

/// Move everything `early` holds into a fresh receiver whose sender is already
/// dropped, so a pipe reading it sees the buffered output and then `Closed` —
/// ending on its own after its final flush. A lag is skipped (those messages
/// are gone), exactly as the pipe itself would skip it.
pub(crate) fn drain_pane_output(early: &mut PaneOutput) -> PaneOutput {
    use tokio::sync::broadcast::error::TryRecvError;
    let mut held = Vec::new();
    loop {
        match early.try_recv() {
            Ok(chunk) => held.push(chunk),
            Err(TryRecvError::Lagged(_)) => continue,
            Err(TryRecvError::Empty | TryRecvError::Closed) => break,
        }
    }
    let (tx, rx) = tokio::sync::broadcast::channel(held.len().max(1));
    for chunk in held {
        let _ = tx.send(chunk);
    }
    rx
}

/// A pane's output receiver (`TerminalSession::subscribe_output`): a
/// broadcast with no replay, so it sees only what the pane prints after it was
/// subscribed.
pub(crate) type PaneOutput = tokio::sync::broadcast::Receiver<String>;

/// Wire an ALREADY-REGISTERED coord row `coord_id` onto terminal
/// `terminal_id`: [`TerminalManager::bind_coord_session`], the holder-pane
/// binding in `binding_store` (see [`wire_coord_hook`]), the shared
/// [`coord_exit_hook`], and the output pipe. A no-op when the terminal is
/// gone.
///
/// The half of [`wire_coord_session`] the synchronous backend spawn
/// (`create_terminal_session_backend`) and the boot sweep's adoption share:
/// each registers (or resumes) the row its own way, then calls this. Must run
/// under a tokio runtime (the exit hook captures its handle, and the output
/// pipe is a tokio task; the PTY waiter thread that fires the hook has none).
pub(crate) fn bind_registered_coord_session(
    terminal_manager: &TerminalManager,
    registry: &Arc<SessionRegistry>,
    terminal_id: &str,
    coord_id: Uuid,
    binding_store: Option<Arc<PaneSessionStore>>,
    door: &'static str,
) {
    bind_registered_coord_session_with_output(
        terminal_manager,
        registry,
        terminal_id,
        coord_id,
        None,
        binding_store,
        door,
    );
}

/// [`bind_registered_coord_session`], piping `early_output` — a receiver the
/// caller subscribed before an earlier wait — instead of subscribing now, so
/// the output the pane printed during that wait reaches coord. `None`
/// subscribes here.
pub(crate) fn bind_registered_coord_session_with_output(
    terminal_manager: &TerminalManager,
    registry: &Arc<SessionRegistry>,
    terminal_id: &str,
    coord_id: Uuid,
    early_output: Option<PaneOutput>,
    binding_store: Option<Arc<PaneSessionStore>>,
    door: &'static str,
) {
    if let Some(session) = terminal_manager.get(terminal_id) {
        wire_registry_hook(
            terminal_manager,
            &session,
            registry,
            coord_id,
            binding_store,
            door,
        );
        // The output pipe, so PTY output streams to coord if the session shares it.
        let rx = early_output.unwrap_or_else(|| session.subscribe_output());
        registry.attach_output_pipe(coord_id, rx, true);
    }
}

/// Everything a create door does after `TerminalManager::create` returned
/// `terminal_id`: park the isolated edit context; subscribe the pane's output
/// (before the wait below, so what it prints meanwhile reaches the coord pipe,
/// up to the broadcast's capacity);
/// decide the row's tenant from `working_dir` ([`decide_terminal_tenant`] —
/// up to [`TERMINAL_TENANT_BUDGET`] on the create's critical path);
/// [`wire_coord_session_decided`] with that decision and receiver; then the
/// repo-detection emit (only with an `app_handle`) and the git credential
/// helper (only with a `working_dir` and a coord session id). Returns the
/// coord session id, or `None` when registration failed or the row was
/// closed during create (the pane exited or was closed).
///
/// `working_dir` is the directory the door asked for (after worktree
/// substitution), not the default `create` fell back to — the same value the
/// Tauri command always handed these two steps.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn finish_terminal_create(
    terminal_manager: &TerminalManager,
    registry: Option<&Arc<SessionRegistry>>,
    app_handle: Option<&tauri::AppHandle>,
    terminal_id: &str,
    isolated_ctx: Option<crate::agent_worktree::isolated_edit::IsolatedEditContext>,
    intent: Intent,
    registration: CoordRegistration,
    working_dir: Option<String>,
    door: &'static str,
) -> Option<Uuid> {
    // Park the isolated edit context on the terminal session so its heartbeat
    // + claim live as long as the PTY. Cleared in `close()`.
    if let Some(ctx) = isolated_ctx {
        if let Some(session) = terminal_manager.get(terminal_id) {
            session.set_isolated_edit_ctx(ctx);
        }
    }

    let wired = match registry {
        Some(registry) => {
            // The PTY is already running and its output is a broadcast with no
            // replay: subscribe BEFORE the decision's wait, so what the pane
            // prints meanwhile still reaches the coord output pipe.
            let early_output = terminal_manager
                .get(terminal_id)
                .map(|session| session.subscribe_output());
            // Decided once, before registration, from the directory the DOOR
            // asked for — never the pane's live cwd (see the module doc).
            let tenant = {
                use tracing::Instrument;
                decide_terminal_tenant(intent.tenant_id, working_dir.as_deref())
                    .instrument(tracing::debug_span!(
                        "terminal_spawn.tenant_decision",
                        terminal_id = %terminal_id
                    ))
                    .await
            };
            wire_coord_session_decided(
                terminal_manager,
                registry,
                terminal_id,
                intent,
                registration,
                tenant,
                early_output,
                binding_store_of(app_handle),
                door,
            )
            .await
        }
        None => {
            // The registry is `.manage()`d in `setup` before the API server
            // starts, so this is a boot-ordering fault, not a policy.
            warn!(
                terminal_id = %terminal_id,
                door,
                "terminal create: no SessionRegistry in app state — this pane has no coord row"
            );
            None
        }
    };
    // A row closed during the wiring (the pane exited or was closed) has no
    // live pane behind it: no repo prompt, no credential helper, and no id
    // reported as the pane's coord session.
    if wired.is_some_and(|row| row.closed) {
        return None;
    }
    let coord_session_id = wired.map(|row| row.id);
    let withheld = wired.is_some_and(|row| row.withheld);
    if let (Some(row), Some(registry)) = (wired, registry) {
        if row.redecide {
            spawn_tenant_redecision(
                registry,
                row.id,
                working_dir.clone(),
                working_dir.clone(),
                door,
            );
        }
    }

    if let Some(app_handle) = app_handle {
        let handle = app_handle.clone();
        let dir = working_dir.clone();
        tokio::spawn(async move {
            crate::repo_detection::check_and_emit_unregistered(handle, dir).await;
        });
    }

    // After registration; off the critical path.
    if withheld {
        warn!(
            terminal_id = %terminal_id,
            door,
            "terminal create: this pane has no git push credential helper — its tenant is not \
             decided, so no push token is minted for it"
        );
    }
    if let Some((dir, sid)) = helper_install_at_create(wired, working_dir) {
        let registry = registry.cloned();
        tokio::spawn(async move {
            install_credential_helper(registry.as_ref(), &dir, sid).await;
        });
    }

    coord_session_id
}

/// Test fixtures shared by the door tests (`mcp/tauri_proxy.rs`,
/// `mcp/terminals.rs`): a [`SessionRegistry`] whose coord is unreachable, so
/// a register only queues an outbox row.
#[cfg(test)]
pub(crate) mod test_support {
    use std::sync::Arc;
    use std::time::Duration;

    use crate::session::coord_sync::CoordSync;
    use crate::session::local_store::OutboxWriter;
    use crate::session::{DynTransport, ExternalTransport, SessionRegistry, SessionTransports};

    /// Keep alive for the test's duration (ambient pin + outbox tempdir).
    pub(crate) struct RegistryFixture {
        pub registry: Arc<SessionRegistry>,
        _amb: crate::test_env::IsolatedAmbient,
        _dir: tempfile::TempDir,
    }

    pub(crate) fn registry() -> RegistryFixture {
        let amb = crate::test_env::isolated_ambient();
        let dir = tempfile::tempdir().unwrap();
        let outbox = Arc::new(OutboxWriter::open(dir.path().join("outbox.jsonl")).unwrap());
        let coord = CoordSync::new_for_test(
            outbox,
            "http://127.0.0.1:1".into(),
            Duration::from_secs(3600),
            Duration::from_secs(3600),
        );
        let transports = SessionTransports {
            pty: Arc::new(ExternalTransport) as DynTransport,
            claude_cli: Arc::new(ExternalTransport) as DynTransport,
            workflow: Arc::new(ExternalTransport) as DynTransport,
        };
        let registry = SessionRegistry::new(uuid::Uuid::new_v4(), transports, coord.clone());
        coord.attach_registry(&registry);
        RegistryFixture {
            registry,
            _amb: amb,
            _dir: dir,
        }
    }

    impl RegistryFixture {
        /// The fixture's own machine: write a `machine.json` through it to pin
        /// the device default an undecided stamp must reach.
        pub(crate) fn ambient(&self) -> &crate::test_env::IsolatedAmbient {
            &self._amb
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pane(tm: &TerminalManager, id: &str) -> Arc<crate::terminal::session::TerminalSession> {
        let session = Arc::new(crate::terminal::session::tests::make_test_session(
            Arc::new(std::sync::Mutex::new(Vec::new())),
        ));
        tm.insert_for_test(id, session.clone());
        session
    }

    // `make_test_session` is already dead, so dropping these fixtures joins
    // no threads and fires no exit hook.

    fn intent() -> Intent {
        terminal_shell_intent(Some("wiring test"), "x", None, None, None, None, None)
    }

    /// `FreshPinned` binds the pane to the id it registered, keyed by the pin.
    #[tokio::test]
    async fn fresh_registration_binds_the_pane_to_its_coord_row() {
        let fx = test_support::registry();
        let tm = TerminalManager::new();
        let session = pane(&tm, "t-pinned");
        // A LIVE pane for its create, so the bind path is what this exercises;
        // dead again on every exit, or the fixture's `Drop` runs `close()`.
        session.set_alive_for_test(true);
        let _alive = scopeguard::guard(session.clone(), |s| s.set_alive_for_test(false));
        let coord = wire_coord_session(
            &tm,
            &fx.registry,
            "t-pinned",
            intent(),
            CoordRegistration::FreshPinned,
            None,
            "test",
        )
        .await
        .expect("registers");
        assert_eq!(session.coord_session_id(), Some(coord));
    }

    /// The binding half the backend spawn shares binds what it is handed.
    #[tokio::test]
    async fn the_binding_half_binds_an_already_registered_row() {
        let fx = test_support::registry();
        let tm = TerminalManager::new();
        let session = pane(&tm, "t-backend");
        let coord = fx
            .registry
            .register_external_with_lineage(intent(), None, None)
            .expect("registers");
        bind_registered_coord_session(&tm, &fx.registry, "t-backend", coord, None, "test");
        assert_eq!(session.coord_session_id(), Some(coord));
        // A vanished terminal is a no-op, not a panic.
        bind_registered_coord_session(&tm, &fx.registry, "t-gone", coord, None, "test");
    }

    /// `PaneKeyed` persists the id over the pane key, so the next create of
    /// the same pane resumes that row rather than minting a second one.
    #[tokio::test]
    async fn pane_keyed_registration_persists_the_id_for_the_next_create() {
        let fx = test_support::registry();
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(PaneSessionStore::open(dir.path().join("panes.json")).unwrap());
        let key = PaneKey::from_create_in_window("default", "wiring test", "", "main");
        let tm = TerminalManager::new();
        let session = pane(&tm, "t-pane");
        // A LIVE pane for its create, so the bind path is what this exercises;
        // dead again on every exit, or the fixture's `Drop` runs `close()`.
        session.set_alive_for_test(true);
        let _alive = scopeguard::guard(session.clone(), |s| s.set_alive_for_test(false));
        let coord = wire_coord_session(
            &tm,
            &fx.registry,
            "t-pane",
            intent(),
            CoordRegistration::PaneKeyed {
                pane_store: store.clone(),
                pane_key: key.clone(),
            },
            None,
            "test",
        )
        .await
        .expect("registers");
        assert_eq!(store.get(&key), Some(coord));
        assert_eq!(session.coord_session_id(), Some(coord));
    }

    /// A second pane with the same pane key, created while the first is still
    /// live, gets its OWN row rather than resuming the first pane's — and the
    /// key keeps naming the first pane's row. Finding 77046422.
    #[tokio::test]
    async fn a_pane_key_held_by_a_live_pane_registers_fresh() {
        let fx = test_support::registry();
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(PaneSessionStore::open(dir.path().join("panes.json")).unwrap());
        let key = PaneKey::from_create_in_window("default", "wiring test", "", "main");
        let tm = TerminalManager::new();
        let registration = || CoordRegistration::PaneKeyed {
            pane_store: store.clone(),
            pane_key: key.clone(),
        };
        let first = pane(&tm, "t-first");
        first.set_alive_for_test(true);
        // Back to dead on every exit, a failed assertion included, or the
        // fixture's `Drop` runs `close()`.
        struct DeadOnDrop(Arc<crate::terminal::session::TerminalSession>);
        impl Drop for DeadOnDrop {
            fn drop(&mut self) {
                self.0.set_alive_for_test(false);
            }
        }
        let _dead_on_drop = DeadOnDrop(first.clone());
        let first_coord = wire_coord_session(
            &tm,
            &fx.registry,
            "t-first",
            intent(),
            registration(),
            None,
            "test",
        )
        .await
        .expect("registers");
        let second = pane(&tm, "t-second");
        // A LIVE pane for its create, so the bind path is what this exercises;
        // dead again on every exit, or the fixture's `Drop` runs `close()`.
        second.set_alive_for_test(true);
        let _second_alive = scopeguard::guard(second.clone(), |s| s.set_alive_for_test(false));
        let second_coord = wire_coord_session(
            &tm,
            &fx.registry,
            "t-second",
            intent(),
            registration(),
            None,
            "test",
        )
        .await
        .expect("registers");
        assert_ne!(
            first_coord, second_coord,
            "two live panes must not share a coord row"
        );
        assert_eq!(first.coord_session_id(), Some(first_coord));
        assert_eq!(second.coord_session_id(), Some(second_coord));
        assert_eq!(
            store.get(&key),
            Some(first_coord),
            "the key stays with its holder"
        );
    }

    /// A row another create is mid-resume of (its claim held across the
    /// `resume_external` await, before its bind) is not resumed a second time:
    /// the racing create registers fresh and leaves the key alone. Once the
    /// claim is released the row is resumable again. The #2972 residual.
    #[tokio::test]
    async fn a_row_another_create_is_resuming_registers_fresh() {
        let fx = test_support::registry();
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(PaneSessionStore::open(dir.path().join("panes.json")).unwrap());
        let key = PaneKey::from_create_in_window("default", "wiring test", "", "main");
        let tm = TerminalManager::new();
        let registration = || CoordRegistration::PaneKeyed {
            pane_store: store.clone(),
            pane_key: key.clone(),
        };
        let prior = Uuid::new_v4();
        store.put(&key, prior);
        let in_flight = store.claim_resume(prior).expect("claim");
        let racer = pane(&tm, "t-racer");
        // A LIVE pane for its create, so the bind path is what this exercises;
        // dead again on every exit, or the fixture's `Drop` runs `close()`.
        racer.set_alive_for_test(true);
        let _racer_alive = scopeguard::guard(racer.clone(), |s| s.set_alive_for_test(false));
        let racer_coord = wire_coord_session(
            &tm,
            &fx.registry,
            "t-racer",
            intent(),
            registration(),
            None,
            "test",
        )
        .await
        .expect("registers");
        assert_ne!(racer_coord, prior, "a row mid-resume is not shared");
        assert_eq!(racer.coord_session_id(), Some(racer_coord));
        assert_eq!(store.get(&key), Some(prior), "the key stays put");
        drop(in_flight);
    }

    /// A holder whose PTY has exited still gets no shared row — closing its
    /// tab would close the row again — but the key moves to the new pane's
    /// fresh row, so the next restart resumes the pane that is still open.
    #[tokio::test]
    async fn a_pane_key_held_only_by_an_exited_pane_moves_to_the_fresh_row() {
        let fx = test_support::registry();
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(PaneSessionStore::open(dir.path().join("panes.json")).unwrap());
        let key = PaneKey::from_create_in_window("default", "wiring test", "", "main");
        let tm = TerminalManager::new();
        let registration = || CoordRegistration::PaneKeyed {
            pane_store: store.clone(),
            pane_key: key.clone(),
        };
        let _exited = pane(&tm, "t-exited");
        // Live while it is created, then exited: the holder the test names.
        _exited.set_alive_for_test(true);
        let exited_alive = scopeguard::guard(_exited.clone(), |s| s.set_alive_for_test(false));
        let first_coord = wire_coord_session(
            &tm,
            &fx.registry,
            "t-exited",
            intent(),
            registration(),
            None,
            "test",
        )
        .await
        .expect("registers");
        drop(exited_alive);
        let next = pane(&tm, "t-next");
        // A LIVE pane for its create, so the bind path is what this exercises;
        // dead again on every exit, or the fixture's `Drop` runs `close()`.
        next.set_alive_for_test(true);
        let _next_alive = scopeguard::guard(next.clone(), |s| s.set_alive_for_test(false));
        let next_coord = wire_coord_session(
            &tm,
            &fx.registry,
            "t-next",
            intent(),
            registration(),
            None,
            "test",
        )
        .await
        .expect("registers");
        assert_ne!(
            next_coord, first_coord,
            "an exited holder's row is not shared"
        );
        assert_eq!(next.coord_session_id(), Some(next_coord));
        assert_eq!(
            store.get(&key),
            Some(next_coord),
            "the key moves to the open pane"
        );
    }

    /// No registry is a logged miss, not a panic, and binds nothing.
    #[tokio::test]
    async fn no_registry_binds_nothing() {
        // The intent reads settings, so pin the ambient like the other tests.
        let _amb = crate::test_env::isolated_ambient();
        let tm = TerminalManager::new();
        let session = pane(&tm, "t-none");
        let got = finish_terminal_create(
            &tm,
            None,
            None,
            "t-none",
            None,
            intent(),
            CoordRegistration::FreshPinned,
            None,
            "test",
        )
        .await;
        assert_eq!(got, None);
        assert_eq!(session.coord_session_id(), None);
    }

    /// Source pin for the doors no unit test can enter (plan
    /// `2026-11-05-remote-session-end-reaches-the-target-but-cannot-end-a-real-session`
    /// Phase 4): `POST /terminals`, steward start and the invoke proxy's arm all
    /// need a live `AppHandle` to spawn, so a test cannot drive them to the
    /// post-create wiring. Instead, each door's production code (before its
    /// first `#[cfg(test)]`) must still call the shared wiring — and for the two
    /// `acquire_for_terminal` doors, AFTER their `door-scan: spawn` marker, i.e.
    /// on the success path of the real spawn. Deleting a call fails this test.
    #[test]
    fn every_create_door_still_calls_the_shared_coord_wiring() {
        let doors: &[(&str, &str, Option<&str>, &str)] = &[
            (
                "mcp/tauri_proxy.rs",
                include_str!("../../mcp/tauri_proxy.rs"),
                Some("door-scan: spawn"),
                "proxy_terminal_created(&door",
            ),
            (
                "mcp/terminals.rs",
                include_str!("../../mcp/terminals.rs"),
                Some("door-scan: spawn"),
                "coord_wiring::finish_terminal_create(",
            ),
            (
                "mcp/steward.rs",
                include_str!("../../mcp/steward.rs"),
                None,
                "coord_wiring::finish_terminal_create(",
            ),
            (
                "commands/terminal.rs",
                include_str!("../terminal.rs"),
                Some("door-scan: spawn"),
                "finish_terminal_create(",
            ),
            (
                "commands/terminal.rs (create_terminal_session_backend)",
                include_str!("../terminal.rs"),
                Some("fn create_terminal_session_backend"),
                "coord_wiring::bind_registered_coord_session(",
            ),
        ];
        for (name, src, marker, call) in doors {
            let production = src.split("#[cfg(test)]").next().unwrap_or_default();
            let from = match marker {
                Some(m) => production
                    .find(m)
                    .unwrap_or_else(|| panic!("{name}: no `{m}` marker in production code")),
                None => 0,
            };
            assert!(
                production
                    .get(from..)
                    .is_some_and(|rest| rest.contains(call)),
                "{name}: production code no longer calls `{call}`{} — the pane it \
                 creates would have no terminal_shell coord row",
                marker.map(|m| format!(" after `{m}`")).unwrap_or_default()
            );
        }
    }

    /// The arming test the proof builds against the BASE production code: it
    /// enters through `finish_terminal_create`, whose signature is unchanged,
    /// and names nothing this change added — the registry, the intent and the
    /// tenants are built inline, and the decision is made by the REAL reads
    /// against a hermetic device: machine pin A, credential slots for B and C
    /// (so multi-bound, and B admitted), and a working dir whose
    /// `.qontinui/config.yml` declares B. Before the fix the row was stamped
    /// with the pin, A.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_terminal_created_in_a_workspace_declaring_another_tenant_is_registered_under_it() {
        const MACHINE_PIN_A: Uuid = Uuid::from_u128(0xa1a1_0000_0000_4000_8000_0000_0000_00a1);
        const DECLARED_B: Uuid = Uuid::from_u128(0xb2b2_0000_0000_4000_8000_0000_0000_00b2);
        const OTHER_C: Uuid = Uuid::from_u128(0xc3c3_0000_0000_4000_8000_0000_0000_00c3);

        // The device: its own empty home (no pairing file), pinned to A,
        // holding slots for B and C. `$QONTINUI_TENANT_ID` is the workspace
        // declaration's FIRST tier and the fixture captures it but does not
        // clear it, so it is removed here; the fixture restores it on drop.
        let amb = crate::test_env::isolated_ambient();
        std::env::remove_var(crate::session::workspace_tenant::SESSION_TENANT_ENV);
        amb.write_active_tenant_id(MACHINE_PIN_A);
        for tenant in [DECLARED_B, OTHER_C] {
            crate::auth::AuthManager::new()
                .store_tenant_device_jwt(&tenant, "header.payload.signature")
                .expect("seed a tenant slot in the isolated store");
        }

        // The workspace: not a git repo, declaring B.
        let workspace = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(workspace.path().join(".qontinui")).unwrap();
        std::fs::write(
            workspace.path().join(".qontinui").join("config.yml"),
            format!("tenant: \"{DECLARED_B}\"\n"),
        )
        .unwrap();
        let working_dir = workspace.path().to_string_lossy().into_owned();

        // A registry whose coord is unreachable, so a register only queues
        // its `started` outbox row.
        let outbox_dir = tempfile::tempdir().unwrap();
        let outbox = Arc::new(
            crate::session::local_store::OutboxWriter::open(outbox_dir.path().join("outbox.jsonl"))
                .unwrap(),
        );
        let coord = crate::session::coord_sync::CoordSync::new_for_test(
            outbox,
            "http://127.0.0.1:1".into(),
            std::time::Duration::from_secs(3600),
            std::time::Duration::from_secs(3600),
        );
        let transports = crate::session::SessionTransports {
            pty: Arc::new(crate::session::ExternalTransport) as crate::session::DynTransport,
            claude_cli: Arc::new(crate::session::ExternalTransport) as crate::session::DynTransport,
            workflow: Arc::new(crate::session::ExternalTransport) as crate::session::DynTransport,
        };
        let registry = SessionRegistry::new(Uuid::new_v4(), transports, coord.clone());
        coord.attach_registry(&registry);

        let tm = TerminalManager::new();
        let session = Arc::new(crate::terminal::session::tests::make_test_session(
            Arc::new(std::sync::Mutex::new(Vec::new())),
        ));
        tm.insert_for_test("t-declared-b", session.clone());
        // A LIVE pane, so the bind runs (not the early-exit close); dead again
        // on every exit, or the fixture's `Drop` runs `close()`.
        session.set_alive_for_test(true);
        let _dead_again = scopeguard::guard(session.clone(), |s| s.set_alive_for_test(false));

        // No caller-chosen tenant: what a door builds when nobody picked one.
        let intent = Intent {
            kind: SessionKind::TerminalShell,
            purpose: "terminal in a workspace declaring B".into(),
            repo: None,
            branch: None,
            work_unit_slug: None,
            plan_slug: None,
            correlation_topic: None,
            page_id: None,
            declared_paths: vec![std::path::PathBuf::from(&working_dir)],
            share_output: false,
            redact_secrets: None,
            tenant_id: None,
        };
        let coord_id = finish_terminal_create(
            &tm,
            Some(&registry),
            None,
            "t-declared-b",
            None,
            intent,
            CoordRegistration::FreshPinned,
            Some(working_dir),
            "test",
        )
        .await
        .expect("registers");

        assert_eq!(session.coord_session_id(), Some(coord_id));
        assert_eq!(
            registry.tenant_scope_of_with(coord_id, &|_| true),
            crate::auth::TenantScope::Owned(DECLARED_B),
            "the row must be filed under the tenant its workspace declares"
        );
        assert_ne!(
            registry.tenant_scope_of_with(coord_id, &|_| true),
            crate::auth::TenantScope::Owned(MACHINE_PIN_A),
            "never the machine pin"
        );
        let started_tenant = registry
            .coord_sync()
            .outbox()
            .pending()
            .unwrap()
            .into_iter()
            .find(|r| r.session_id == coord_id && r.event_kind == "started")
            .expect("a started row for the registered session")
            .payload["intent"]["tenant_id"]
            .clone();
        assert_eq!(
            started_tenant,
            serde_json::json!(DECLARED_B.to_string()),
            "coord's create body must carry the declared tenant"
        );
    }
}

// Tests for the terminal create doors' tenant decision (plan
// `2026-11-27-terminal-sessions-are-registered-under-the-machine-pin-not-their-workspace-tenant`).
//
// Most enter at the seam the doors share (`wire_coord_session_decided`) with
// the decision INJECTED, the way `coord_register.rs` tests the AI door's
// `decided_tenant`; the decision itself is tested through
// `decide_terminal_tenant_with` with its reads injected; and the live resolver
// is exercised end to end on a hermetic device (`hermetic_device`: a pinned
// machine, seeded credential slots and a declaring workspace), as the arming
// test in `tests` does. A module of its own so it
// can be built (and removed) whole; the base-buildable arming test stays in
// `tests`.
#[cfg(test)]
mod terminal_tenant_decision_tests {
    use super::*;

    fn fixture_pane(
        tm: &TerminalManager,
        id: &str,
    ) -> Arc<crate::terminal::session::TerminalSession> {
        let session = Arc::new(crate::terminal::session::tests::make_test_session(
            Arc::new(std::sync::Mutex::new(Vec::new())),
        ));
        tm.insert_for_test(id, session.clone());
        session
    }

    // `make_test_session` is already dead, so dropping these fixtures joins
    // no threads and fires no exit hook.

    fn fixture_intent() -> Intent {
        terminal_shell_intent(Some("wiring test"), "x", None, None, None, None, None)
    }

    const PIN_A: Uuid = Uuid::from_u128(0xa0a0_0000_0000_4000_8000_0000_0000_a0a0);
    const WORKSPACE_B: Uuid = Uuid::from_u128(0xb0b0_0000_0000_4000_8000_0000_0000_b0b0);
    const CALLER_C: Uuid = Uuid::from_u128(0xc0c0_0000_0000_4000_8000_0000_0000_c0c0);

    fn injected(decided: NewSessionTenant) -> TerminalTenantDecision {
        TerminalTenantDecision {
            decided: Some(decided),
            tier: "injected",
            repo_settled: Some(true),
        }
    }

    /// The `tenant_id` of the `POST /sessions` body the drain would send for
    /// `coord`'s `Started` row — the WIRE body, not the payload: an intent with
    /// no tenant omits the key, and the drain fills a missing one from the
    /// machine pin, so a payload-level check could not see that.
    fn started_row_tenant(registry: &Arc<SessionRegistry>, coord: Uuid) -> serde_json::Value {
        let started = registry
            .coord_sync()
            .outbox()
            .pending()
            .unwrap()
            .into_iter()
            .find(|r| r.session_id == coord && r.event_kind == "started")
            .expect("a started row for the registered session");
        crate::session::coord_sync::create_body_for_test(&started)["tenant_id"].clone()
    }

    async fn register_fresh(
        fx: &test_support::RegistryFixture,
        tm: &TerminalManager,
        terminal_id: &str,
        intent: Intent,
        tenant: TerminalTenantDecision,
    ) -> Uuid {
        // A LIVE pane, so the bind path (not the early-exit close) is what
        // these tests exercise; dead again on every exit, or the fixture's
        // `Drop` runs `close()`.
        let live = fixture_pane(tm, terminal_id);
        live.set_alive_for_test(true);
        let _dead_again = scopeguard::guard(live, |s| s.set_alive_for_test(false));
        wire_coord_session_decided(
            tm,
            &fx.registry,
            terminal_id,
            intent,
            CoordRegistration::FreshPinned,
            tenant,
            None,
            None,
            "test",
        )
        .await
        .expect("registers")
        .id
    }

    /// The seam test (the arming test, which builds against base, is
    /// `a_terminal_created_in_a_workspace_declaring_another_tenant_is_registered_under_it`).
    /// A pane nobody chose a tenant for, whose workspace decided B, on a device
    /// pinned to A: its row is B's. Before the fix the registry ignored the
    /// decision and stamped the pin, A — the control pane beside it shows A is
    /// really what an undecided stamp reaches here.
    #[tokio::test]
    async fn a_pane_whose_workspace_decided_a_tenant_is_registered_under_it_not_the_pin() {
        let fx = test_support::registry();
        fx.ambient().write_active_tenant_id(PIN_A);
        let tm = TerminalManager::new();

        let coord = register_fresh(
            &fx,
            &tm,
            "t-workspace-b",
            fixture_intent(),
            injected(NewSessionTenant::Stated(WORKSPACE_B)),
        )
        .await;
        assert_eq!(
            fx.registry.tenant_scope_of_with(coord, &|_| true),
            crate::auth::TenantScope::Owned(WORKSPACE_B),
            "the row must be filed under the workspace's tenant, not the machine pin"
        );
        assert_eq!(
            started_row_tenant(&fx.registry, coord),
            serde_json::json!(WORKSPACE_B.to_string()),
            "coord's create body must carry the decided tenant"
        );

        let control = register_fresh(
            &fx,
            &tm,
            "t-control",
            fixture_intent(),
            TerminalTenantDecision::undecided("test"),
        )
        .await;
        assert_eq!(
            fx.registry.tenant_scope_of_with(control, &|_| true),
            crate::auth::TenantScope::Owned(PIN_A),
            "control: an undecided pane in this fixture is stamped with the pin"
        );
    }

    /// A decided "no tenant" — a declaration this device cannot act on
    /// (`Refused`) or an answer that could not be established (`Undetermined`)
    /// — stamps no tenant, and the registry does NOT fill the pin.
    #[tokio::test]
    async fn a_decided_no_tenant_is_never_filled_with_the_machine_pin() {
        let fx = test_support::registry();
        fx.ambient().write_active_tenant_id(PIN_A);
        let tm = TerminalManager::new();
        for (i, decided) in [NewSessionTenant::Refused, NewSessionTenant::Undetermined]
            .into_iter()
            .enumerate()
        {
            let coord = register_fresh(
                &fx,
                &tm,
                &format!("t-none-{i}"),
                fixture_intent(),
                injected(decided),
            )
            .await;
            assert_eq!(
                fx.registry.tenant_scope_of_with(coord, &|_| true),
                crate::auth::TenantScope::Unresolved,
                "{decided:?} must stamp no tenant"
            );
            let wire_tenant = started_row_tenant(&fx.registry, coord);
            assert_eq!(
                wire_tenant,
                serde_json::Value::Null,
                "{decided:?}: coord's create body names no tenant"
            );
            assert_ne!(
                wire_tenant,
                serde_json::json!(PIN_A.to_string()),
                "{decided:?}: never the machine pin"
            );
        }
    }

    /// A caller-chosen spawn tenant wins over any decision.
    #[tokio::test]
    async fn a_caller_chosen_spawn_tenant_wins_over_the_workspace_decision() {
        let fx = test_support::registry();
        fx.ambient().write_active_tenant_id(PIN_A);
        let tm = TerminalManager::new();
        let chosen = terminal_shell_intent(
            Some("wiring test"),
            "x",
            None,
            None,
            None,
            None,
            Some(CALLER_C),
        );
        for (i, decided) in [
            NewSessionTenant::Stated(WORKSPACE_B),
            NewSessionTenant::Refused,
        ]
        .into_iter()
        .enumerate()
        {
            let coord = register_fresh(
                &fx,
                &tm,
                &format!("t-chosen-{i}"),
                chosen.clone(),
                injected(decided),
            )
            .await;
            assert_eq!(
                fx.registry.tenant_scope_of_with(coord, &|_| true),
                crate::auth::TenantScope::Owned(CALLER_C)
            );
        }
        // A caller-chosen tenant is never a withheld row, whatever the decision.
        let live = fixture_pane(&tm, "t-chosen-withheld");
        live.set_alive_for_test(true);
        let _dead_again = scopeguard::guard(live, |s| s.set_alive_for_test(false));
        let wired = wire_coord_session_decided(
            &tm,
            &fx.registry,
            "t-chosen-withheld",
            chosen.clone(),
            CoordRegistration::FreshPinned,
            injected(NewSessionTenant::Refused),
            None,
            None,
            "test",
        )
        .await
        .expect("registers");
        assert!(!wired.withheld, "a caller-chosen tenant is not withheld");
    }

    /// `withheld` names a FRESH create coord will refuse: a fresh Refused or
    /// Undetermined create is withheld, an Undetermined resume of a persisted
    /// row (which coord may still hold) is not, and a Refused resume that
    /// registers fresh is.
    #[tokio::test]
    async fn withheld_names_only_a_fresh_create_coord_will_refuse() {
        let fx = test_support::registry();
        let tm = TerminalManager::new();
        for (i, decided) in [NewSessionTenant::Refused, NewSessionTenant::Undetermined]
            .into_iter()
            .enumerate()
        {
            let terminal_id = format!("t-withheld-{i}");
            let live = fixture_pane(&tm, &terminal_id);
            live.set_alive_for_test(true);
            let _dead_again = scopeguard::guard(live, |s| s.set_alive_for_test(false));
            let wired = wire_coord_session_decided(
                &tm,
                &fx.registry,
                &terminal_id,
                fixture_intent(),
                CoordRegistration::FreshPinned,
                injected(decided),
                None,
                None,
                "test",
            )
            .await
            .expect("registers");
            assert!(wired.withheld, "{decided:?}: a fresh create is withheld");
        }
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(PaneSessionStore::open(dir.path().join("panes.json")).unwrap());
        for (decided, title, withheld) in [
            (NewSessionTenant::Undetermined, "undetermined resume", false),
            (NewSessionTenant::Refused, "refused resume", true),
        ] {
            let key = PaneKey::from_create_in_window("default", title, "", "main");
            store.put(&key, Uuid::new_v4());
            let terminal_id = format!("t-{title}");
            let live = fixture_pane(&tm, &terminal_id);
            live.set_alive_for_test(true);
            let _dead_again = scopeguard::guard(live, |s| s.set_alive_for_test(false));
            let wired = wire_coord_session_decided(
                &tm,
                &fx.registry,
                &terminal_id,
                fixture_intent(),
                CoordRegistration::PaneKeyed {
                    pane_store: store.clone(),
                    pane_key: key.clone(),
                },
                injected(decided),
                None,
                None,
                "test",
            )
            .await
            .expect("registers");
            assert_eq!(wired.withheld, withheld, "{decided:?} resume");
        }
    }

    /// The steward's shape — no working dir, no caller tenant — through the
    /// whole post-create seam: nothing is read, nothing is decided, and the
    /// pane keeps today's stamp, the pin.
    #[tokio::test]
    async fn a_door_with_no_working_dir_keeps_the_machine_pin() {
        let fx = test_support::registry();
        fx.ambient().write_active_tenant_id(PIN_A);
        let tm = TerminalManager::new();
        let session = fixture_pane(&tm, "t-steward");
        session.set_alive_for_test(true);
        let _dead_again = scopeguard::guard(session.clone(), |s| s.set_alive_for_test(false));
        let coord = finish_terminal_create(
            &tm,
            Some(&fx.registry),
            None,
            "t-steward",
            None,
            fixture_intent(),
            CoordRegistration::FreshPinned,
            None,
            "test",
        )
        .await
        .expect("registers");
        assert_eq!(session.coord_session_id(), Some(coord));
        assert_eq!(
            fx.registry.tenant_scope_of_with(coord, &|_| true),
            crate::auth::TenantScope::Owned(PIN_A)
        );
    }

    /// Build a pane-keyed `wire_coord_session` call for `key` on a new pane.
    async fn resume_pane(
        fx: &test_support::RegistryFixture,
        tm: &TerminalManager,
        store: &Arc<PaneSessionStore>,
        key: &PaneKey,
        terminal_id: &str,
        tenant: TerminalTenantDecision,
    ) -> Uuid {
        // A LIVE pane, so the bind path (not the early-exit close) is what
        // these tests exercise; dead again on every exit, or the fixture's
        // `Drop` runs `close()`.
        let live = fixture_pane(tm, terminal_id);
        live.set_alive_for_test(true);
        let _dead_again = scopeguard::guard(live, |s| s.set_alive_for_test(false));
        wire_coord_session_decided(
            tm,
            &fx.registry,
            terminal_id,
            fixture_intent(),
            CoordRegistration::PaneKeyed {
                pane_store: store.clone(),
                pane_key: key.clone(),
            },
            tenant,
            None,
            None,
            "test",
        )
        .await
        .expect("registers")
        .id
    }

    /// The pane-store resume follows the decision too. Coord is unreachable in
    /// this fixture, so an UNDECIDED resume re-activates the persisted row
    /// optimistically (today's behaviour). A `Refused` decision — a standing
    /// answer — must not re-activate it at all (the row was filed under a
    /// tenant this session was not decided to be): a fresh row with no tenant
    /// replaces it, and the pane key moves to it.
    #[tokio::test]
    async fn a_pane_keyed_resume_under_a_refused_tenant_moves_the_key_to_a_fresh_row() {
        let fx = test_support::registry();
        fx.ambient().write_active_tenant_id(PIN_A);
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(PaneSessionStore::open(dir.path().join("panes.json")).unwrap());
        let tm = TerminalManager::new();

        // Control: undecided resumes the persisted row.
        let kept_key = PaneKey::from_create_in_window("default", "kept", "", "main");
        let kept_prior = Uuid::new_v4();
        store.put(&kept_key, kept_prior);
        let kept = resume_pane(
            &fx,
            &tm,
            &store,
            &kept_key,
            "t-kept",
            TerminalTenantDecision::undecided("test"),
        )
        .await;
        assert_eq!(
            kept, kept_prior,
            "control: an undecided resume keeps its row"
        );

        let key = PaneKey::from_create_in_window("default", "refused", "", "main");
        let prior = Uuid::new_v4();
        store.put(&key, prior);
        let coord = resume_pane(
            &fx,
            &tm,
            &store,
            &key,
            "t-refused",
            injected(NewSessionTenant::Refused),
        )
        .await;
        assert_ne!(coord, prior, "the persisted row is not re-activated");
        assert!(
            fx.registry.describe_by_id(prior).is_err(),
            "the persisted row is not resumed into the registry"
        );
        assert_eq!(
            store.get(&key),
            Some(coord),
            "the pane key moves to the fresh row"
        );
        assert_eq!(
            fx.registry.tenant_scope_of_with(coord, &|_| true),
            crate::auth::TenantScope::Unresolved,
            "the fresh row carries no tenant, never the pin"
        );
    }

    /// A transient `Undetermined` (a timeout, an unsettled repo, a door that
    /// could not wait) is NOT a standing answer, so it never mints a duplicate
    /// row: the persisted row is resumed optimistically without the probe (as
    /// when coord is unreachable), stamped with NO tenant (never the pin), and
    /// the pane key keeps naming it.
    #[tokio::test]
    async fn a_pane_keyed_resume_under_an_undetermined_tenant_resumes_its_row_without_a_duplicate()
    {
        let fx = test_support::registry();
        fx.ambient().write_active_tenant_id(PIN_A);
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(PaneSessionStore::open(dir.path().join("panes.json")).unwrap());
        let tm = TerminalManager::new();
        let key = PaneKey::from_create_in_window("default", "undetermined", "", "main");
        let prior = Uuid::new_v4();
        store.put(&key, prior);

        let coord = resume_pane(
            &fx,
            &tm,
            &store,
            &key,
            "t-undetermined",
            injected(NewSessionTenant::Undetermined),
        )
        .await;
        assert_eq!(coord, prior, "the persisted row is resumed, not duplicated");
        assert!(fx.registry.describe_by_id(prior).is_ok());
        assert_eq!(
            fx.registry.tenant_scope_of_with(prior, &|_| true),
            crate::auth::TenantScope::Unresolved,
            "the resumed row carries no tenant, never the pin"
        );
        assert_eq!(store.get(&key), Some(prior), "the pane key keeps the row");
    }

    fn answer(
        tenant: NewSessionTenant,
        repo_settled: bool,
        tier: &'static str,
        machine_row: bool,
    ) -> NewSessionTenantAnswer {
        NewSessionTenantAnswer {
            tenant,
            repo_settled,
            tier,
            machine_row,
        }
    }

    /// A future that fails the test if it is ever polled — a read that must
    /// not happen.
    fn must_not_poll<T: 'static>(
        what: &'static str,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = T> + Send>> {
        Box::pin(std::future::poll_fn(move |_| -> std::task::Poll<T> {
            panic!("{what}")
        }))
    }

    /// `decide_terminal_tenant_with` with a read that must never happen.
    async fn decide_without_reading(
        spawn_tenant: Option<Uuid>,
        working_dir: Option<&str>,
        multi_bound: bool,
    ) -> TerminalTenantDecision {
        decide_terminal_tenant_with(
            spawn_tenant,
            working_dir,
            async move { multi_bound },
            |_| must_not_poll("no workspace read may happen here"),
            TERMINAL_TENANT_BUDGET,
        )
        .await
    }

    /// The arms that read nothing: a caller-chosen tenant (the credential store
    /// is not even asked), no working dir (the steward), and a single-bound
    /// device, which keeps today's stamp.
    #[tokio::test]
    async fn the_decision_reads_nothing_for_a_chosen_tenant_no_working_dir_or_one_binding() {
        let chosen = decide_terminal_tenant_with(
            Some(CALLER_C),
            Some("/w"),
            must_not_poll("a caller-chosen tenant must not read the credential store"),
            |_| must_not_poll("a caller-chosen tenant must not read the workspace"),
            TERMINAL_TENANT_BUDGET,
        )
        .await;
        assert_eq!(chosen, TerminalTenantDecision::undecided("caller_chosen"));

        for blank in [None, Some(""), Some("   ")] {
            assert_eq!(
                decide_without_reading(None, blank, true).await,
                TerminalTenantDecision::undecided("no_working_dir"),
                "{blank:?}"
            );
        }
        assert_eq!(
            decide_without_reading(None, Some("/w"), false).await,
            TerminalTenantDecision::undecided("skipped_single_bound")
        );
    }

    /// A multi-bound device reads the workspace and records the resolver's
    /// answer with its row label — except an answer the repo did not settle,
    /// which fell through to the machine rows and is UNKNOWN here.
    #[tokio::test]
    async fn a_multi_bound_decision_records_the_answer_unless_the_repo_did_not_settle() {
        let decide = |a: NewSessionTenantAnswer| async move {
            decide_terminal_tenant_with(
                None,
                Some("/w/repo"),
                async { true },
                move |dir| {
                    assert_eq!(
                        dir,
                        PathBuf::from("/w/repo"),
                        "the door's working dir is read"
                    );
                    async move { a }
                },
                TERMINAL_TENANT_BUDGET,
            )
            .await
        };
        assert_eq!(
            decide(answer(
                NewSessionTenant::Stated(WORKSPACE_B),
                true,
                "repo",
                false
            ))
            .await,
            TerminalTenantDecision {
                decided: Some(NewSessionTenant::Stated(WORKSPACE_B)),
                tier: "repo",
                repo_settled: Some(true),
            }
        );
        assert_eq!(
            decide(answer(NewSessionTenant::Refused, true, "refused", false)).await,
            TerminalTenantDecision {
                decided: Some(NewSessionTenant::Refused),
                tier: "refused",
                repo_settled: Some(true),
            }
        );
        // Unsettled: the machine row (A) the resolver fell through to is NOT
        // recorded.
        assert_eq!(
            decide(answer(
                NewSessionTenant::Stated(PIN_A),
                false,
                "live_pin",
                true
            ))
            .await,
            TerminalTenantDecision {
                decided: Some(NewSessionTenant::Undetermined),
                tier: "unsettled",
                repo_settled: Some(false),
            }
        );
        // A workspace DECLARATION outranks the repo row, so an unsettled repo
        // read cannot have changed it: it stands.
        assert_eq!(
            decide(answer(
                NewSessionTenant::Stated(WORKSPACE_B),
                false,
                "declared",
                false
            ))
            .await,
            TerminalTenantDecision {
                decided: Some(NewSessionTenant::Stated(WORKSPACE_B)),
                tier: "declared",
                repo_settled: Some(false),
            }
        );
    }

    /// The re-decision loop posts only a decided tenant, retries only the
    /// transient answer, and stops on every standing or undecided one, so it
    /// never substitutes the machine pin for a withheld decision.
    #[test]
    fn redecision_step_posts_a_stated_tenant_and_retries_only_undetermined() {
        let t = Uuid::parse_str("55555555-5555-4555-8555-555555555555").unwrap();
        let d = |decided| TerminalTenantDecision {
            decided,
            tier: "repo",
            repo_settled: Some(true),
        };
        assert_eq!(
            redecision_step(d(Some(NewSessionTenant::Stated(t)))),
            Redecision::Post(t)
        );
        assert_eq!(
            redecision_step(d(Some(NewSessionTenant::Undetermined))),
            Redecision::Retry
        );
        assert_eq!(
            redecision_step(d(Some(NewSessionTenant::Refused))),
            Redecision::Stop
        );
        assert_eq!(
            redecision_step(d(Some(NewSessionTenant::Unstated))),
            Redecision::Stop
        );
        assert_eq!(redecision_step(d(None)), Redecision::Stop);
        // Bounded: the delays sum to under an hour, and each re-read waits
        // longer than the create's own budget.
        let total: Duration = TENANT_REDECISION_BACKOFF.iter().sum();
        assert!(total < Duration::from_secs(3600));
        assert!(TENANT_REDECISION_BUDGET > TERMINAL_TENANT_BUDGET);
    }

    /// No withheld row, refused or merely undecided, gets the push credential
    /// helper at create; a row with a tenant and a working dir does.
    #[test]
    fn a_withheld_row_gets_no_credential_helper_at_create() {
        let row = |withheld, redecide| {
            Some(WiredRow {
                id: Uuid::nil(),
                closed: false,
                withheld,
                redecide,
            })
        };
        let dir = || Some("/w".to_string());
        assert_eq!(
            helper_install_at_create(row(false, false), dir()),
            Some(("/w".to_string(), Uuid::nil()))
        );
        assert_eq!(helper_install_at_create(row(true, true), dir()), None);
        assert_eq!(helper_install_at_create(row(true, false), dir()), None);
        assert_eq!(helper_install_at_create(row(false, false), None), None);
        assert_eq!(helper_install_at_create(None, dir()), None);
    }

    /// A decision that outlasts the budget is `Undetermined` — never the pin —
    /// and costs the create exactly the budget.
    #[tokio::test(start_paused = true)]
    async fn a_decision_that_outlasts_the_budget_is_undetermined() {
        let started = tokio::time::Instant::now();
        let decision = decide_terminal_tenant_with(
            None,
            Some("/w/cold-repo"),
            async { true },
            |_| std::future::pending::<NewSessionTenantAnswer>(),
            TERMINAL_TENANT_BUDGET,
        )
        .await;
        assert_eq!(
            decision,
            TerminalTenantDecision {
                decided: Some(NewSessionTenant::Undetermined),
                tier: "timeout",
                repo_settled: None,
            }
        );
        assert_eq!(started.elapsed(), TERMINAL_TENANT_BUDGET);
        assert_eq!(TERMINAL_TENANT_BUDGET, Duration::from_secs(3));

        // The budget bounds the WORKSPACE READ only: a credential-store probe
        // slower than the whole budget that answers single-bound still keeps
        // today's stamp — a single-bound device never stamps `Undetermined`.
        let started = tokio::time::Instant::now();
        let decision = decide_terminal_tenant_with(
            None,
            Some("/w/slow-store"),
            async {
                tokio::time::sleep(TERMINAL_TENANT_BUDGET * 4).await;
                false
            },
            |_| must_not_poll("a single-bound device never reads the workspace"),
            TERMINAL_TENANT_BUDGET,
        )
        .await;
        assert_eq!(
            decision,
            TerminalTenantDecision::undecided("skipped_single_bound")
        );
        assert_eq!(started.elapsed(), TERMINAL_TENANT_BUDGET * 4);
    }

    /// A hermetic device: its own empty home with `$QONTINUI_TENANT_ID`
    /// removed (the fixture restores it on drop), the machine pinned to `pin`,
    /// one credential slot per tenant in `slots`, and a working dir that is not
    /// a git repo whose `.qontinui/config.yml` declares `declared`.
    fn hermetic_device(
        pin: Uuid,
        slots: &[Uuid],
        declared: Uuid,
    ) -> (crate::test_env::IsolatedAmbient, tempfile::TempDir) {
        let amb = crate::test_env::isolated_ambient();
        std::env::remove_var(crate::session::workspace_tenant::SESSION_TENANT_ENV);
        amb.write_active_tenant_id(pin);
        for tenant in slots {
            crate::auth::AuthManager::new()
                .store_tenant_device_jwt(tenant, "header.payload.signature")
                .expect("seed a tenant slot in the isolated store");
        }
        let workspace = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(workspace.path().join(".qontinui")).unwrap();
        std::fs::write(
            workspace.path().join(".qontinui").join("config.yml"),
            format!("tenant: \"{declared}\"\n"),
        )
        .unwrap();
        (amb, workspace)
    }

    /// The synchronous backend door's bridge, with the REAL reads on a
    /// multi-thread runtime (the door's own): machine pin A, slots for B and C,
    /// a workspace declaring B — it decides B, as the async doors do.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn the_backend_bridge_decides_the_tenant_its_workspace_declares() {
        let (_amb, workspace) = hermetic_device(PIN_A, &[WORKSPACE_B, CALLER_C], WORKSPACE_B);
        let working_dir = workspace.path().to_string_lossy().into_owned();
        let decision = decide_terminal_tenant_blocking(None, Some(&working_dir));
        assert_eq!(
            decision.decided,
            Some(NewSessionTenant::Stated(WORKSPACE_B))
        );
        assert_eq!(decision.tier, "declared");
    }

    /// The same bridge on a CURRENT-THREAD runtime, which it cannot block on:
    /// a multi-bound device is `Undetermined` (`cannot_wait`), never the pin;
    /// a single-bound device keeps today's stamp without reading anything; and
    /// the read-free arms decide themselves.
    #[tokio::test]
    async fn the_backend_bridge_on_a_current_thread_runtime_cannot_wait_and_never_takes_the_pin() {
        {
            let (_amb, workspace) = hermetic_device(PIN_A, &[WORKSPACE_B, CALLER_C], WORKSPACE_B);
            let working_dir = workspace.path().to_string_lossy().into_owned();
            assert_eq!(
                decide_terminal_tenant_blocking(None, Some(&working_dir)),
                TerminalTenantDecision {
                    decided: Some(NewSessionTenant::Undetermined),
                    tier: "cannot_wait",
                    repo_settled: None,
                }
            );
        }
        {
            let (_amb, workspace) = hermetic_device(PIN_A, &[WORKSPACE_B], WORKSPACE_B);
            let working_dir = workspace.path().to_string_lossy().into_owned();
            assert_eq!(
                decide_terminal_tenant_blocking(None, Some(&working_dir)),
                TerminalTenantDecision::undecided("skipped_single_bound")
            );
        }
        assert_eq!(
            decide_terminal_tenant_blocking(Some(CALLER_C), Some("/w")),
            TerminalTenantDecision::undecided("caller_chosen")
        );
        assert_eq!(
            decide_terminal_tenant_blocking(None, None),
            TerminalTenantDecision::undecided("no_working_dir")
        );
    }

    /// A receiver the caller subscribed BEFORE a wait is the one the output
    /// pipe keeps: the pipe holds it (one receiver left on the channel), rather
    /// than dropping it and subscribing afresh at the bind.
    #[tokio::test]
    async fn the_bind_pipes_a_pre_subscribed_output_receiver() {
        let fx = test_support::registry();
        let tm = TerminalManager::new();
        let session = fixture_pane(&tm, "t-early");
        let coord = fx
            .registry
            .register_external_with_lineage(fixture_intent(), None, None)
            .expect("registers");
        let (early_tx, early_rx) = tokio::sync::broadcast::channel::<String>(8);
        bind_registered_coord_session_with_output(
            &tm,
            &fx.registry,
            "t-early",
            coord,
            Some(early_rx),
            None,
            "test",
        );
        assert_eq!(session.coord_session_id(), Some(coord));
        assert_eq!(
            early_tx.receiver_count(),
            1,
            "the output pipe must hold the pre-subscribed receiver"
        );
    }

    /// A pane whose process exited while the create waited (the tenant
    /// decision) was not bound when its waiter ran, so no exit hook will close
    /// its row: the wiring closes it. A live pane's row stays active.
    #[tokio::test]
    async fn a_pane_that_exited_before_its_bind_gets_its_row_closed() {
        let fx = test_support::registry();
        let tm = TerminalManager::new();
        // `make_test_session` panes are already dead.
        fixture_pane(&tm, "t-exited-early");
        let exited = wire_coord_session_decided(
            &tm,
            &fx.registry,
            "t-exited-early",
            fixture_intent(),
            CoordRegistration::FreshPinned,
            TerminalTenantDecision::undecided("test"),
            None,
            None,
            "test",
        )
        .await
        .expect("registers")
        .id;
        assert_eq!(
            fx.registry.describe_by_id(exited).unwrap().state,
            crate::session::SessionState::Closed,
            "a pane that exited before the bind must not leave an active row"
        );

        let live = fixture_pane(&tm, "t-live");
        live.set_alive_for_test(true);
        // Back to dead on every exit, a failed assertion included, or the
        // fixture's `Drop` runs `close()`.
        let _dead_on_drop = scopeguard::guard(live.clone(), |s| s.set_alive_for_test(false));
        let active = wire_coord_session_decided(
            &tm,
            &fx.registry,
            "t-live",
            fixture_intent(),
            CoordRegistration::FreshPinned,
            TerminalTenantDecision::undecided("test"),
            None,
            None,
            "test",
        )
        .await
        .expect("registers")
        .id;
        assert_eq!(
            fx.registry.describe_by_id(active).unwrap().state,
            crate::session::SessionState::Active
        );
    }

    /// Everything a pre-subscribed receiver holds is moved into a receiver
    /// whose sender is gone: a pipe reading it sees the output, then `Closed`.
    #[tokio::test]
    async fn an_exited_panes_buffered_output_is_drained_into_a_closing_channel() {
        let (tx, mut early) = tokio::sync::broadcast::channel::<String>(8);
        for chunk in ["YQ==", "Yg==", "Yw=="] {
            tx.send(chunk.to_string()).unwrap();
        }
        let mut drained = drain_pane_output(&mut early);
        for chunk in ["YQ==", "Yg==", "Yw=="] {
            assert_eq!(drained.recv().await.unwrap(), chunk);
        }
        assert!(matches!(
            drained.recv().await,
            Err(tokio::sync::broadcast::error::RecvError::Closed)
        ));
    }

    /// A pane that exited during the wait with output still buffered on its
    /// pre-subscribed receiver: the receiver is drained (nothing is left on
    /// it), the drain pipe ends within its budget, and the row still closes.
    #[tokio::test]
    async fn an_exited_pane_with_buffered_output_is_drained_and_its_row_closed() {
        let fx = test_support::registry();
        let tm = TerminalManager::new();
        fixture_pane(&tm, "t-exit-with-output");
        let (tx, early) = tokio::sync::broadcast::channel::<String>(8);
        tx.send("ZXhpdCAx".to_string()).unwrap();
        let started = std::time::Instant::now();
        let coord = wire_coord_session_decided(
            &tm,
            &fx.registry,
            "t-exit-with-output",
            fixture_intent(),
            CoordRegistration::FreshPinned,
            TerminalTenantDecision::undecided("test"),
            Some(early),
            None,
            "test",
        )
        .await
        .expect("registers")
        .id;
        assert!(
            started.elapsed() < std::time::Duration::from_secs(30),
            "a loose bound only, not a timing claim about the drain"
        );
        assert_eq!(
            tx.receiver_count(),
            0,
            "the drained receiver is not left on the pane"
        );
        assert_eq!(
            fx.registry.describe_by_id(coord).unwrap().state,
            crate::session::SessionState::Closed
        );
    }

    /// The drain of an exited pane's buffered output ends ON ITS OWN (the pipe
    /// reads the drained chunks, then `Closed`) or at the budget's abort; which
    /// one depends on how fast the box flushes, so only the outcomes that do
    /// not are asserted: a drain ran, it consumed the pane's receiver, and the
    /// row is closed.
    #[tokio::test]
    async fn an_exited_panes_drain_consumes_its_output_and_closes_the_row() {
        let fx = test_support::registry();
        let coord = fx
            .registry
            .register_external_with_lineage(fixture_intent(), None, None)
            .expect("registers");
        let (tx, early) = tokio::sync::broadcast::channel::<String>(8);
        tx.send("ZXhpdCAx".to_string()).unwrap();
        let drain =
            close_unbound_pane(&fx.registry, "t-drained", coord, false, Some(early), "test").await;
        assert!(drain.is_some(), "a drain ran for the buffered output");
        assert_eq!(tx.receiver_count(), 0, "the pane's receiver was drained");
        assert_eq!(
            fx.registry.describe_by_id(coord).unwrap().state,
            crate::session::SessionState::Closed
        );
        let nothing =
            close_unbound_pane(&fx.registry, "t-drained", coord, false, None, "test").await;
        assert_eq!(nothing, None, "no output, no drain");
    }

    /// What a pane's session declares while "Share terminal output" is off. Set
    /// here and not through the settings, which other tests of this process
    /// share; `intent_sharing_follows_the_setting` covers that half.
    fn private_intent() -> Intent {
        let mut intent = fixture_intent();
        intent.share_output = false;
        intent
    }

    /// A running pane whose session does not share its output gets no output
    /// pipe. The control with sharing on is
    /// `the_bind_pipes_a_pre_subscribed_output_receiver`.
    #[tokio::test]
    async fn a_pane_opened_with_sharing_off_gets_no_output_pipe() {
        let fx = test_support::registry();
        let tm = TerminalManager::new();
        let session = fixture_pane(&tm, "t-private");
        let coord = fx
            .registry
            .register_external_with_lineage(private_intent(), None, None)
            .expect("registers");
        let (output, early) = tokio::sync::broadcast::channel::<String>(8);
        bind_registered_coord_session_with_output(
            &tm,
            &fx.registry,
            "t-private",
            coord,
            Some(early),
            None,
            "test",
        );
        assert_eq!(
            session.coord_session_id(),
            Some(coord),
            "bound all the same"
        );
        assert_eq!(output.receiver_count(), 0, "pipes reading its output");
    }

    /// The other door: a pane that exited during its create. The control with
    /// sharing on is `an_exited_panes_drain_consumes_its_output_and_closes_the_row`.
    #[tokio::test]
    async fn an_exited_pane_opened_with_sharing_off_is_not_drained() {
        let fx = test_support::registry();
        let coord = fx
            .registry
            .register_external_with_lineage(private_intent(), None, None)
            .expect("registers");
        let (output, early) = tokio::sync::broadcast::channel::<String>(8);
        output.send("ZXhpdCAx".to_string()).unwrap();
        let drain =
            close_unbound_pane(&fx.registry, "t-private", coord, false, Some(early), "test").await;
        assert_eq!(drain, None, "no pipe read its output");
        assert_eq!(
            fx.registry.describe_by_id(coord).unwrap().state,
            crate::session::SessionState::Closed,
            "its row is closed all the same"
        );
    }

    /// A pane CLOSED (removed from the map) during the create's waits is never
    /// bound, so nothing would close its row: the wiring closes it and does
    /// not persist its id under the pane key.
    #[tokio::test]
    async fn a_pane_closed_before_its_bind_gets_its_row_closed_and_not_persisted() {
        let fx = test_support::registry();
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(PaneSessionStore::open(dir.path().join("panes.json")).unwrap());
        let key = PaneKey::from_create_in_window("default", "closed early", "", "main");
        let tm = TerminalManager::new();
        // No pane is inserted for this id: it was closed before the bind.
        let coord = wire_coord_session_decided(
            &tm,
            &fx.registry,
            "t-closed-early",
            fixture_intent(),
            CoordRegistration::PaneKeyed {
                pane_store: store.clone(),
                pane_key: key.clone(),
            },
            TerminalTenantDecision::undecided("test"),
            None,
            None,
            "test",
        )
        .await
        .expect("registers")
        .id;
        assert_eq!(
            fx.registry.describe_by_id(coord).unwrap().state,
            crate::session::SessionState::Closed,
            "a pane closed before the bind must not leave an active row"
        );
        assert_eq!(
            store.get(&key),
            None,
            "its id is not persisted under the pane key"
        );
    }

    /// A row closed during the wiring (the pane exited during create) is not
    /// reported as the pane's coord session: `finish_terminal_create` answers
    /// `None` and sets nothing up for it, while the row itself is closed.
    #[tokio::test]
    async fn finish_terminal_create_reports_no_session_for_a_row_closed_during_create() {
        let fx = test_support::registry();
        let tm = TerminalManager::new();
        // `make_test_session` panes are already dead.
        fixture_pane(&tm, "t-dead-at-create");
        let got = finish_terminal_create(
            &tm,
            Some(&fx.registry),
            None,
            "t-dead-at-create",
            None,
            fixture_intent(),
            CoordRegistration::FreshPinned,
            None,
            "test",
        )
        .await;
        assert_eq!(got, None, "a closed row is not the pane's coord session");
        let rows = fx.registry.snapshot();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].state, crate::session::SessionState::Closed);
    }

    /// A workspace DECLARATION decides without waiting for the repo read: on
    /// the hermetic multi-bound device, `$QONTINUI_TENANT_ID` declares B for a
    /// working dir that does not exist yet (a repo read of it would be a
    /// TRANSIENT unknown, so `repo_settled` would read `false`). The decision
    /// is B, and settled — the repo was never read.
    #[tokio::test]
    async fn a_declaration_decides_without_waiting_for_the_repo_read() {
        let (_amb, workspace) = hermetic_device(PIN_A, &[WORKSPACE_B, CALLER_C], WORKSPACE_B);
        std::env::set_var(
            crate::session::workspace_tenant::SESSION_TENANT_ENV,
            WORKSPACE_B.to_string(),
        );
        let not_yet = workspace.path().join("not-materialised-yet");
        let working_dir = not_yet.to_string_lossy().into_owned();
        let decision = decide_terminal_tenant(None, Some(&working_dir)).await;
        assert_eq!(
            decision,
            TerminalTenantDecision {
                decided: Some(NewSessionTenant::Stated(WORKSPACE_B)),
                tier: "declared",
                repo_settled: Some(true),
            }
        );
    }
}

/// Source pins for the create doors' ordering. Kept out of
/// the removable tenant-decision test module because they read source text with `include_str!`
/// and name nothing this change added, so they build against any tree.
#[cfg(test)]
mod tenant_decision_source_pins {
    /// Source pin for the order inside `finish_terminal_create`: the pane's
    /// output is subscribed BEFORE the tenant decision's wait, and that
    /// receiver is what reaches the bind.
    #[test]
    fn finish_terminal_create_subscribes_the_output_before_it_decides() {
        let src = include_str!("coord_wiring.rs");
        let production = src.split("#[cfg(test)]").next().unwrap_or_default();
        let body = production
            .split("pub(crate) async fn finish_terminal_create(")
            .nth(1)
            .expect("finish_terminal_create in production code");
        let subscribe = body
            .find(".subscribe_output()")
            .expect("finish_terminal_create subscribes the pane's output");
        let decide = body
            .find("decide_terminal_tenant(intent.tenant_id")
            .expect("finish_terminal_create decides the tenant");
        assert!(
            subscribe < decide,
            "the output is subscribed before the decision"
        );
        assert!(
            body.get(decide..)
                .is_some_and(|rest| rest.contains("early_output,")),
            "the pre-subscribed receiver reaches the wiring"
        );
    }

    /// Source pin for the backend door, which needs a live `AppHandle` to
    /// spawn: its production code must decide through the blocking bridge
    /// BEFORE the spawn (a wait after it would drop the pane's first output
    /// from the coord pipe) and hand that decision to the registration.
    #[test]
    fn the_backend_door_registers_under_its_decided_tenant() {
        let src = include_str!("../terminal.rs");
        let production = src.split("#[cfg(test)]").next().unwrap_or_default();
        let body = production
            .split("fn create_terminal_session_backend")
            .nth(1)
            .expect("create_terminal_session_backend in production code");
        let decide = body
            .find("coord_wiring::decide_terminal_tenant_blocking(None, Some(working_dir.as_str()))")
            .expect("the backend door decides its tenant from its working_dir");
        let spawn = body
            .find("terminal_manager.create(")
            .expect("the backend door spawns");
        let register = body
            .find("register_external_with_lineage_decided(")
            .expect("the backend door registers under a decision");
        assert!(decide < spawn, "the decision is made before the spawn");
        assert!(spawn < register, "the spawn precedes the registration");
        // The registration's own argument list — no nested parentheses — and
        // nothing past it.
        let register_args = body
            .get(register..)
            .and_then(|rest| rest.split(')').next())
            .unwrap_or_default();
        assert!(
            register_args.contains("tenant.decided,"),
            "the backend door hands its decision to the registration: {register_args}"
        );
    }
}
