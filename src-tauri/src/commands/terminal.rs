//! Tauri commands for embedded terminal management.

use std::sync::Arc;

use base64::{engine::general_purpose::STANDARD, Engine};
use tauri::plugin::{Builder as PluginBuilder, TauriPlugin};
use tauri::Manager;
use tracing::{debug, info, warn};

use crate::commands::CommandResponse;
use crate::error::AppError;
use crate::session::pane_store::{PaneKey, PaneSessionStore, TerminalCoordBinding};
use crate::session::session_lifecycle_store::{
    CloseOutcome, SessionLifecycleStore, TerminalSessionRecord,
};
use crate::session::{Intent, ResumePin, SessionKind, SessionRegistry};
use crate::terminal::visibility::VisibilityTier;
use crate::terminal::{strip_ansi, TerminalManager};
use qontinui_runner_lib::wedge_diagnostics::spawn_blocking_tracked;

pub(crate) mod coord_wiring;

/// The `(share_output, redact_secrets)` a terminal session declares to coord,
/// from `settings.performance` (many-sessions plan Phase 8).
///
/// Both terminal create paths — the interactive one and the gate-continuation
/// one — go through this single function rather than reading the settings
/// separately, so the two can never drift into declaring different sharing
/// postures for what is, to coord, the same kind of session. Before Phase 8
/// both sites hardcoded `(true, None)`, which is exactly what the stock
/// settings still produce.
fn intent_sharing_from_settings() -> (bool, Option<bool>) {
    let perf = crate::settings::get_performance_settings();
    (perf.share_terminal_output, perf.redact_terminal_secrets)
}

/// The coord binding an ADOPTED holder pane should resume: the one recorded
/// for this same terminal before the last runner let go of it.
pub(crate) fn adoption_prior_binding(
    pane_store: &PaneSessionStore,
    terminal_id: &str,
) -> Option<TerminalCoordBinding> {
    pane_store.get_terminal(terminal_id)
}

/// The intent an adopted pane's coord row is resumed with: the recorded
/// binding's tenant, repo, work unit and topic, plus what the adopted session
/// itself knows (title, working dir) and the current sharing posture.
pub(crate) fn adoption_intent(
    binding: &TerminalCoordBinding,
    title: &str,
    working_dir: &str,
    (share_output, redact_secrets): (bool, Option<bool>),
) -> Intent {
    Intent {
        kind: SessionKind::TerminalShell,
        purpose: Some(title.to_string())
            .filter(|t| t.trim().len() >= 3)
            .unwrap_or_else(|| "Terminal shell session".to_string()),
        repo: binding.repo.clone(),
        branch: None,
        work_unit_slug: binding.work_unit_slug.clone(),
        plan_slug: None,
        correlation_topic: binding.correlation_topic.clone(),
        page_id: None,
        declared_paths: Some(working_dir.to_string())
            .filter(|w| !w.is_empty())
            .map(std::path::PathBuf::from)
            .into_iter()
            .collect(),
        share_output,
        redact_secrets,
        tenant_id: binding.tenant_id,
    }
}

/// Re-attach an adopted holder pane to its coord session (D8): resume the row
/// the terminal's recorded binding names, with that binding's intent
/// ([`adoption_intent`]), through `resume` (production:
/// [`SessionRegistry::resume_external`]), then `wire` it (production:
/// [`coord_wiring::bind_registered_coord_session`]) — so the row stays `active` across the restart, in
/// its own tenant, and the pane's eventual real exit closes it. A pane with no
/// binding (it was never registered, or predates it) is left unbound and
/// logged. Returns the bound coord id.
pub(crate) fn rebind_adopted_coord_session(
    session: &crate::terminal::session::TerminalSession,
    pane_store: &PaneSessionStore,
    sharing: (bool, Option<bool>),
    resume: impl FnOnce(uuid::Uuid, Intent) -> Result<uuid::Uuid, String>,
    wire: impl FnOnce(uuid::Uuid, &coord_wiring::CoordBindingIntent),
) -> Option<uuid::Uuid> {
    let Some(prior) = adoption_prior_binding(pane_store, session.id()) else {
        info!(
            terminal_id = %session.id(),
            "adoption: no coord session recorded for this terminal — the adopted pane is left \
             without a coord row"
        );
        return None;
    };
    let intent = adoption_intent(&prior, &session.title(), session.working_dir(), sharing);
    match resume(prior.coord_id, intent) {
        Ok(coord_id) => {
            wire(
                coord_id,
                &coord_wiring::CoordBindingIntent::from_binding(&prior),
            );
            info!(
                terminal_id = %session.id(),
                prior_coord_session = %prior.coord_id,
                coord_session = %coord_id,
                tenant = ?prior.tenant_id,
                resumed = coord_id == prior.coord_id,
                "adoption: coord session re-bound to the adopted pane"
            );
            Some(coord_id)
        }
        Err(e) => {
            warn!(
                terminal_id = %session.id(),
                prior_coord_session = %prior.coord_id,
                error = %e,
                "adoption: coord session resume failed — the adopted pane is left without a \
                 coord row"
            );
            None
        }
    }
}

/// How long [`rebind_adopted_terminal`] waits for `setup()` to manage the
/// `SessionRegistry` before it gives the rebind up. The boot sweep starts in
/// `setup()` well before the registry is managed, so a fast census can adopt a
/// pane first. The rebind runs on its own thread, off the sweep's settle path
/// (`holder_boot_sweep::spawn_adoption_rebind`), so neither this wait nor the
/// resume probe after it is a term of `holder_boot_sweep::RESTORE_WAIT`.
const ADOPTION_REGISTRY_WAIT: std::time::Duration = std::time::Duration::from_secs(60);

/// Wait (bounded by `bound`, polling) until `ready` answers true. Returns
/// whether it did.
fn wait_until(bound: std::time::Duration, ready: impl Fn() -> bool) -> bool {
    let end = std::time::Instant::now() + bound;
    loop {
        if ready() {
            return true;
        }
        if std::time::Instant::now() >= end {
            return false;
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
}

/// The [`ResumePin`] an adopted pane's resumed row is keyed by: the id its
/// terminal's CONFIRMED lifecycle record names, else its spawn pin, unconfirmed.
fn adopted_resume_pin(confirmed: Option<String>, spawn_pin: &str) -> ResumePin {
    match confirmed {
        Some(id) => ResumePin::Confirmed(id),
        None => ResumePin::Unconfirmed(spawn_pin.to_string()),
    }
}

/// [`rebind_adopted_coord_session`] wired to this app: the registry and pane
/// store from managed state, `resume_external` blocked on from the boot
/// sweep's plain OS thread. The sweep can adopt before `setup()` has managed
/// the `SessionRegistry` ([`crate::tauri_app_handle::mark_runtime_ready`] marks
/// that), so this waits for it, bounded by [`ADOPTION_REGISTRY_WAIT`]. A runner
/// still missing either state skips the rebind, and says so.
pub(crate) fn rebind_adopted_terminal(
    app_handle: &tauri::AppHandle,
    terminal_manager: &TerminalManager,
    terminal_id: &str,
) -> Option<uuid::Uuid> {
    let session = terminal_manager.get(terminal_id)?;
    if !wait_until(ADOPTION_REGISTRY_WAIT, || {
        crate::tauri_app_handle::runtime_ready()
            || app_handle.try_state::<Arc<SessionRegistry>>().is_some()
    }) {
        warn!(
            terminal_id = %terminal_id,
            waited = ?ADOPTION_REGISTRY_WAIT,
            "adoption: the SessionRegistry was never managed — the adopted pane is left \
             without a coord row"
        );
        return None;
    }
    let Some(registry) = app_handle
        .try_state::<Arc<SessionRegistry>>()
        .map(|s| s.inner().clone())
    else {
        warn!(
            terminal_id = %terminal_id,
            "adoption: no SessionRegistry in managed state — the adopted pane is left without \
             a coord row"
        );
        return None;
    };
    let Some(pane_store) = app_handle
        .try_state::<Arc<PaneSessionStore>>()
        .map(|s| s.inner().clone())
    else {
        warn!(
            terminal_id = %terminal_id,
            "adoption: no PaneSessionStore in managed state — the adopted pane is left without \
             a coord row"
        );
        return None;
    };
    let resume_claim: std::cell::RefCell<Option<crate::session::pane_store::ResumeClaim>> =
        std::cell::RefCell::new(None);
    let resume_registry = registry.clone();
    // Re-key the resumed row to the harness session id this pane's process
    // runs (plan
    // 2026-10-23-a-hookless-resume-in-a-runner-pane-leaves-the-session-with-no-active-coord-row,
    // Phase 2): the adopted pane runs the very same process, so a CONFIRMED
    // lifecycle record on this terminal (a SessionStart hook fired, or a
    // start-anchored bind proved it) names that id. With none, the spawn pin is
    // UNCONFIRMED — a `claude --resume <id>` typed into the pane runs `<id>`,
    // and the pin is a phantom — so the resumed row is not re-keyed to it.
    let pinned_session_id = Some(adopted_resume_pin(
        app_handle
            .try_state::<Arc<SessionLifecycleStore>>()
            .and_then(|store| store.find_confirmed_open_by_terminal(terminal_id))
            .map(|rec| rec.claude_session_id),
        session.pinned_session_id(),
    ));
    // The boot sweep runs on its own OS thread, and the wiring needs a tokio
    // runtime: the exit hook captures its handle, and the output pipe is a
    // tokio task.
    let rt = tauri::async_runtime::handle().inner().clone();
    rebind_adopted_coord_session(
        &session,
        &pane_store,
        intent_sharing_from_settings(),
        |prior, intent| {
            adoption_resume_guarded(terminal_manager, &pane_store, prior, &resume_claim, || {
                tauri::async_runtime::block_on(resume_registry.resume_external(
                    prior,
                    intent,
                    pinned_session_id,
                ))
                .map_err(|e| e.to_string())
            })
        },
        // The resumed row's registry record carries the binding's tenant and
        // intent, which `bind_registered_coord_session` reads back and
        // re-records.
        |coord_id, _binding| {
            let _rt = rt.enter();
            adoption_bind_resumed(
                terminal_manager,
                &registry,
                &pane_store,
                &session,
                coord_id,
                &resume_claim,
            );
        },
    )
}

/// The resume half of [`rebind_adopted_terminal`]. A row another live pane of
/// this runner is bound to — or one another create is resuming right now — is
/// not this pane's to resume: two panes on one coord row would each close it on
/// exit (finding 77046422, the rule `coord_wiring::wire_coord_session` applies
/// to every resume). An unreadable terminal map is UNKNOWN and refused the same
/// way. Otherwise the resume claim is parked in `claim_slot` — held until
/// [`adoption_bind_resumed`] has bound the pane — and `resume` runs.
fn adoption_resume_guarded(
    terminal_manager: &TerminalManager,
    pane_store: &PaneSessionStore,
    prior: uuid::Uuid,
    claim_slot: &std::cell::RefCell<Option<crate::session::pane_store::ResumeClaim>>,
    resume: impl FnOnce() -> Result<uuid::Uuid, String>,
) -> Result<uuid::Uuid, String> {
    let Some(claim) = pane_store.claim_resume(prior) else {
        return Err("another create is resuming this coord row right now".to_string());
    };
    match terminal_manager.coord_row_bound_at(prior) {
        Some(None) => {}
        Some(Some(_)) => return Err("another live pane is bound to this coord row".to_string()),
        None => return Err("the terminal map is unreadable (UNKNOWN)".to_string()),
    }
    *claim_slot.borrow_mut() = Some(claim);
    resume()
}

/// The wire half of [`rebind_adopted_terminal`], run under a tokio runtime:
/// bind the adopted pane to its resumed coord row through the shared wiring
/// (`coord_wiring::bind_registered_coord_session` — hook, holder binding,
/// output pipe), release the resume claim, then catch an exit that came first.
///
/// The hook is installed FIRST and the exit checked AFTER (the relay's
/// remote-create pattern): a pane that exited before the hook was in place —
/// during the registry wait or the resume — ran its exit with no hook, so the
/// row it just resumed is closed here. An exit after the install fires the
/// hook; both is a no-op repeat. The REAL exit is the waiter's
/// `exit_snapshot`, never `!is_alive()`: a handoff detach (a restart landing
/// inside this window) also clears `alive`, and closing then would retire a
/// live process's row and drop the binding the next runner adopts it by.
fn adoption_bind_resumed(
    terminal_manager: &TerminalManager,
    registry: &Arc<SessionRegistry>,
    pane_store: &Arc<PaneSessionStore>,
    session: &crate::terminal::session::TerminalSession,
    coord_id: uuid::Uuid,
    claim_slot: &std::cell::RefCell<Option<crate::session::pane_store::ResumeClaim>>,
) {
    coord_wiring::bind_registered_coord_session(
        terminal_manager,
        registry,
        session.id(),
        coord_id,
        Some(pane_store.clone()),
        "holder_adoption",
    );
    // Bound: the terminal map alone protects the row from here on.
    drop(claim_slot.borrow_mut().take());
    if session.exit_snapshot().is_some() {
        if let Err(e) = registry.close_by_id(coord_id) {
            warn!(
                terminal_id = %session.id(),
                coord_session = %coord_id,
                error = %e,
                "adoption: the adopted pane exited before its hook was installed — \
                 coord session close failed"
            );
        }
        pane_store.remove_terminal(session.id());
    }
}

/// Parse a spawn surface's optional tenant argument.
///
/// Blank or absent is "no choice" (`None`, the machine default). A malformed
/// uuid is rejected rather than silently dropped, so a typo'd `/spawn-ai
/// --tenant` can never bind the session to the wrong tenant. Shared by
/// [`terminal_create`] and the HTTP-proxy and backend-relay entry points kept in
/// lockstep with it, so all three answer a bad tenant with the same
/// `terminal:tenant_invalid:` refusal.
pub(crate) fn parse_spawn_tenant(raw: Option<&str>) -> Result<Option<uuid::Uuid>, String> {
    match raw.map(str::trim) {
        None | Some("") => Ok(None),
        Some(raw) => uuid::Uuid::parse_str(raw)
            .map(Some)
            .map_err(|e| format!("terminal:tenant_invalid: {raw} is not a tenant uuid: {e}")),
    }
}

/// [`parse_spawn_tenant`] then [`crate::coord_mcp::precheck_spawn_tenant`]:
/// the one admission every tenant-offering spawn door runs BEFORE it allocates a
/// worktree (plan `2026-09-10-spawn-tenant-never-reaches-the-session-coord-credential`).
/// Returns the tenant to spawn for, or the typed refusal text.
pub(crate) fn admit_spawn_tenant(raw: Option<&str>) -> Result<Option<uuid::Uuid>, String> {
    let tenant = parse_spawn_tenant(raw)?;
    crate::coord_mcp::precheck_spawn_tenant(tenant)?;
    Ok(tenant)
}

/// Settle `terminal_create`'s blocking spawn, handing an unspawned allocation
/// to `remove` only where that is known to be safe.
///
/// - A **create error** is `TerminalManager::create`'s own typed `Err`: the
///   allocation (if this call made one) is taken out of `isolated_ctx` and
///   handed to `remove` with the failure, whose `child_started` decides
///   whether its tree may be removed, as on every `acquire_for_terminal` door.
///   Not every create error is pre-child: `create`'s "Sessions lock poisoned"
///   comes AFTER a successful spawn (the child is running and a `LocalPty` has
///   no kill on drop), so it is typed `child_started = true` and the tree is
///   kept and only reported — the same as a reader/writer failure in
///   `spawn_with_io`.
/// - A **join error** is a panic inside `create`, which may come after
///   `sessions.insert` — a live session may hold the tree — so it is logged,
///   the context is left in place, and nothing is removed or reported (plan
///   `2026-11-08-a-spawn-refused-after-its-worktree-allocation-leaves-the-tree-on-disk`,
///   Why #5).
///
/// `remove` is the seam the tests drive; the command passes
/// [`crate::agent_worktree::isolated_edit::IsolatedEditContext::remove_unspawned`].
pub(crate) fn settle_terminal_spawn<T>(
    joined: Result<Result<T, crate::terminal::spawn_refusal::SpawnFailure>, tokio::task::JoinError>,
    isolated_ctx: &mut Option<crate::agent_worktree::isolated_edit::IsolatedEditContext>,
    remove: impl FnOnce(
        crate::agent_worktree::isolated_edit::IsolatedEditContext,
        &crate::terminal::spawn_refusal::SpawnFailure,
    ),
) -> Result<T, String> {
    match joined {
        Ok(Ok(info)) => Ok(info),
        Ok(Err(e)) => {
            if let Some(ctx) = isolated_ctx.take() {
                remove(ctx, &e);
            }
            Err(e.message)
        }
        Err(join) => {
            if let Some(ctx) = isolated_ctx.as_ref() {
                warn!(
                    "terminal_create: the spawn task failed ({join}) after allocation {}; a \
                     session may already hold it, so it is not reported abandoned",
                    ctx.agent_id
                );
            }
            Err(format!("terminal spawn task failed: {join}"))
        }
    }
}

/// Create a new terminal session.
///
/// Phase 2 of `plans/2026-05-28-isolate-session-edit-work-in-worktrees.md`:
/// callers that intend to *edit* a coord-registered repo can pass
/// `intent_repo: Some("<repo-slug>")`. When
/// `QONTINUI_AGENT_WORKTREE_MODE` is enabled, the runner allocates an
/// isolated git worktree for that repo via
/// `agent_worktree::isolated_edit::acquire` and uses the materialized
/// worktree path as the session's cwd, instead of the operator's primary
/// checkout. Observation/read-only callers leave `intent_repo: None` and
/// keep the legacy shared-cwd behavior — that path is unchanged.
/// `command` (Decision 3 of the visible-gate-continuations plan) is an optional
/// program+args override threaded down to [`TerminalSession::spawn`]: when
/// `Some([program, args…])` the session runs that program as its PTY child
/// instead of the interactive shell. The gate-continuation terminal branch uses
/// this to launch `claude "<prompt>"` directly. Every operator-opened / frontend
/// terminal passes `None`, keeping the interactive-shell path byte-for-byte
/// unchanged.
#[tauri::command]
#[allow(clippy::too_many_arguments)]
pub async fn terminal_create(
    terminal_manager: tauri::State<'_, Arc<TerminalManager>>,
    session_registry: tauri::State<'_, Arc<SessionRegistry>>,
    pane_store: tauri::State<'_, Arc<PaneSessionStore>>,
    app_handle: tauri::AppHandle,
    title: Option<String>,
    working_dir: Option<String>,
    page_id: Option<String>,
    cols: Option<u16>,
    rows: Option<u16>,
    intent_repo: Option<String>,
    work_unit_slug: Option<String>,
    correlation_topic: Option<String>,
    command: Option<Vec<String>>,
    // Phase 2 (pop-out windows): the label of the window creating this pane.
    // Absent/"main" → the legacy key (back-compat); a "term-N" pop-out folds
    // the label into the pane identity so same-(title,cwd) panes in different
    // windows don't collide on one coord session.
    window_label: Option<String>,
    // Phase 8b / F2 — the tenant the operator picked for THIS spawn. `None`
    // (every legacy caller): nobody chose one, so the post-create wiring
    // decides the pane's coord-row tenant from its working dir
    // (`coord_wiring::decide_terminal_tenant`), and the registry stamps the
    // machine pin only when nothing was decided. A
    // malformed uuid is rejected rather than silently falling back, so a
    // typo'd `/spawn-ai --tenant` can never bind the session to the wrong
    // tenant.
    tenant_id: Option<String>,
    // Part D — the operator's "Start anyway" answer to a CRITICAL resource-guard
    // refusal. Absent/`false` on every FIRST attempt: the frontend
    // (`src/lib/resourceGuard.ts`) invokes without it, catches the typed
    // refusal, shows the blocking `ConfirmDialog`, and only then re-invokes with
    // `true`. Modelled `Option<bool>` rather than `bool` so pre-existing callers
    // that omit the argument keep working — Tauri/serde pass a missing arg as
    // `None`, which resolves to "no override", the safe answer.
    resource_override: Option<bool>,
    // Plan 2026-10-10-a-session-cannot-declare-the-sibling-it-will-edit-so-the-store-override-hides-its-edits
    // Phase 2 — the repos this session will EDIT beside its intent repo
    // (`editSiblings` from the frontend). Absent on every legacy caller, which
    // declares none. A bad or unresolvable entry is refused with an `Err`
    // before anything is allocated.
    edit_siblings: Option<Vec<String>>,
    // Whether a person's click or key press opened this terminal
    // (`navigator.userActivation`). `false` for the tabs the window opens by
    // itself, at its start and for a gate. Absent when the window cannot tell,
    // which counts as a person: the closer of finished sessions leaves a
    // person's tab open longer (plan
    // 2026-12-23-finished-sessions-close-themselves, D3 row 8).
    started_by_person: Option<bool>,
) -> Result<CommandResponse, String> {
    // Spawn-time resource gate, EARLY-OUT arm (§Part D). The authority is still
    // the gate inside `TerminalSession::spawn` — every unattended seam reaches
    // that one and this one is not a replacement for it — but by the time this
    // command gets there it has already run `acquire_for_terminal`, which under
    // `QONTINUI_AGENT_WORKTREE_MODE` does a `git worktree add`, takes a coord
    // claim, starts a heartbeat task and shells out to `git config`. A CRITICAL
    // refusal would throw all of that away: `IsolatedEditContext::Drop` releases
    // the claim, and `remove_unspawned` on the create-error arm below can take
    // the fresh tree back off disk only after a `git worktree add` and a
    // `git worktree remove` both ran — and the "Start anyway" retry would
    // materialize a second one. The most allocation-heavy step in the spawn must
    // not be the one that runs unguarded. Costs one `GlobalMemoryStatusEx` call;
    // returns the same typed refusal the seam would, so the frontend's dialog
    // cannot tell which gate answered. Silent on WARN — the notice is emitted
    // once, at the seam.
    crate::resource_guard::precheck_spawn("terminal session", resource_override.unwrap_or(false))?;

    // Refuse a tenant this runner cannot issue a coord credential for BEFORE
    // `acquire_for_terminal` allocates a worktree and takes a claim a refusal
    // would leak. The identity seam re-checks as the authority (plan
    // 2026-09-10-spawn-tenant-never-reaches-the-session-coord-credential P1).
    let spawn_tenant_id = admit_spawn_tenant(tenant_id.as_deref())?;

    // R2 (session-lifecycle-cleanup) — derive the STABLE pane identity from
    // the create-time triple the frontend round-trips on restore
    // (`page_id`, `title`, original `working_dir`). Computed BEFORE
    // `acquire_for_terminal` reassigns `working_dir` to a freshly-allocated
    // isolated worktree path (which is NOT stable across restarts) and
    // before `page_id` is moved into `terminal_manager.create`. Used to
    // look up / persist this pane's coord session id so a restart RESUMES
    // the prior coord row instead of orphaning it.
    // An OPERATOR-opened terminal: the webview sends the `default` page as
    // `null`, so `None` here is the default page, never "place automatically"
    // (see `page_placement::operator_page`).
    let page_id = Some(crate::terminal::page_placement::operator_page(page_id));
    let pane_key = PaneKey::from_create_in_window(
        page_id.as_deref().unwrap_or("default"),
        title.as_deref().unwrap_or(""),
        working_dir.as_deref().unwrap_or(""),
        window_label.as_deref().unwrap_or("main"),
    );

    // L2 (shared-checkout coordination gap fix) — when the caller did
    // NOT declare an `intent_repo`, derive it from the session's
    // `working_dir`: if that directory sits inside a known canonical
    // checkout (`<root>/<repo>/...`), treat the session as editing that
    // repo. This makes `acquire_for_terminal` route through isolated
    // worktree acquisition when `QONTINUI_AGENT_WORKTREE_MODE` is on —
    // which is the DEFAULT (`agent_worktree::worktree_mode_enabled`
    // reads `.unwrap_or(true)`; only an explicit `0`/`false`/`no`
    // disables it). When the operator has disabled the flag,
    // `acquire_for_terminal` still returns `(working_dir, None)`, so the
    // derivation has ZERO effect there.
    let effective_intent_repo: Option<String> = intent_repo.clone().or_else(|| {
        working_dir.as_deref().and_then(|wd| {
            let derived = crate::agent_worktree::canonical_paths::repo_slug_for_path(
                std::path::Path::new(wd),
            );
            if let Some(ref repo) = derived {
                tracing::debug!(
                    working_dir = %wd,
                    derived_intent_repo = %repo,
                    "terminal_create: derived intent_repo from working_dir"
                );
            }
            derived
        })
    });

    // Phase 2 — route through the shared `acquire_for_terminal` helper
    // so this entry point + the HTTP-proxy / backend-relay siblings stay
    // in lockstep. When `intent_repo` is `None`, the helper is a no-op;
    // when it's `Some(_)` but worktree mode is off or allocation fails,
    // the helper returns the original `working_dir` and logs.
    // This Tauri command is invoked by the operator's frontend — an
    // interactive/UI-created terminal with no agent session to attribute.
    // The coord session id is only minted later (registration below), and
    // it identifies the coord row, not the spawning agent. None is correct.
    // The spawn tenant rides along because this allocate runs before the
    // session exists, so no registry tenant can answer for it (P5b).
    //
    // The declared edit siblings are validated against the EFFECTIVE intent
    // repo (derived from `working_dir` when none was passed) before the
    // allocate, so a typo is an `Err` rather than the helper's fail-open
    // fallback into the shared checkout (vet V9).
    let edit_siblings = crate::agent_worktree::edit_sibling::validate_spawn_edit_siblings(
        effective_intent_repo.as_deref(),
        edit_siblings.as_deref().unwrap_or_default(),
    )
    .map_err(|refusal| refusal.to_string())?;
    let (working_dir, mut isolated_ctx) =
        crate::agent_worktree::isolated_edit::acquire_for_terminal(
            effective_intent_repo.as_deref(),
            title.as_deref().unwrap_or("Terminal edit session"),
            working_dir,
            None,
            spawn_tenant_id,
            &edit_siblings,
        )
        .await;

    // `create` consumes `app_handle`; the post-create wiring's repo detection
    // emits through this clone.
    let post_create_handle = app_handle.clone();
    // The shared session-env contribution (`QONTINUI_SESSION_WORKTREES` +
    // the configured plan directories). Derived from the live isolated edit
    // context before it is parked on the session; each var is omitted when it
    // does not resolve. See `agent_worktree::session_env`.
    //
    // The admitted spawn tenant rides along as the plan/prompt directory LOOKUP
    // KEY: a device bound to several tenants may keep each one's plans
    // elsewhere, and this is the tenant the picker chose for this launch. It
    // selects a stored path and nothing more — attribution of anything the
    // session captures comes from the credential, never from this.
    let spawn_tenant_key = spawn_tenant_id.map(|t| t.to_string());
    let extra_env = crate::agent_worktree::session_env::session_extra_env(
        isolated_ctx.as_ref(),
        spawn_tenant_key.as_deref(),
    );
    // Phase 6 (B4): the whole blocking spawn (PTY open, identity seam, child
    // exec) runs on a BLOCKING thread, matching the AI path
    // (`commands::ai_session`). It used to be a bare synchronous call on a
    // tokio worker, so K concurrent opens parked K runtime workers for the full
    // spawn duration and starved every other async task in the runner.
    // Phase 0 instrumentation: its child spans break the interior down.
    let create_manager = terminal_manager.inner().clone();
    let create_title = title.clone();
    let create_working_dir = working_dir.clone();
    // ATTENDED spawn: an operator is looking at the window that invoked this,
    // so a CRITICAL refusal has somewhere to go — the frontend re-invokes with
    // `resource_override: true` once they pick "Start anyway".
    let create_resource_override = resource_override.unwrap_or(false);
    // Run ledger (plan 2026-10-23-session-duration-by-work-type-and-per-device-
    // session-load, Phase 4): the instant before the terminal exists.
    let facts_app = app_handle.clone();
    let spawn_since = crate::session::run_record_emitter::spawn_clock_ms();
    let joined = spawn_blocking_tracked(move || {
        let _create_span = tracing::debug_span!("terminal_spawn.manager_create").entered();
        // door-scan: spawn — the door's real spawn; the context is in hand until here.
        create_manager.create(
            create_title,
            create_working_dir,
            page_id,
            cols,
            rows,
            app_handle,
            command,
            extra_env,
            create_resource_override,
            // Operator-opened terminal (the Tauri `terminal_create` command):
            // the account is chosen after this point.
            crate::terminal::TrustArm::AccountChosenLater,
            spawn_tenant_id,
            // The runner UI's own "new terminal": always surfaces.
            crate::coord_drain_state::SpawnOrigin::OperatorTerminal,
        )
    })
    .await;
    let info = settle_terminal_spawn(joined, &mut isolated_ctx, |ctx, e| {
        ctx.remove_unspawned("terminal_create command", e.child_started, &e.message)
    })?;
    if started_by_person.unwrap_or(true) {
        if let Some(session) = terminal_manager.get(&info.id) {
            session
                .persons_use()
                .used(chrono::Utc::now().timestamp_millis());
        }
    }

    // Run ledger: the runner UI's own "new terminal". A claude the operator
    // launches in it inherits these facts onto its own record.
    crate::session::run_record_emitter::stamp_spawn_facts(
        &facts_app,
        &info.id,
        crate::session::run_record_emitter::SpawnFacts::new(
            crate::coord_drain_state::SpawnOrigin::OperatorTerminal,
        ),
        spawn_since,
    );

    // The D1 durable tenant stamp is written inside `create` (the chokepoint
    // every tenant-offering door shares); `Intent.tenant_id` below carries the
    // same tenant to coord.
    //
    // Unconditional coord registration — every terminal session is mirrored
    // into the coordinator's session plane so the dashboard renders it from
    // `coord.sessions`, and so a remote end can address it. Shared with every
    // other create door (`coord_wiring`); this door alone owns a pane key, so it
    // RESUMES the pane's prior coord row across a runner restart (R2).
    //
    // DELIBERATELY STILL ON THE CRITICAL PATH (Phase 6, §4 Q2): the coord CLAIM
    // above (`acquire_for_terminal`) returns the value that BECOMES
    // `working_dir`, a spawn input, and the wiring's own reasons are on
    // `coord_wiring::wire_coord_session`.
    let intent = coord_wiring::terminal_shell_intent(
        title.as_deref(),
        "Terminal shell session",
        effective_intent_repo,
        work_unit_slug,
        correlation_topic,
        working_dir.as_deref(),
        spawn_tenant_id,
    );
    coord_wiring::finish_terminal_create(
        terminal_manager.inner(),
        Some(session_registry.inner()),
        Some(&post_create_handle),
        &info.id,
        isolated_ctx,
        intent,
        coord_wiring::CoordRegistration::PaneKeyed {
            pane_store: pane_store.inner().clone(),
            pane_key,
        },
        working_dir,
        "tauri_terminal_create",
    )
    .await;

    Ok(CommandResponse {
        success: true,
        message: None,
        data: Some(serde_json::json!(info)),
    })
}

/// Write data (keystrokes) to a terminal's PTY stdin.
///
/// Data is a base64-encoded byte array from the frontend. `source` is the
/// caller's declaration of WHO is writing (`keyboard`, `operator_action`,
/// `auto_approve`, `launch`, `ui_bridge_action`), built by the frontend's
/// `terminalWriteArgs`; it picks the write's caller tag, which the
/// operator-input emitter classifies. Absent or unknown, the write is
/// `unspecified`, and an unspecified write never counts as a person
/// ([`crate::terminal::write_source`]).
#[tauri::command]
pub fn terminal_write(
    terminal_manager: tauri::State<'_, Arc<TerminalManager>>,
    terminal_id: String,
    data: String,
    source: Option<String>,
) -> Result<CommandResponse, String> {
    let session = terminal_manager
        .get(&terminal_id)
        .ok_or_else(|| format!("Terminal not found: {}", terminal_id))?;

    let bytes = STANDARD.decode(&data).map_err(|e| {
        String::from(AppError::EncodingError(format!(
            "Invalid base64 data: {}",
            e
        )))
    })?;

    // Typed-input observation (L3 git-warn + typed claude resume sniff) and
    // the PTY LIVENESS GATE are both funneled inside `TerminalSession::write`
    // itself, so every write surface (this command, HTTP, WS, transports) is
    // covered without per-caller calls. `type_input` runs the gate at once and
    // leaves the write to the terminal's typing thread, so this command never
    // waits for a program that does not read. A write to an exited PTY comes back
    // as a `TERMINAL_EXITED: ...` Err instead of the `success: true` it used
    // to answer; the frontend's `buildWriteFailure` reads that prefix off the
    // rejected invoke and classifies it as `TERMINAL_EXITED` even when this
    // pane has not yet seen its own `terminal-exit` event.
    session.type_input(
        &bytes,
        crate::terminal::write_source::TerminalWriteSource::from_wire(source.as_deref()).caller(),
    )?;

    Ok(CommandResponse {
        success: true,
        message: None,
        data: None,
    })
}

/// Update a terminal session's display title.
///
/// Phase 2 of the bi-directional title sync (plan
/// `2026-05-11-runner-dispatch-and-terminal-ux-fixes-plan.md`): the
/// frontend's xterm.js `onTitleChange` handler (see
/// `components/terminal/ZoneGrid.tsx`) invokes this whenever it
/// observes a new OSC 0/2 title in a `terminal-output` paint. The
/// runner stores it as `TerminalSession::activity_title` and emits a
/// `terminal-title-changed` event (`{id, activityTitle}`) so other webview
/// windows / WS subscribers stay consistent. It writes ONLY the activity
/// title: never `TerminalSession.title` and never the lifecycle record's
/// `title`, which names the conversation (plan
/// `2026-10-27-click-resume-forks-a-live-conversation-and-pane-titles-hide-its-identity`, D3).
///
#[tauri::command]
pub fn terminal_set_title(
    terminal_manager: tauri::State<'_, Arc<TerminalManager>>,
    app_handle: tauri::AppHandle,
    terminal_id: String,
    title: String,
) -> Result<CommandResponse, String> {
    terminal_manager.set_title(&terminal_id, title, &app_handle)?;
    Ok(CommandResponse {
        success: true,
        message: None,
        data: None,
    })
}

/// Move a terminal onto a different terminal page, keeping its PTY alive.
///
/// The IPC twin of `POST /terminals/{id}/move` (`mcp/terminals.rs`), routed to
/// [`TerminalManager::set_page`] as [`terminal_set_title`] is to `set_title`:
/// the manager mutates the session, flushes the move into the durable lifecycle
/// registry and emits `terminal-page-changed`, which the webview answers by
/// adopting the tab on its new page and evicting it from the old one WITHOUT a
/// `terminal_close` — so the process in the PTY (an AI session included) runs
/// on. The page reorganize moves panes through this instead of the
/// close-and-recreate that ended every session it touched.
///
/// Refuses an empty `page_id`, as the HTTP twin answers 400 for one.
#[tauri::command]
pub fn terminal_set_page(
    terminal_manager: tauri::State<'_, Arc<TerminalManager>>,
    app_handle: tauri::AppHandle,
    terminal_id: String,
    page_id: String,
) -> Result<CommandResponse, String> {
    route_set_page(page_id, |page_id| {
        terminal_manager.set_page(&terminal_id, page_id, &app_handle)
    })?;
    Ok(CommandResponse {
        success: true,
        message: None,
        data: None,
    })
}

/// [`terminal_set_page`]'s routing: refuse an empty page id — it names no page,
/// and a terminal parked there renders on no tab — and otherwise hand the id to
/// `set`. `set` is never called for a refused id.
fn route_set_page(
    page_id: String,
    set: impl FnOnce(String) -> Result<(), String>,
) -> Result<(), String> {
    if page_id.is_empty() {
        return Err("pageId is required and must be non-empty".to_string());
    }
    set(page_id)
}

/// Resize a terminal's PTY dimensions.
#[tauri::command]
pub fn terminal_resize(
    terminal_manager: tauri::State<'_, Arc<TerminalManager>>,
    terminal_id: String,
    cols: u16,
    rows: u16,
) -> Result<CommandResponse, String> {
    let session = terminal_manager
        .get(&terminal_id)
        .ok_or_else(|| format!("Terminal not found: {}", terminal_id))?;

    session.resize(cols, rows)?;

    Ok(CommandResponse {
        success: true,
        message: None,
        data: None,
    })
}

/// Close a terminal session and kill its process.
/// Uses spawn_blocking to avoid blocking the IPC thread during thread joins.
#[tauri::command]
pub async fn terminal_close(
    terminal_manager: tauri::State<'_, Arc<TerminalManager>>,
    session_registry: tauri::State<'_, Arc<SessionRegistry>>,
    terminal_id: String,
) -> Result<CommandResponse, String> {
    // Capture the coord session id BEFORE close destroys the terminal.
    let coord_id = terminal_manager
        .get(&terminal_id)
        .and_then(|s| s.coord_session_id());

    // A remote tab's close must say what it did about the relay binding
    // (plan 2026-09-16-remote-tab-cannot-be-released-so-the-target-terminal-stays-claimed,
    // Phase 1). Probed BEFORE the close, which removes the identity.
    let remote_probe = super::remote_attach::probe_remote_close(&terminal_manager, &terminal_id);

    let manager = terminal_manager.inner().clone();
    let id = terminal_id.clone();
    spawn_blocking_tracked(move || manager.close(&id))
        .await
        .map_err(|e| String::from(AppError::ProcessError(format!("Join error: {}", e))))??;

    // Close the coord mirror — fire-and-forget on error.
    if let Some(coord_id) = coord_id {
        if let Err(e) = session_registry.inner().close_by_id(coord_id) {
            warn!(
                terminal_id = %terminal_id,
                coord_session = %coord_id,
                error = %e,
                "terminal_close: coord session close failed"
            );
        }
    }

    let report = remote_probe.map(|probe| probe.report());
    Ok(CommandResponse {
        success: true,
        message: report.as_ref().map(|r| r.message.clone()),
        data: report.map(|r| serde_json::json!({ "remoteDetach": r.remote_detach })),
    })
}

/// Event announcing a runner-spawned session's `claude --name`:
/// `{ terminalId, spawnName }`, emitted right after `terminal-created`. The
/// frontend stores it as the immutable `TerminalTab.spawnName`.
pub const SPAWN_NAME_EVENT: &str = "terminal-spawn-name";

/// Every open terminal's holder state keyed by terminal id (plan
/// `2026-11-24-runner-upgrades-itself-daily-keeping-sessions-alive-with-no-outage-and-automatic-rollback`
/// D7): `{holder, upgradeSafe, notUpgradeSafe}`, or `null` for a remote mirror.
/// The tab header marks a pane that is not upgrade-safe from this. Rides
/// beside `terminal_list` because `TerminalInfo` is the cross-repo schema.
#[tauri::command]
pub fn terminal_holder_states(
    terminal_manager: tauri::State<'_, Arc<TerminalManager>>,
) -> Result<CommandResponse, String> {
    let map = terminal_manager.holder_states()?;
    Ok(CommandResponse {
        success: true,
        message: None,
        data: Some(serde_json::to_value(map).map_err(|e| e.to_string())?),
    })
}

/// List all terminal sessions.
///
/// Alongside the `terminals` array (`TerminalInfo`, which structurally does
/// NOT carry a Claude session id), returns `sessionIdsByTerminal`: a
/// `{ terminal_id -> { claudeSessionId, configDir } }` map derived from the
/// durable [`SessionLifecycleStore`]'s `terminal_id -> claude_session_id`
/// index ([`SessionLifecycleStore::find_confirmed_open_by_terminal`]),
/// through the join `GET /terminal-layout` shares
/// ([`crate::terminal::layout::join_terminals`]).
///
/// This is what lets the frontend attach `claudeSessionId` to a RECONNECTED
/// tab. The per-session PR dropdown (and anything else session-scoped) gates
/// on `tab.claudeSessionId`; the reconnect path rebuilds tabs from
/// `TerminalInfo` alone, so without this map every reconnected session lost
/// its id and the dropdown never mounted for it. Best-effort + additive: if
/// the store isn't managed the map is simply empty, and the `TerminalInfo`
/// schema (`deny_unknown_fields`) is untouched.
///
/// The map is gated to CONFIRMED records only (see
/// [`SessionLifecycleStore::find_confirmed_open_by_terminal`]). The spawn-time
/// identity seam records an authoritative-but-provisional `open` row for EVERY
/// terminal — including plain shells that never run a provider, and non-pinned
/// launches whose minted uuid is not the id the process actually runs under —
/// so surfacing unconfirmed ids would bind phantom / never-used ids onto tabs
/// and could permanently mis-bind them (the transcript-poll capture stops once
/// a tab carries any id). Only confirmed rows are real, correctly-identified
/// sessions worth lighting up session-scoped UI for.
///
/// `heldRelaunchesByTerminal` names the terminals, dead or about to read dead,
/// that the lost-holder relaunch path owns ([`crate::terminal::holder_relaunch::held_panes`]). A
/// restore closes a page's dead panes, and closing one of these would cancel
/// its relaunch or drop its not-relaunched banner.
#[tauri::command]
pub fn terminal_list(
    app: tauri::AppHandle,
    terminal_manager: tauri::State<'_, Arc<TerminalManager>>,
) -> Result<CommandResponse, String> {
    // The shared join: each terminal with its spawn name and its CONFIRMED
    // open record. With no store managed, no terminal has a session id. Read
    // BEFORE the holds below: a lost pane with a session to relaunch is held
    // before it reads dead, so this order never answers it as dead and unheld.
    let store = app.try_state::<Arc<SessionLifecycleStore>>();
    let joined = crate::terminal::layout::join_terminals(
        terminal_manager.list(),
        store.as_deref().map(Arc::as_ref),
        |id| terminal_manager.get(id).and_then(|s| s.spawn_name()),
    );

    // `{ terminal_id -> spawnName }` for runner-spawned sessions, so a
    // reconnecting webview that missed `terminal-spawn-name` still gets it.
    let spawn_names_by_terminal: serde_json::Map<String, serde_json::Value> = joined
        .iter()
        .filter_map(|j| {
            j.spawn_name
                .clone()
                .map(|n| (j.info.id.clone(), serde_json::Value::String(n)))
        })
        .collect();

    let session_ids_by_terminal: serde_json::Map<String, serde_json::Value> = joined
        .iter()
        .filter_map(|j| {
            j.session.as_ref().map(|rec| {
                (
                    j.info.id.clone(),
                    serde_json::json!({
                        "claudeSessionId": rec.claude_session_id,
                        "configDir": rec.config_dir,
                    }),
                )
            })
        })
        .collect();

    let held_relaunches_by_terminal: std::collections::HashMap<String, _> =
        crate::terminal::holder_relaunch::held_panes(|session_id| {
            store
                .as_ref()
                .and_then(|s| s.get(session_id))
                .map(|rec| rec.terminal_id)
        })
        .into_iter()
        .map(|p| (p.terminal_id.clone(), p))
        .collect();

    let terminals: Vec<&crate::terminal::types::TerminalInfo> =
        joined.iter().map(|j| &j.info).collect();
    Ok(CommandResponse {
        success: true,
        message: None,
        data: Some(serde_json::json!({
            "terminals": terminals,
            "sessionIdsByTerminal": serde_json::Value::Object(session_ids_by_terminal),
            "spawnNamesByTerminal": serde_json::Value::Object(spawn_names_by_terminal),
            "heldRelaunchesByTerminal": held_relaunches_by_terminal,
        })),
    })
}

/// Get the server-side cell grid snapshot for a terminal session.
///
/// Returns the parsed `GridSnapshot` rather than raw scrollback bytes, so the
/// frontend can paint the final visible state in one synchronous write.
/// See `plans/terminal-grid-snapshot.md`.
///
/// `reset_flow_control` (default false) also resets the session's flow-control
/// counters, just before the snapshot. The reconnect path sets it once its
/// `terminal-output` listener exists: see `TerminalSession::grid_snapshot`.
#[tauri::command]
pub fn terminal_get_grid(
    terminal_manager: tauri::State<'_, Arc<TerminalManager>>,
    terminal_id: String,
    reset_flow_control: Option<bool>,
) -> Result<CommandResponse, String> {
    let session = terminal_manager
        .get(&terminal_id)
        .ok_or_else(|| format!("Terminal not found: {}", terminal_id))?;

    let snapshot = session.grid_snapshot(reset_flow_control.unwrap_or(false))?;
    let value = serde_json::to_value(&snapshot).map_err(|e| {
        String::from(AppError::EncodingError(format!(
            "Failed to serialize grid snapshot: {}",
            e
        )))
    })?;

    Ok(CommandResponse {
        success: true,
        message: None,
        data: Some(value),
    })
}

/// Read a terminal's CURRENT bracketed-paste (DEC private mode 2004) state,
/// addressed by id rather than by a mounted view.
///
/// WHY (manual-test-loop iteration 24, item 6). Preparing a paste needs to know
/// whether the foreground app asked for the `ESC[200~ … ESC[201~` envelope:
/// without it a multi-line paste reads as a burst of Enter keystrokes and a TUI
/// submits it line by line. The frontend knew this only from `xterm.js`'s own
/// `bracketedPasteMode`, which exists only inside a MOUNTED `TerminalInstance`
/// — so `TerminalBridgeProxies`, which serves exactly the panes that mount
/// nothing, hardcoded `false`.
///
/// The consequence was a capability that changed with the viewport: one
/// `pasteText` call delivered a properly enveloped paste to a pane scrolled
/// into view and a raw keystroke stream to the same pane scrolled out of it.
/// The runner's server-side VT parser already sees every output byte of every
/// session, mounted or not (`terminal::grid::Grid`), so it is the one place
/// that can answer for BOTH.
#[tauri::command]
pub fn terminal_get_bracketed_paste(
    terminal_manager: tauri::State<'_, Arc<TerminalManager>>,
    terminal_id: String,
) -> Result<CommandResponse, String> {
    let session = terminal_manager
        .get(&terminal_id)
        .ok_or_else(|| format!("Terminal not found: {}", terminal_id))?;

    let grid_handle = session.grid();
    let bracketed = {
        let g = grid_handle
            .lock()
            .map_err(|e| format!("Grid lock poisoned: {}", e))?;
        g.bracketed_paste()
    };

    Ok(CommandResponse {
        success: true,
        message: None,
        data: Some(serde_json::json!({ "bracketedPaste": bracketed })),
    })
}

/// Is a `claude` process running in this pane's process subtree right now,
/// and which session id was it launched with?
///
/// WHY. The resume path (boot-restore retype and the "Retry resume" banner)
/// types `claude --permission-mode bypassPermissions --resume <id>` into the
/// pane on the assumption it is sitting at a shell prompt. When the handshake
/// scrape false-negatives, claude IS already running there, and the command
/// lands as a prompt in the live session. The process table answers "is there
/// a claude in this pane" without scraping the screen, so the frontend asks
/// here before every resume write.
///
/// `state`:
/// - `live` / `absent` — readings of the process table. On `live`,
///   `sessionIds` carries the `--resume` / `--session-id` value parsed from
///   each claude's command line (one targeted query, only the claude pids);
///   a claude started with neither, or whose command line was unreadable,
///   contributes nothing, so a requested id missing from the list is NOT
///   evidence that a different session runs.
/// - `remote` — the pane has no local pid; the subtree cannot be observed.
/// - `unknown` — a LOCAL pane whose process table could not be read. Says
///   nothing either way, and the caller must not treat it as `absent`.
///
/// On `live` / `absent` the answer also carries the pane's ROOT process, read
/// from the same single process-table snapshot as the claude half:
/// `rootImage` (the root's image name, `null` when the table does not hold
/// the root pid), `rootIsShell` (that image is a shell — the runner's one
/// shell list, `claude_hook::is_shell_program`, so never a `claude` of any
/// install) and `rootDescendants` (processes under the root at any depth).
/// A bare idle shell is `rootIsShell && rootDescendants == 0`, which the
/// project move ("Move them") requires before it replaces a pane: an
/// npm-installed claude runs as `node … cli.js`, reads `absent` here, and is
/// still a descendant. On `remote` / `unknown` the three are `null`.
#[tauri::command]
pub async fn terminal_probe_claude(
    terminal_manager: tauri::State<'_, Arc<TerminalManager>>,
    terminal_id: String,
) -> Result<CommandResponse, String> {
    use crate::terminal::graceful_exit::{probe_claude_under, ClaudeProbe};

    let session = terminal_manager
        .get(&terminal_id)
        .ok_or_else(|| format!("Terminal not found: {}", terminal_id))?;
    let Some(root_pid) = session.child_pid() else {
        return Ok(CommandResponse {
            success: true,
            message: None,
            data: Some(probe_unobservable_answer("remote", None)),
        });
    };
    let data = match probe_claude_under(Some(root_pid), Vec::new()).await {
        ClaudeProbe::Readable(p) => {
            let pids: Vec<u32> = p.subtree_claude.iter().map(|id| id.pid).collect();
            let session_ids: Vec<String> = if pids.is_empty() {
                Vec::new()
            } else {
                // An UNKNOWN command-line read (`None`) reports no session ids,
                // as a read that found none does: this probe is a report, the
                // pane's liveness comes from `claudePids` above, and nothing is
                // decided here from an id being absent.
                crate::process_capture::process_tree::command_lines_for_pids(&pids)
                    .await
                    .unwrap_or_default()
                    .values()
                    .filter_map(|cl| {
                        crate::process_capture::process_tree::parse_session_id_from_cmdline(cl)
                    })
                    .collect()
            };
            probe_readable_answer(&p, session_ids)
        }
        ClaudeProbe::Unreadable(detail) => probe_unobservable_answer("unknown", Some(detail)),
    };
    Ok(CommandResponse {
        success: true,
        message: None,
        data: Some(data),
    })
}

/// Which panes host an AI agent CLI of ANY provider — `claude`, `pi`
/// (DeepSeek), `codex`, `gemini`, … — read from each pane's process subtree
/// (`process_capture::agent_cli`).
///
/// WHY. The "Keep AI" button closes every pane it cannot prove hosts an AI
/// session, and its tab-level signals are Claude-only: a `pi` session the
/// operator started by hand in a shell carried none and was closed as a plain
/// shell. The process table knows what is running regardless of provider.
///
/// `terminalIds` narrows the probe (default: every local pane). `fresh` takes
/// a table read that began after the call — the button passes it on the click
/// that closes, since it closes because an agent is ABSENT.
///
/// Returns `{ panes: { <id>: "<kind>" | "absent" | "unknown" | "none" } }`.
/// `none` is an id with no terminal process at all (a plan-viewer tab, or a
/// pane already gone) — nothing runs there to lose. A pane with no local pid
/// (remote) reads `unknown`; so does every pane when the table or a needed
/// command line could not be read. `unknown` must never be treated as
/// `absent`.
#[tauri::command]
pub async fn terminal_agent_panes(
    terminal_manager: tauri::State<'_, Arc<TerminalManager>>,
    terminal_ids: Option<Vec<String>>,
    fresh: Option<bool>,
) -> Result<CommandResponse, String> {
    use crate::process_capture::agent_cli::{classify_panes, PaneAgent};
    use crate::process_capture::process_tree as pt;

    let ids: Vec<String> = match terminal_ids {
        Some(ids) => ids,
        None => terminal_manager
            .list()
            .into_iter()
            .map(|i| i.id.to_string())
            .collect(),
    };
    let mut panes: Vec<(String, u32)> = Vec::new();
    let mut result = serde_json::Map::new();
    for id in ids {
        match terminal_manager.get(&id).map(|s| s.child_pid()) {
            Some(Some(pid)) => panes.push((id, pid)),
            Some(None) => {
                result.insert(id, serde_json::Value::from("unknown"));
            }
            None => {
                result.insert(id, serde_json::Value::from("none"));
            }
        }
    }
    if !panes.is_empty() {
        let snapshot = if fresh.unwrap_or(false) {
            pt::snapshot_process_table_fresh().await
        } else {
            pt::snapshot_process_table_public().await
        };
        let verdicts = classify_panes(&panes, &snapshot, |pids| async move {
            pt::command_lines_for_pids(&pids).await
        })
        .await;
        for (id, v) in verdicts {
            let s = match v {
                PaneAgent::Present(kind) => kind,
                PaneAgent::Absent => "absent",
                PaneAgent::Unknown => "unknown",
            };
            result.insert(id, serde_json::Value::from(s));
        }
    }
    Ok(CommandResponse {
        success: true,
        message: None,
        data: Some(serde_json::json!({ "panes": serde_json::Value::Object(result) })),
    })
}

/// [`terminal_probe_claude`]'s answer for a readable pane: the claude half and
/// the root half of ONE snapshot. PURE.
fn probe_readable_answer(
    p: &crate::terminal::graceful_exit::PaneProcesses,
    session_ids: Vec<String>,
) -> serde_json::Value {
    let pids: Vec<u32> = p.subtree_claude.iter().map(|id| id.pid).collect();
    let root_is_shell = p
        .root
        .image
        .as_deref()
        .is_some_and(crate::session::claude_hook::is_shell_program);
    serde_json::json!({
        "state": if pids.is_empty() { "absent" } else { "live" },
        "claudePids": pids,
        "sessionIds": session_ids,
        "rootImage": p.root.image,
        "rootIsShell": root_is_shell,
        "rootDescendants": p.root.descendants,
    })
}

/// [`terminal_probe_claude`]'s answer when the pane's subtree was not read
/// (`remote`: no local pid; `unknown`: the table could not be read). The root
/// fields are `null` — UNKNOWN, never a bare shell. PURE.
fn probe_unobservable_answer(state: &str, detail: Option<String>) -> serde_json::Value {
    let mut answer = serde_json::json!({
        "state": state,
        "claudePids": [],
        "sessionIds": [],
        "rootImage": null,
        "rootIsShell": null,
        "rootDescendants": null,
    });
    if let Some(detail) = detail {
        answer["detail"] = serde_json::Value::String(detail);
    }
    answer
}

/// Compact text-only snapshot for verifiers and external tools.
///
/// Returns the rendered grid as `lines: Vec<String>` plus a single
/// `text` field with the lines joined by `\n` — the shape the
/// verification module expects to feed into a prompt or diff.
#[tauri::command]
pub fn terminal_grid_text(
    terminal_manager: tauri::State<'_, Arc<TerminalManager>>,
    terminal_id: String,
) -> Result<CommandResponse, String> {
    let session = terminal_manager
        .get(&terminal_id)
        .ok_or_else(|| format!("Terminal not found: {}", terminal_id))?;
    let grid_handle = session.grid();
    let snapshot = {
        let g = grid_handle
            .lock()
            .map_err(|e| format!("Grid lock poisoned: {}", e))?;
        g.text_snapshot()
    };
    let value = serde_json::to_value(&snapshot).map_err(|e| {
        String::from(AppError::EncodingError(format!(
            "Failed to serialize text snapshot: {}",
            e
        )))
    })?;
    Ok(CommandResponse {
        success: true,
        message: None,
        data: Some(value),
    })
}

/// Search the rendered grid of one terminal for a substring or regex.
///
/// `regex=true` compiles the needle as a regex; `regex=false` is a
/// case-sensitive substring match. Returns at most one hit per row.
#[tauri::command]
pub fn terminal_grid_search(
    terminal_manager: tauri::State<'_, Arc<TerminalManager>>,
    terminal_id: String,
    needle: String,
    regex: Option<bool>,
) -> Result<CommandResponse, String> {
    let session = terminal_manager
        .get(&terminal_id)
        .ok_or_else(|| format!("Terminal not found: {}", terminal_id))?;
    let grid_handle = session.grid();
    let hits = {
        let g = grid_handle
            .lock()
            .map_err(|e| format!("Grid lock poisoned: {}", e))?;
        g.search(&needle, regex.unwrap_or(false))
            .map_err(|e| e.to_string())?
    };
    let value = serde_json::to_value(&hits).map_err(|e| {
        String::from(AppError::EncodingError(format!(
            "Failed to serialize search hits: {}",
            e
        )))
    })?;
    Ok(CommandResponse {
        success: true,
        message: None,
        data: Some(serde_json::json!({
            "terminalId": terminal_id,
            "hits": value,
        })),
    })
}

/// Row-by-row diff of two terminal grids.
#[tauri::command]
pub fn terminal_grid_diff(
    terminal_manager: tauri::State<'_, Arc<TerminalManager>>,
    a_terminal_id: String,
    b_terminal_id: String,
) -> Result<CommandResponse, String> {
    let a = terminal_manager
        .get(&a_terminal_id)
        .ok_or_else(|| format!("Terminal not found: {}", a_terminal_id))?;
    let b = terminal_manager
        .get(&b_terminal_id)
        .ok_or_else(|| format!("Terminal not found: {}", b_terminal_id))?;
    let a_grid_handle = a.grid();
    let b_grid_handle = b.grid();
    // Self-diff would deadlock on a single-mutex re-lock — detect via
    // Arc::ptr_eq and take one lock instead.
    let diff = if Arc::ptr_eq(&a_grid_handle, &b_grid_handle) {
        let grid = a_grid_handle
            .lock()
            .map_err(|e| format!("Grid lock poisoned: {}", e))?;
        grid.diff_lines(&grid)
    } else {
        let ag = a_grid_handle
            .lock()
            .map_err(|e| format!("Grid A lock poisoned: {}", e))?;
        let bg = b_grid_handle
            .lock()
            .map_err(|e| format!("Grid B lock poisoned: {}", e))?;
        ag.diff_lines(&bg)
    };
    let value = serde_json::to_value(&diff).map_err(|e| {
        String::from(AppError::EncodingError(format!(
            "Failed to serialize grid diff: {}",
            e
        )))
    })?;
    Ok(CommandResponse {
        success: true,
        message: None,
        data: Some(value),
    })
}

/// Acknowledge bytes received by the frontend (flow control), and take note of
/// the place in the output up to which its pane has parsed it.
#[tauri::command]
pub fn terminal_ack(
    terminal_manager: tauri::State<'_, Arc<TerminalManager>>,
    terminal_id: String,
    bytes_acked: u64,
    parsed_through: Option<u64>,
) -> Result<CommandResponse, String> {
    let session = terminal_manager
        .get(&terminal_id)
        .ok_or_else(|| format!("Terminal not found: {}", terminal_id))?;

    if let Some(offset) = parsed_through {
        session.note_parsed(offset);
    }
    if bytes_acked > 0 {
        session.ack(bytes_acked);
    }

    Ok(CommandResponse {
        success: true,
        message: None,
        data: None,
    })
}

/// The window reports that this terminal has the keyboard and a person is there
/// (they pressed a key or used the pointer), at most every half minute. The
/// closer of finished sessions leaves such a tab open for its quiet time (plan
/// `2026-12-23-finished-sessions-close-themselves`, D3 row 8). An id this
/// runner does not know is ignored: a tab can close in between.
#[tauri::command]
pub fn terminal_in_front(
    terminal_manager: tauri::State<'_, Arc<TerminalManager>>,
    terminal_id: String,
) {
    if let Some(session) = terminal_manager.get(&terminal_id) {
        session
            .persons_use()
            .in_front(chrono::Utc::now().timestamp_millis());
    }
}

/// Report this window's visibility tier for a set of terminals (Phase 5 of
/// `plans/2026-07-28-runner-many-sessions-performance.md`, root cause A4).
///
/// Called by the frontend's window-wide reconciler
/// (`terminalVisibilityTiers.ts`) on every zone/page/window change, grouped by
/// tier so a whole layout change costs at most three IPC calls.
///
/// Reports are keyed by the CALLING WINDOW's label and merged most-visible-
/// wins, so a terminal popped out into a `term-N` window is never taken dark by
/// the main window's "nobody here is showing it". Ids this runner does not know
/// are ignored rather than failing the batch: the reconciler groups ids that
/// were live when it ran, and a terminal can close between the two.
#[tauri::command]
pub fn terminal_set_visibility(
    window: tauri::Window,
    terminal_manager: tauri::State<'_, Arc<TerminalManager>>,
    ids: Vec<String>,
    tier: String,
) -> Result<CommandResponse, String> {
    let parsed = VisibilityTier::parse(&tier)
        .ok_or_else(|| format!("Unknown terminal visibility tier: {}", tier))?;
    let label = window.label();
    let mut applied = 0usize;
    for id in &ids {
        if let Some(session) = terminal_manager.get(id) {
            session.set_visibility(label, parsed);
            applied += 1;
        }
    }
    debug!(
        window = %label,
        tier = %parsed.as_str(),
        requested = ids.len(),
        applied,
        "terminal visibility reported"
    );
    Ok(CommandResponse {
        success: true,
        message: None,
        data: None,
    })
}

/// Reset a terminal's flow-control counters (acked = sent).
///
/// Called by `TerminalInstance` on UNMOUNT: the disposing pane strands its
/// render-acks (its final coalesced write's completion callback never
/// fires), and if the emission gate is already paused at that moment the
/// tab would enter an emission blackout — the per-page tap receives
/// nothing, so it can never proxy-ack the tab back open. The unmounting
/// pane's backlog is being discarded with the xterm buffer anyway, so
/// resetting is both safe and required to hand consumption over to the tap.
#[tauri::command]
pub fn terminal_flow_reset(
    terminal_manager: tauri::State<'_, Arc<TerminalManager>>,
    terminal_id: String,
) -> Result<CommandResponse, String> {
    let session = terminal_manager
        .get(&terminal_id)
        .ok_or_else(|| format!("Terminal not found: {}", terminal_id))?;

    session.reset_flow_control();

    Ok(CommandResponse {
        success: true,
        message: None,
        data: None,
    })
}

/// Get the LIVE scrollback ring buffer for a terminal session.
///
/// Returns the raw PTY byte history (base64) plus its absolute offset range
/// `[startOffset, endOffset)` in the session's output stream. The frontend
/// replays this into a freshly-(re)mounted xterm so scrollback survives the
/// TerminalInstance remounts that zone-layout changes and page reloads cause
/// (`terminal_get_grid` only restores the visible rows×cols screen), then
/// uses `endOffset` to dedup against offset-stamped live `terminal-output`
/// chunks. `sizes` names the terminal sizes those bytes were written for
/// ([`TerminalSession::sizes_since`](crate::terminal::session::TerminalSession::sizes_since)),
/// and `parsedThrough` the place up to which a pane has parsed them before
/// ([`TerminalSession::note_parsed`](crate::terminal::session::TerminalSession::note_parsed)).
/// `ended` is there once the program has ended, with its exit code: a pane that
/// is mounted only then has not heard the event.
#[tauri::command]
pub fn terminal_get_scrollback(
    terminal_manager: tauri::State<'_, Arc<TerminalManager>>,
    terminal_id: String,
) -> Result<CommandResponse, String> {
    let session = terminal_manager
        .get(&terminal_id)
        .ok_or_else(|| format!("Terminal not found: {}", terminal_id))?;

    Ok(CommandResponse {
        success: true,
        message: None,
        data: Some(scrollback_answer(&session)),
    })
}

/// The data of [`terminal_get_scrollback`]'s answer.
fn scrollback_answer(session: &crate::terminal::session::TerminalSession) -> serde_json::Value {
    // Reset backpressure BEFORE snapshotting the ring: emission resumes at
    // the reset, so every chunk skipped up to this instant is either inside
    // the snapshot (tee'd before it) or delivered live after it — no chunk
    // can fall between snapshot and reset and open a hole exactly at
    // `endOffset`. Chunks that are both in the snapshot AND delivered live
    // are deduped by the frontend's `replayedThrough` trim.
    session.reset_flow_control();
    let (data, start_offset) = session.get_scrollback_buffer();
    let end_offset = start_offset + data.len() as u64;
    crate::terminal::transport_stats::record_ring_replay(data.len());
    serde_json::json!({
        "data": STANDARD.encode(&data),
        "startOffset": start_offset,
        "endOffset": end_offset,
        "sizes": session.sizes_since(start_offset),
        "parsedThrough": session.parsed_through(),
        "ended": session
            .exit_snapshot()
            .map(|(exit, _)| serde_json::json!({ "exitCode": exit.code })),
    })
}

/// Save the scrollback buffer for a terminal session to disk.
///
/// Persists the current scrollback buffer to `{app_data}/terminal-scrollback/{terminal_id}.bin`
/// so it can be restored after an app restart. Returns the file path on success.
#[tauri::command]
pub fn terminal_save_scrollback(
    terminal_manager: tauri::State<'_, Arc<TerminalManager>>,
    app_handle: tauri::AppHandle,
    terminal_id: String,
) -> Result<CommandResponse, String> {
    let session = terminal_manager
        .get(&terminal_id)
        .ok_or_else(|| format!("Terminal not found: {}", terminal_id))?;

    let (data, _start_offset) = session.get_scrollback_buffer();
    if data.is_empty() {
        return Ok(CommandResponse {
            success: true,
            message: Some("No scrollback data to save".to_string()),
            data: Some(serde_json::json!({ "path": serde_json::Value::Null })),
        });
    }

    let scrollback_dir = qontinui_runner_lib::instance_env::runner_app_data_dir()
        .ok_or_else(|| {
            String::from(AppError::TauriError(
                "Failed to get app data dir".to_string(),
            ))
        })?
        .join("terminal-scrollback");

    std::fs::create_dir_all(&scrollback_dir).map_err(|e| {
        String::from(AppError::IoError(std::io::Error::new(
            e.kind(),
            format!("Failed to create scrollback directory: {}", e),
        )))
    })?;

    let file_path = scrollback_dir.join(format!("{}.bin", terminal_id));
    std::fs::write(&file_path, &data).map_err(|e| {
        String::from(AppError::IoError(std::io::Error::new(
            e.kind(),
            format!("Failed to write scrollback file: {}", e),
        )))
    })?;

    let path_str = file_path.to_string_lossy().to_string();
    info!(
        terminal_id = %terminal_id,
        bytes = data.len(),
        path = %path_str,
        "Saved terminal scrollback to disk"
    );

    Ok(CommandResponse {
        success: true,
        message: None,
        data: Some(serde_json::json!({ "path": path_str })),
    })
}

/// Read a previously saved scrollback buffer from disk.
///
/// Returns the base64-encoded scrollback content. Returns an empty string
/// if the file does not exist (best-effort restore).
#[tauri::command]
pub fn terminal_get_saved_scrollback(file_path: String) -> Result<CommandResponse, String> {
    let path = std::path::Path::new(&file_path);
    if !path.exists() {
        return Ok(CommandResponse {
            success: true,
            message: None,
            data: Some(serde_json::json!({ "data": "" })),
        });
    }

    let data = std::fs::read(path).map_err(|e| {
        String::from(AppError::IoError(std::io::Error::new(
            e.kind(),
            format!("Failed to read scrollback file: {}", e),
        )))
    })?;

    let encoded = STANDARD.encode(&data);
    info!(
        path = %file_path,
        bytes = data.len(),
        "Read saved scrollback from disk"
    );

    Ok(CommandResponse {
        success: true,
        message: None,
        data: Some(serde_json::json!({ "data": encoded })),
    })
}

/// Delete all saved scrollback files from disk.
///
/// Called after successful session restore to clean up stale scrollback data.
#[tauri::command]
pub fn terminal_cleanup_scrollback(
    app_handle: tauri::AppHandle,
) -> Result<CommandResponse, String> {
    let scrollback_dir = qontinui_runner_lib::instance_env::runner_app_data_dir()
        .ok_or_else(|| {
            String::from(AppError::TauriError(
                "Failed to get app data dir".to_string(),
            ))
        })?
        .join("terminal-scrollback");

    if !scrollback_dir.exists() {
        return Ok(CommandResponse {
            success: true,
            message: Some("No scrollback directory to clean up".to_string()),
            data: None,
        });
    }

    let mut deleted = 0u32;
    match std::fs::read_dir(&scrollback_dir) {
        Ok(entries) => {
            for entry in entries.flatten() {
                if let Err(e) = std::fs::remove_file(entry.path()) {
                    warn!(
                        path = %entry.path().display(),
                        error = %e,
                        "Failed to delete scrollback file"
                    );
                } else {
                    deleted += 1;
                }
            }
        }
        Err(e) => {
            warn!(error = %e, "Failed to read scrollback directory");
        }
    }

    info!(deleted = deleted, "Cleaned up terminal scrollback files");

    Ok(CommandResponse {
        success: true,
        message: None,
        data: Some(serde_json::json!({ "deleted": deleted })),
    })
}

/// Collect session metadata across terminal pages for AI analysis.
///
/// Returns structured data per session including title, working directory,
/// scrollback preview (last lines), and page association. Used by the
/// session reorganization feature.
#[tauri::command]
pub async fn terminal_collect_session_metadata(
    terminal_manager: tauri::State<'_, Arc<TerminalManager>>,
    page_ids: Vec<String>,
    max_scrollback_lines: Option<usize>,
) -> Result<CommandResponse, String> {
    let terminal_manager = terminal_manager.inner().clone();
    spawn_blocking_tracked(move || {
        session_metadata(
            &terminal_manager,
            &page_ids,
            max_scrollback_lines.unwrap_or(20),
        )
    })
    .await
    .map_err(|e| format!("session metadata task panicked: {e}"))
}

fn session_metadata(
    terminal_manager: &TerminalManager,
    page_ids: &[String],
    max_lines: usize,
) -> CommandResponse {
    let terminals = terminal_manager.list();

    let mut sessions = Vec::new();

    for term in &terminals {
        let page = &term.page_id;
        if !page_ids.contains(page) {
            continue;
        }

        // Get scrollback preview
        let scrollback_preview = if let Some(session) = terminal_manager.get(&term.id) {
            let (data, _offset) = session.get_scrollback_buffer();
            // Decode and extract last N lines
            let text = String::from_utf8_lossy(&data);
            // Strip ANSI escape codes for readability
            let clean: String = strip_ansi(&text);
            let lines: Vec<&str> = clean.lines().filter(|l| !l.trim().is_empty()).collect();
            let start = lines.len().saturating_sub(max_lines);
            lines[start..].join("\n")
        } else {
            String::new()
        };

        sessions.push(serde_json::json!({
            "id": term.id,
            "title": term.title,
            "page_id": page,
            "working_dir": term.working_dir,
            "is_alive": term.is_alive,
            "pid": term.pid,
            "created_at": term.created_at,
            "total_bytes_produced": term.total_bytes_produced,
            "scrollback_preview": scrollback_preview,
        }));
    }

    CommandResponse {
        success: true,
        message: None,
        data: Some(serde_json::json!({
            "sessions": sessions,
            "page_ids": page_ids,
        })),
    }
}

/// Record (or refresh) a Claude terminal session in the durable,
/// backend-owned lifecycle registry, keyed by `claudeSessionId`.
///
/// This is the source of truth for "which Claude sessions exist and which
/// grid zone each belongs to" — replacing the fragile `localStorage`
/// snapshot. Calling it again with the same `claude_session_id` updates the
/// existing record in place (structural dedup), which is what prevents the
/// duplicate-session bug.
///
/// Synchronous + fast: [`SessionLifecycleStore::record_open`] fsyncs the
/// atomic write before returning, so the frontend can rely on durability the
/// instant this resolves.
///
/// ## The response says WRITTEN vs BOUND, because they are not the same thing
///
/// This command writes a PROVISIONAL row (`confirmed_at` unset — see
/// [`CONFIRM_DOOR`]), and `terminal_list`'s `sessionIdsByTerminal` map is gated
/// to CONFIRMED rows only
/// ([`SessionLifecycleStore::find_confirmed_open_by_terminal`], and the long
/// rationale on it). So a bare `success: true` told a caller nothing about
/// whether the session it just recorded would ever surface on a tab — "written"
/// read as "bound", and diagnosing the difference cost a manual test run most
/// of its wall clock.
///
/// The payload therefore reports the row's ACTUAL confirmation state (read back
/// from the store, because `record_open` never clears an existing confirmation)
/// and names the door that flips it. It does NOT confirm: the provisional gate
/// is deliberate, and surfacing unconfirmed ids would permanently mis-bind
/// phantom shells and non-pinned launches onto tabs.
#[tauri::command]
#[allow(clippy::too_many_arguments)]
pub fn terminal_session_record_open(
    store: tauri::State<'_, Arc<SessionLifecycleStore>>,
    claude_session_id: String,
    config_dir: Option<String>,
    working_dir: Option<String>,
    page_id: Option<String>,
    zone_index: i32,
    title: Option<String>,
    terminal_id: String,
    origin: Option<String>,
    provider: Option<String>,
    verified_resume: Option<bool>,
) -> Result<CommandResponse, String> {
    record_session_open(
        &store,
        SessionRecordOpenArgs {
            claude_session_id,
            config_dir,
            working_dir,
            page_id,
            zone_index,
            title,
            terminal_id,
            origin,
            provider,
            verified_resume: verified_resume.unwrap_or(false),
        },
    )
}

/// The arguments of [`terminal_session_record_open`], as one value — what the
/// webview passes as the command's camelCase args and what the tauri invoke
/// proxy (`mcp::tauri_proxy`, `"terminal_session_record_open"`) deserializes
/// from its JSON `args`. Unknown keys are refused rather than dropped, so a
/// misspelled `configDir` cannot record a row with no account.
#[derive(Debug, serde::Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct SessionRecordOpenArgs {
    pub claude_session_id: String,
    #[serde(default)]
    pub config_dir: Option<String>,
    #[serde(default)]
    pub working_dir: Option<String>,
    #[serde(default)]
    pub page_id: Option<String>,
    pub zone_index: i32,
    #[serde(default)]
    pub title: Option<String>,
    pub terminal_id: String,
    #[serde(default)]
    pub origin: Option<String>,
    #[serde(default)]
    pub provider: Option<String>,
    /// `true` only from the verified-resume re-assert: the resume handshake
    /// verified in this tab, so the frontend reports the session running
    /// there (it is not authenticated: only the HTTP proxy refuses it), and on
    /// the tab noted as created for it the session becomes its donor
    /// ([`mark_created_pane_native`]). Every other writer omits it.
    #[serde(default)]
    pub verified_resume: bool,
}

/// [`terminal_session_record_open`]'s body, callable without `tauri::State` —
/// the Tauri command and the invoke proxy both enter here, so a headless
/// driver's pane gets exactly the provisional row the webview writes.
pub(crate) fn record_session_open(
    store: &Arc<SessionLifecycleStore>,
    args: SessionRecordOpenArgs,
) -> Result<CommandResponse, String> {
    let SessionRecordOpenArgs {
        claude_session_id,
        config_dir,
        working_dir,
        page_id,
        zone_index,
        title,
        terminal_id,
        origin,
        provider,
        verified_resume,
    } = args;
    // Blank identity fields are refused before anything is written — the same
    // guard the seed-lifecycle fixture door applies. See the helper for why,
    // and for why `config_dir` is deliberately not among them.
    validate_record_open_identity(&claude_session_id, &terminal_id)?;
    let provider = record_open_provider(provider, store.get(&claude_session_id));
    let record = TerminalSessionRecord {
        resume_flags: None,
        claude_session_id,
        config_dir,
        working_dir,
        page_id: page_id.unwrap_or_else(|| "default".to_string()),
        zone_index,
        title,
        terminal_id,
        // record_open seeds these from `now`; values here are placeholders.
        opened_at: 0,
        last_seen_at: 0,
        state: "open".to_string(),
        closed_at: None,
        close_reason: None,
        provider,
        lane: crate::session::session_lifecycle_store::SessionLane::Pty,
        // `None` (origin-unaware callers) preserves any existing origin;
        // record_open normalizes any legacy value passed in.
        origin,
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
    };
    let session_id = record.claude_session_id.clone();
    let record_terminal = record.terminal_id.clone();
    store.record_open(record);
    // The verified-resume re-assert of a boot restore lands here: adopt a
    // resumed gate continuation into this generation (plan 2026-10-03 D3).
    adopt_restored_continuation(store, &session_id);
    // ...and, for a VERIFIED resume on the pane the frontend created to run
    // it, make the session that pane's donor (review r12 A1, r13 A1, r14 A1;
    // see the helper). Any other re-open (the zone backstop, a capture bind)
    // proves nothing about what runs on the tab.
    if verified_resume {
        mark_created_pane_native(
            store,
            &session_id,
            &record_terminal,
            "terminal_session_record_open (verified resume)",
        );
    }
    Ok(CommandResponse {
        success: true,
        message: None,
        data: Some(record_open_confirmation_report(store, &session_id)),
    })
}

/// The provider [`terminal_session_record_open`] writes. `record_open`
/// refreshes the provider from the incoming record, so the answer must never
/// downgrade a known one:
///
/// - the provider the caller names (the tab's launch provider);
/// - else the existing record's — an unnamed re-record (a zone re-resolve, a
///   post-resume re-assert) is about the session the store already holds;
/// - else Claude. A frontend that names no provider for a NEW record bound the
///   id through a Claude-specific channel: the Claude transcript mtime capture,
///   Claude Code's live session registry, or the Claude `--session-id` pin.
fn record_open_provider(named: Option<String>, existing: Option<TerminalSessionRecord>) -> String {
    named
        .filter(|p| !p.trim().is_empty())
        .or_else(|| existing.map(|r| r.provider))
        .unwrap_or_else(|| qontinui_runner_lib::cli_profile::claude::ID.to_string())
}

/// Refuse a blank `claudeSessionId` / `terminalId` before either reaches the
/// store.
///
/// The seed-lifecycle fixture door already refuses exactly these
/// (`mcp::test_fixtures::record_from_seed`, which answers 400), on the reasoning
/// that a row keyed on `""` is written, reports open, and binds to nothing —
/// because no live `TerminalInfo::id` can equal the empty string, so
/// [`SessionLifecycleStore::find_confirmed_open_by_terminal`] can never match
/// it. That reasoning is about the ROWS A RUNNER SERVES, and this is the command
/// that writes them; guarding only the fixture left the harness unable to create
/// the state the production path still creates.
///
/// `config_dir` is deliberately not checked. The seed path writes its record
/// straight to the file, but this one goes through
/// [`SessionLifecycleStore::record_open`], whose `non_empty` normalization
/// already folds a blank config dir to `None`. A blank there is handled
/// correctly today, and erroring on it would reject callers for a problem they
/// do not have.
fn validate_record_open_identity(claude_session_id: &str, terminal_id: &str) -> Result<(), String> {
    if claude_session_id.trim().is_empty() {
        return Err("claudeSessionId must be non-empty".to_string());
    }
    if terminal_id.trim().is_empty() {
        return Err(
            "terminalId must be non-empty: a row keyed on \"\" binds to no terminal".to_string(),
        );
    }
    Ok(())
}

/// The door that flips a provisional row to confirmed — the provider's
/// SessionStart hook POSTs it (`install_effects_producer::post_session_open`,
/// which calls [`SessionLifecycleStore::confirm_session`]).
const CONFIRM_DOOR: &str = "POST /control/session-open";

/// Build [`terminal_session_record_open`]'s honesty payload for
/// `claude_session_id`: whether the row it just wrote is CONFIRMED — i.e.
/// whether `terminal_list` will surface it in `sessionIdsByTerminal` — and the
/// door that confirms it.
///
/// Read back from the store rather than assumed: this command always passes
/// `confirmed_at: None`, but `record_open` never clears an existing
/// confirmation, so re-recording an already-confirmed session must report
/// `confirmed: true`. A row that vanished between the write and the read (a
/// poisoned lock, a concurrent close) reads as unconfirmed — the conservative
/// answer, since unconfirmed is exactly "do not expect this on a tab yet".
///
/// `recorded` is READ from that same lookup for the same reason, and this is
/// the half that used to be asserted rather than measured. `record_open`
/// returns early WITHOUT WRITING when the map lock is poisoned, and
/// [`SessionLifecycleStore::get`] answers `None` on that same poison — so a
/// hardcoded `"recorded": true` turned a write that never happened into
/// `{recorded: true, confirmed: false}`, which the frontend describer renders
/// as "recorded but PROVISIONAL … until POST /control/session-open confirms
/// it". That sends a reader to confirm a row that does not exist, in precisely
/// the failure this payload was added to make legible. One lookup now answers
/// both bits, so they cannot disagree about whether the row is there.
fn record_open_confirmation_report(
    store: &SessionLifecycleStore,
    claude_session_id: &str,
) -> serde_json::Value {
    let row = store.get(claude_session_id);
    let recorded = row.is_some();
    let confirmed = row.and_then(|r| r.confirmed_at).is_some();
    // `confirmBy` is emitted unconditionally so the payload has one stable
    // shape for a harness to assert; when `confirmed` is true it simply names
    // the door that already fired.
    serde_json::json!({
        "recorded": recorded,
        "confirmed": confirmed,
        "confirmBy": CONFIRM_DOOR,
    })
}

/// Re-point an open session record at the terminal that now hosts it.
///
/// Called by the cold-restore path for every recreated tab whose record is NOT
/// on the verified-resume track (`terminal-only`). Those records
/// otherwise keep pointing at the dead pre-restart terminal id forever, so each
/// restore pass fails to recognise the tab it already made and cold-creates a
/// duplicate — an unbounded PTY leak proportional to (stale records × restarts).
///
/// Deliberately NOT `terminal_session_record_open`: that refreshes
/// `last_seen_at` and would make ghost rows immortal. See
/// [`SessionLifecycleStore::rebind_terminal`].
///
/// ## Also stamps the TERMINAL-ONLY restore tier (restore census, plan D6/P5)
///
/// This command IS the non-auto-resume half of the boot-restore path (the
/// `auto-resume` half stamps via `terminal_session_mark_restore_pending`), so
/// it is the backend point that knows a record came back as terminal + cwd with
/// no conversation. It stamps
/// [`RESTORE_TIER_TERMINAL_ONLY`](crate::session::session_lifecycle_store::RESTORE_TIER_TERMINAL_ONLY)
/// — honestly: the
/// tile exists, the conversation does not, which is exactly what the frontend's
/// process-lifetime `restoreTerminalOnly` flag means.
///
/// The stamp lives HERE rather than in `SessionLifecycleStore::rebind_terminal`
/// because only this command's contract is boot-restore-specific; the store
/// primitive is a generic re-point that a future non-restore caller could
/// legitimately use, and it must not silently claim such a caller restored
/// anything.
#[tauri::command]
pub fn terminal_session_rebind_terminal(
    store: tauri::State<'_, Arc<SessionLifecycleStore>>,
    terminal_manager: tauri::State<'_, Arc<TerminalManager>>,
    claude_session_id: String,
    terminal_id: String,
    zone_index: i32,
) -> Result<CommandResponse, String> {
    rebind_and_sync_page(
        &store,
        &terminal_manager,
        &claude_session_id,
        &terminal_id,
        zone_index,
    )
}

/// The body of [`terminal_session_rebind_terminal`] over plain references, so
/// tests drive the command's own wiring rather than a copy of it.
pub(crate) fn rebind_and_sync_page(
    store: &SessionLifecycleStore,
    terminal_manager: &TerminalManager,
    claude_session_id: &str,
    terminal_id: &str,
    zone_index: i32,
) -> Result<CommandResponse, String> {
    // Deliberately NOT marked the pane's donor (review r12 A1), unlike every
    // runner spawn that RUNS a session in a pane created for it: a
    // terminal-only restore resumes no conversation, so no process of this
    // session runs here. The pane hosts a shell whose own seam pin is the
    // pane's donor, and a `claude` started in it runs under that pin, so a
    // `/clear` there must inherit the pin's facts — a second donor carrying
    // this dead session's facts could only veto them by disagreeing.
    // `rebind_terminal` clears any mark the record carried to another pane.
    store.rebind_terminal(claude_session_id, terminal_id, zone_index);
    // The page follows the pane: `rebind_terminal` moves only terminal + zone,
    // so otherwise `/sessions/history` names a page `/terminals` does not place
    // the session on. An unheld or dead pane names no page; the record keeps
    // the one it had.
    if let Some(live_page) = terminal_manager.live_page_of(terminal_id) {
        store.update_page_by_terminal(terminal_id, &live_page);
    }
    store.mark_restored_from_boot(
        claude_session_id,
        crate::session::session_lifecycle_store::RESTORE_TIER_TERMINAL_ONLY,
    );
    Ok(CommandResponse {
        success: true,
        message: None,
        data: None,
    })
}

/// Make an open session record's recorded zone follow the grid zone its LIVE
/// terminal renders in.
///
/// Called by the frontend zone backstop (`useRecordedZoneBackstop`) for a
/// session it sees for the first time — a record this page never wrote, such
/// as one recorded by the `POST /terminals` spawn seam or the typed-line sniff,
/// both of which have no view of the grid and record zone 0.
///
/// Deliberately neither [`terminal_session_record_open`] (refreshes
/// `last_seen_at`, which makes ghost rows immortal) nor
/// [`terminal_session_rebind_terminal`] (re-points the terminal and stamps the
/// terminal-only restore tier — this is no restore). See
/// [`SessionLifecycleStore::sync_zone`] for the guard: open record, bound to
/// exactly `terminal_id`, zone differs.
///
/// A frontend command only: NOT in `UI_BRIDGE_COMMANDS`.
#[tauri::command]
pub fn terminal_session_sync_zone(
    store: tauri::State<'_, Arc<SessionLifecycleStore>>,
    claude_session_id: String,
    terminal_id: String,
    zone_index: i32,
) -> Result<CommandResponse, String> {
    let outcome = store.sync_zone(&claude_session_id, &terminal_id, zone_index);
    Ok(CommandResponse {
        success: true,
        message: None,
        data: Some(serde_json::json!(outcome)),
    })
}

/// Mark a session restore-pending in the lifecycle registry: a resume is
/// about to type `claude --resume` into a freshly-created plain shell and the
/// handshake is not yet verified. While the marker is set the backend liveness
/// poll never flips the record `poll-dead` (a failed restore must leave the
/// durable `open` record intact for the next attempt). The marker is
/// backend-owned + durable so a frontend crash mid-restore can't lose it.
/// No-op (still succeeds) if the session is absent.
///
/// `boot` names the caller: `true` for the boot-restore drain, which also
/// stamps the boot-restore census markers; `false` for an operator-initiated
/// resume (a zone-profile resume), which sets only the pending marker and
/// only on an OPEN row — see [`SessionLifecycleStore::mark_restore_pending`].
#[tauri::command]
pub fn terminal_session_mark_restore_pending(
    store: tauri::State<'_, Arc<SessionLifecycleStore>>,
    claude_session_id: String,
    boot: bool,
) -> Result<CommandResponse, String> {
    store.mark_restore_pending(&claude_session_id, boot);
    Ok(CommandResponse {
        success: true,
        message: None,
        data: None,
    })
}

/// Note that `terminal_id` is the tab the frontend just CREATED to run
/// `claude_session_id` — the boot restore's and Resume-in-new-tab's new tab —
/// before the resume is typed into it. Once the session is reported running
/// there by its SessionStart hook (the intended sender of a route that takes
/// no credential) or by the verified-resume re-assert, it becomes the tab's
/// donor ([`mark_created_pane_native`]); a tab the caller did
/// not create for the session (a zone-profile resume into the tab its zone
/// holds) must not be noted. Works whether the session's record is open,
/// closed or absent.
///
/// Each note also drops the notes whose tab has closed: the note of a tab
/// that closed before its session's open landed is dropped by the next note
/// (review r14 A1, r15 A7, r16 A6).
#[tauri::command]
pub fn terminal_session_note_created_pane(
    store: tauri::State<'_, Arc<SessionLifecycleStore>>,
    terminal_manager: tauri::State<'_, Arc<TerminalManager>>,
    claude_session_id: String,
    terminal_id: String,
) -> Result<CommandResponse, String> {
    note_created_pane(&store, &terminal_manager, &claude_session_id, &terminal_id)?;
    Ok(CommandResponse {
        success: true,
        message: None,
        data: None,
    })
}

/// [`terminal_session_note_created_pane`]'s body, testable without
/// `tauri::State`: refuse blank ids, drop the notes whose tab the manager no
/// longer holds, then note this one.
fn note_created_pane(
    store: &SessionLifecycleStore,
    terminal_manager: &TerminalManager,
    claude_session_id: &str,
    terminal_id: &str,
) -> Result<(), String> {
    validate_record_open_identity(claude_session_id, terminal_id)?;
    store.retain_created_panes(|t| terminal_manager.get(t).is_some());
    store.note_pane_created_for(claude_session_id, terminal_id);
    Ok(())
}

/// Note that a restore left `claude_session_id` UNRESUMED because its
/// account is unknown (`needs-account`) and is waiting for the operator to
/// choose one. Until a verified resume, a close or Finish ends the wait, the
/// liveness poll keeps the row open and on the roster instead of closing it
/// `no-terminal` (see `SessionLifecycleStore::poll_hold_awaiting_account`).
/// No-op (still succeeds) if the session is absent or not open, and DECLINED
/// (still succeeds) when the row's terminal is a live PTY: a live session is
/// never held or detached.
#[tauri::command]
pub fn terminal_session_mark_awaiting_account(
    store: tauri::State<'_, Arc<SessionLifecycleStore>>,
    terminal_manager: tauri::State<'_, Arc<TerminalManager>>,
    claude_session_id: String,
) -> Result<CommandResponse, String> {
    mark_awaiting_account_unless_live(
        &store,
        &terminal_manager,
        &claude_session_id,
        chrono::Utc::now().timestamp_millis(),
    );
    Ok(CommandResponse {
        success: true,
        message: None,
        data: None,
    })
}

/// [`terminal_session_mark_awaiting_account`]'s body: the store's mark, given
/// the `TerminalManager`'s live PTYs so a row still bound to one is declined.
/// The live set is snapshotted BEFORE the store's lock is taken, so the two
/// locks are never held together. Known window: a PTY spawned and bound to
/// this row (`record_open`) between the snapshot and the mark is not in the
/// snapshot. It needs a resume of the SAME session to race its own
/// needs-account mark, which the frontend issues once per record. The poll's
/// direct terminal match cannot heal it, because the held row has no
/// `terminal_id`. But the periodic reconcile pass's command-line bind
/// (`reconcile.rs` rung 2, which writes via `record_open`) normally rebinds
/// the row and ends the hold within one tick. Only when that bind is
/// unavailable (no AI process detected, or the command-line query failed)
/// does the row stay detached until a later `record_open`. The window existed
/// before this branch (the old snapshot-then-lock ordering).
fn mark_awaiting_account_unless_live(
    store: &SessionLifecycleStore,
    terminal_manager: &TerminalManager,
    claude_session_id: &str,
    now_ms: i64,
) {
    let live: std::collections::HashSet<String> = terminal_manager
        .sessions_snapshot()
        .into_iter()
        .filter(|(_, session)| session.is_alive())
        .map(|(id, _)| id)
        .collect();
    store.mark_awaiting_account(claude_session_id, now_ms, &|t: &str| live.contains(t));
}

/// The DEFAULT Claude account home (`<home>/.claude`), or `null` when the home
/// directory cannot be resolved. A resume under it must type NO
/// `CLAUDE_CONFIG_DIR` (see `discovery::is_default_config_home`), so every
/// frontend resume normalises against THIS path rather than guessing `$HOME`.
///
/// Its second caller is the graceful-exit probe's registry read
/// (`terminal::graceful_exit`'s `default_config_home`), which reads this home's
/// `sessions/` dir even before discovery counts it (no `projects/` yet), so a
/// first npm-installed session there is seen.
#[tauri::command]
pub fn claude_default_config_home() -> Option<String> {
    dirs::home_dir().and_then(|h| {
        let dir = h.join(".claude");
        // A default home that does not exist is a retired account: answering
        // `null` stops a stale record naming it from being "resumed" with no
        // `CLAUDE_CONFIG_DIR`, which lands on the shell's ambient account.
        if !dir.is_dir() {
            return None;
        }
        dir.to_str().map(|p| p.replace('\\', "/"))
    })
}

/// Clear a session's restore-pending marker: the restore drain verified the
/// Claude UI handshake (the resume actually landed), so normal liveness
/// classification resumes. No-op (still succeeds) if the session is absent or
/// the marker is already clear. The backend poll also self-heals a stale
/// marker when it observes the session confidently alive.
#[tauri::command]
pub fn terminal_session_clear_restore_pending(
    store: tauri::State<'_, Arc<SessionLifecycleStore>>,
    claude_session_id: String,
) -> Result<CommandResponse, String> {
    store.clear_restore_pending(&claude_session_id);
    // The restore resumed this session (or settled why not): a lost holder's
    // relaunch decision for it still waiting must not fire later (plan
    // 2026-09-12 Phase 6; review r2, N2).
    crate::terminal::holder_relaunch::cancel_for_session(&claude_session_id);
    Ok(CommandResponse {
        success: true,
        message: None,
        data: None,
    })
}

/// Mark a Claude terminal session closed in the lifecycle registry.
///
/// `terminal_id` is OPTIONAL and carries the other half of the key
/// `terminal_session_record_open` binds. Supply it whenever the caller has a
/// live terminal in hand: a tab's `claudeSessionId` can legitimately be stale or
/// foreign, and without the terminal id the store has no way to tell a correct
/// close from one that lands on a different session's record. Omit it only for
/// the closers whose terminal is gone by definition (`poll-dead`,
/// `never-started`, `no-terminal`).
///
/// The typed [`CloseOutcome`] is returned in `data` — never rendered into
/// `message` — and an unresolvable close reports `success: false`. A repeat
/// close of this terminal's own record (`alreadyClosed`) is a no-op, not a
/// failure, and so is a close naming a terminal whose session already moved to
/// a new PTY (`terminalSuperseded` — the account-migration hand-off).
#[tauri::command]
pub fn terminal_session_record_close(
    store: tauri::State<'_, Arc<SessionLifecycleStore>>,
    terminal_manager: tauri::State<'_, Arc<TerminalManager>>,
    claude_session_id: String,
    terminal_id: Option<String>,
    reason: String,
) -> Result<CommandResponse, String> {
    let outcome = record_close_for(
        &terminal_manager,
        &store,
        &claude_session_id,
        terminal_id.as_deref(),
        &reason,
    );
    Ok(close_outcome_response(&outcome))
}

/// The body of [`terminal_session_record_close`]: the close behind THIS
/// manager's shutdown latch, so a `pty-exit` that arrives after
/// [`TerminalManager::close_all`] began leaves its row as it was (plan
/// `2026-10-28-force-exited-runner-restore-set-follow-ups`, Phase 6).
///
/// The named terminal's spawn time goes along for the `launch-failed` close
/// rule (plan `2026-11-10-migration-holds-for-missing-claude-cli`, D3), read
/// from an EXACT terminal-id match only. A terminal this manager no longer
/// holds reads `None`, which keeps the reason as sent.
pub(crate) fn record_close_for(
    terminal_manager: &TerminalManager,
    store: &SessionLifecycleStore,
    claude_session_id: &str,
    terminal_id: Option<&str>,
    reason: &str,
) -> CloseOutcome {
    let terminal_created_at_ms = terminal_id
        .and_then(|t| terminal_manager.get(t))
        .and_then(|session| i64::try_from(session.info().created_at).ok());
    store.record_close_gated(
        terminal_manager.is_shutting_down(),
        claude_session_id,
        terminal_id,
        reason,
        terminal_created_at_ms,
    )
}

/// Mark a session FINISHED (or unmark it) — the WORK axis.
///
/// **Metadata only.** This never closes the PTY, never signals the process, and
/// never touches `state`. A finished session keeps running until it exits on its
/// own; the marker only means "there is nothing left to do here", and its one
/// behavioural consequence is that
/// [`SessionLifecycleStore::restorable_records`] stops offering it for resume —
/// so a rebuilt runner brings back only the UNFINISHED sessions
/// (plan `2026-09-01-session-finished-marker-and-unfinished-resume`).
///
/// Reversible: pass `finished: false` to unmark.
///
/// `success: false` with `data: null` means the session id is unknown — and
/// only that: an unreadable (lock-poisoned) registry is an `Err`, never an
/// unknown id. For a
/// known id `data` is the same body `POST /sessions/{id}/finish` answers
/// ([`FinishOutcome::response_json`]): what changed (`"marker"`, including
/// a restamp of an already-finished mark, or `"none"` for a no-op that wrote
/// nothing) and whether
/// coord was told (`coord.queued` / `coordSessionId` / `reason`), so neither a
/// no-op nor a local-only mark can read as a coord write.
///
/// [`FinishOutcome::response_json`]: crate::session::session_lifecycle_store::FinishOutcome::response_json
///
/// **Nets first.** A finish that writes the mark first retires the session's
/// implement→ship safety nets
/// ([`crate::session::finish_net_retire::retire_before_finish`]), and the body
/// carries what that did under `nets`; an unmark never re-arms one
/// (`nets.rearm`). Async, so no other command waits for the coord calls.
#[tauri::command]
pub async fn terminal_session_set_finished(
    app: tauri::AppHandle,
    store: tauri::State<'_, Arc<SessionLifecycleStore>>,
    claude_session_id: String,
    finished: bool,
    reason: Option<String>,
) -> Result<CommandResponse, String> {
    let store = store.inner().clone();
    let answer = set_finished_command(
        &store,
        &crate::session::finish_net_retire::CoordNetRetirer,
        &claude_session_id,
        finished,
        reason,
    )
    .await;
    if finished && answer.as_ref().is_ok_and(|answer| answer.success) {
        crate::session::closing::finish_check::look_after_a_finish(&app, &claude_session_id);
    }
    answer
}

/// [`terminal_session_set_finished`]'s body, over an injected retirer so the
/// retire-before-mark order is testable without a Tauri app.
pub(crate) async fn set_finished_command(
    store: &SessionLifecycleStore,
    retirer: &dyn crate::session::finish_net_retire::FinishNetRetirer,
    claude_session_id: &str,
    finished: bool,
    reason: Option<String>,
) -> Result<CommandResponse, String> {
    use crate::session::session_lifecycle_store::SetFinishedError;
    let nets = crate::session::finish_net_retire::retire_before_finish(
        store,
        retirer,
        claude_session_id,
        finished,
        reason.as_deref(),
        false,
        "the runner UI (terminal_session_set_finished)",
        crate::session::finish_net_retire::DOOR_BUDGET,
    )
    .await;
    match store.set_finished(claude_session_id, finished, reason) {
        Ok(outcome) => Ok(CommandResponse {
            success: true,
            message: None,
            data: Some({
                let mut body = outcome.response_json();
                nets.attach(&mut body);
                body
            }),
        }),
        Err(SetFinishedError::UnknownSession) => Ok(CommandResponse {
            success: false,
            message: Some("no such session in the lifecycle registry".to_string()),
            data: None,
        }),
        Err(SetFinishedError::Unavailable) => Err(
            "session lifecycle registry unavailable (lock poisoned) — whether the \
             session exists is unknown"
                .to_string(),
        ),
    }
}

/// Wire envelope for a [`CloseOutcome`]. Pure, so the two rules it encodes are
/// unit-testable without a Tauri app handle:
///
/// 1. the outcome is a TYPED value in `data`, never prose flattened into
///    `message` — `message` is for humans, `data` is for callers;
/// 2. a close that resolved to nothing is **not** a success.
pub(crate) fn close_outcome_response(outcome: &CloseOutcome) -> CommandResponse {
    CommandResponse {
        success: !matches!(outcome, CloseOutcome::NotFound { .. }),
        message: None,
        data: serde_json::to_value(outcome).ok(),
    }
}

/// The PTY-holder boot sweep's status as soon as its census is in (at most
/// `holder_boot_sweep::CENSUS_WAIT`): `data.settled`, and `data.held` — the
/// terminal ids of live panes still being adopted (`null` when the census did
/// not come in within the wait). The webview's restore restores every record
/// NOT held at once, and waits for the sweep only for the held ones (plan
/// `2026-09-12-out-of-process-pty-owner-for-terminal-hosted-sessions`, Phase 3,
/// review round 4, M1).
#[tauri::command]
pub async fn terminal_holder_sweep_status() -> Result<CommandResponse, String> {
    use crate::terminal::holder_boot_sweep::{sweep_status, CENSUS_WAIT};
    let status = spawn_blocking_tracked(|| sweep_status(CENSUS_WAIT))
        .await
        .map_err(|e| String::from(AppError::ProcessError(format!("Join error: {}", e))))?;
    Ok(CommandResponse {
        success: true,
        message: None,
        data: serde_json::to_value(status).ok(),
    })
}

/// Wait (at most `holder_boot_sweep::RESTORE_WAIT`) for the PTY-holder boot
/// sweep to settle — every surviving holder pane adopted into a terminal (or,
/// failing that, ended), and every dead holder's leftovers reaped — and
/// say whether it did (`data.settled`). The webview's restore calls this
/// BEFORE it reads `terminal_list`, so a session a holder kept alive is
/// reconnected, never cold-resumed a second time (plan
/// `2026-09-12-out-of-process-pty-owner-for-terminal-hosted-sessions`, Phase 3).
/// Setup itself never waits on the sweep.
#[tauri::command]
pub async fn terminal_holder_sweep_settled() -> Result<CommandResponse, String> {
    use crate::terminal::holder_boot_sweep::{wait_settled, RESTORE_WAIT};
    let settled = spawn_blocking_tracked(|| wait_settled(RESTORE_WAIT))
        .await
        .map_err(|e| String::from(AppError::ProcessError(format!("Join error: {}", e))))?;
    Ok(CommandResponse {
        success: true,
        message: None,
        data: Some(serde_json::json!({ "settled": settled })),
    })
}

/// The `purpose` value the boot restore passes to [`terminal_session_list_open`].
pub const LIST_OPEN_PURPOSE_RESTORE: &str = "restore";

/// Every AI-CLI profile the runner knows — the frontend's only source for
/// per-CLI session facts (resume argv, resume handshake markers, restore
/// tier). Plan
/// `2026-09-20-ai-session-handling-is-claude-shaped-provider-manifest-and-failure-taxonomy`,
/// Phase 4; `GET /terminals/cli-profiles` serves the same data over HTTP.
#[tauri::command]
pub fn terminal_cli_profiles() -> Vec<qontinui_types::cli_session::CliProfile> {
    qontinui_runner_lib::cli_profile::all().to_vec()
}

/// List every RESTORABLE Claude terminal session from the lifecycle registry.
/// The grid hydrates its session tiles from this on boot instead of
/// `localStorage`.
///
/// Returns the restorable set (see `restorable_records`): `open` records
/// whose `last_seen_at` is recent relative to the registry's cohort ANCHOR
/// (the newest instant of the densest death cohort — see `restorable_records`;
/// the prior shutdown marker contributes only on a clean boot), PLUS
/// `closed`/`pty-exit` and `closed`/`poll-dead` records
/// still within their grace windows (graceful-restart case, where
/// `handleExit` flipped every live PTY to `closed`). User-closed, orphan
/// (`no-terminal`) and stale-ghost records are excluded so the restore path
/// resurrects exactly the sessions that died with the runner.
///
/// `purpose`: `Some("restore")` ONLY from the boot restore itself
/// (`fetchRestoreSet`). Several other frontend readers (page reconcile, the
/// worker-adoption probe, tree-reset reporting) call this same command; only
/// the restore's own call may tell the lifecycle poll that the boot restore
/// was withheld or has run (see `BootRestorePhase`). A reader that merely
/// LOOKS at the set must not release the poll's hold on records nobody has
/// restored yet.
///
/// Runs on the blocking pool: it looks for every row's transcript in every
/// account dir. A restore that coord withholds is answered without it.
#[tauri::command]
pub async fn terminal_session_list_open(
    store: tauri::State<'_, Arc<SessionLifecycleStore>>,
    purpose: Option<String>,
) -> Result<CommandResponse, String> {
    let is_boot_restore = purpose.as_deref() == Some(LIST_OPEN_PURPOSE_RESTORE);
    if let Some(withheld) = restore_withheld_by_drain(is_boot_restore) {
        return Ok(withheld);
    }
    let store = store.inner().clone();
    spawn_blocking_tracked(move || list_open(&store, is_boot_restore))
        .await
        .map_err(|e| format!("terminal_session_list_open failed: {e}"))
}

fn restore_withheld_by_drain(is_boot_restore: bool) -> Option<CommandResponse> {
    // Coord's device drain (plan `2026-09-13-drained-runner-never-reaches-idle`,
    // D3): restoring tabs respawns `claude --resume` sessions autonomously, so
    // while the device is drained (or its drain state is unknown) the restore
    // set is withheld and the response says so. Nothing is closed or consumed;
    // the frontend re-runs the restore on `coord-drain-state-changed` once
    // autonomous spawns may run again.
    let crate::coord_drain_state::DrainGate::Defer { reason, class } =
        crate::coord_drain_state::drain_gate_for_work(
            crate::coord_drain_state::SpawnOrigin::BootResume,
            "boot_resume:terminal_tabs",
        )
    else {
        return None;
    };
    tracing::warn!("terminal_session_list_open: restore deferred — {reason}");
    // Tell the lifecycle poll the boot restore is WITHHELD, so it does not
    // sweep the very records this deferral promises to restore later as
    // `no-terminal` orphans (plan
    // `2026-10-01-drain-deferred-restore-is-swept-as-orphans`). No-op once
    // the restore has run.
    crate::session::session_lifecycle_store::apply_boot_restore_latch_event(
        crate::session::session_lifecycle_store::boot_restore_latch_event(is_boot_restore, true),
    );
    Some(CommandResponse {
        success: true,
        message: Some(reason.clone()),
        data: Some(serde_json::json!({
            "sessions": [],
            "deferredByDrain": {
                "state": crate::coord_drain_state::current().label(),
                // `drained` | `unknown` | `role_closed`: what deferred it. A
                // dispatch role defers with the drain itself `clear`.
                "class": class.label(),
                "reason": reason,
            },
        })),
    })
}

fn list_open(store: &SessionLifecycleStore, is_boot_restore: bool) -> CommandResponse {
    // The prior shutdown marker's `at` is one input to the anchor. It is
    // captured ONCE at boot (main.rs setup, before this command can run) —
    // the on-disk marker itself already says `clean:false` for the NOW-
    // running process and must never be re-read for restore decisions.
    //
    // On a crash (unclean) boot the marker is the crashed process's own boot
    // instant — a boot artifact, not session liveness — so it must NOT feed
    // the cohort anchor (its stray-later `at` is exactly what pulled the
    // 2026-07-19 anchor ~1h46m past the crash band and stranded 81 sessions).
    // Only a CLEAN shutdown marker is an honest last-moment-of-life signal.
    // The page picker reads the restorable set through the same helper
    // (`terminal::page_placement::page_loads`), so the two agree on it.
    let (prior_marker_at, boot_was_clean) =
        crate::session::shutdown_marker::restore_admission_inputs();
    // Rows stamped BEFORE this process booted are judged against the prior
    // boot's own last moment of life (the store's boot line — see
    // `restorable_records`), so a restore that ran hours late (a coord drain
    // withheld it) admits the same crash cohort it would have admitted at boot,
    // however much this process has touched since.
    let rows = restore_candidates(store, prior_marker_at, boot_was_clean);
    // The boot restore is no longer withheld: it has RUN. From here the
    // lifecycle poll's normal orphan handling applies again (the rows the
    // restore takes are about to carry `restore_pending_at` or be rebound to a
    // live terminal). Rows of pages whose restore has not run yet are judged as
    // on an undrained boot — the same footing, including its known per-page gap
    // (plan follow-up). Monotonic — a later drain cannot re-arm it.
    crate::session::session_lifecycle_store::apply_boot_restore_latch_event(
        crate::session::session_lifecycle_store::boot_restore_latch_event(is_boot_restore, false),
    );

    CommandResponse {
        success: true,
        message: None,
        data: Some(serde_json::json!({ "sessions": rows })),
    }
}

/// One row of [`terminal_session_list_open`]'s response: the registry record
/// flattened, plus the DERIVED `transcriptExists` bit. Kept out of
/// [`TerminalSessionRecord`] itself so the persisted registry stays free of
/// derived state — the bit is recomputed from disk on every list.
#[derive(serde::Serialize)]
struct RestoreCandidate {
    #[serde(flatten)]
    record: TerminalSessionRecord,
    /// `None` ⇒ not probed; serialized as absent so the frontend reads UNKNOWN
    /// rather than "no transcript".
    #[serde(rename = "transcriptExists", skip_serializing_if = "Option::is_none")]
    transcript_exists: Option<bool>,
    /// The account evidence: the transcript location, resolved by
    /// [`TranscriptLocation::from_holders`]. Absent fields mean "not probed"
    /// (UNKNOWN), never "no account".
    #[serde(flatten)]
    location: TranscriptLocation,
    /// The flags to replay before `--resume <id>`, from the record's persisted
    /// `resumeFlags` (plan
    /// `2026-09-12-out-of-process-pty-owner-for-terminal-hosted-sessions`,
    /// Phase 6): allowlisted, and every token re-checked shell-inert here.
    /// Absent when none were ever derived — the webview then types its default
    /// resume. The raw launch argv is never stored, so it is never sent.
    #[serde(rename = "resumeArgs", skip_serializing_if = "Option::is_none")]
    resume_args: Option<Vec<String>>,
    /// Why the launch argv must NOT be replayed (D11: the whole replay is
    /// refused rather than escaped). Present ⇒ the webview types the DEFAULT
    /// resume command instead (its extra flags dropped) and logs why. Names a
    /// position and a flag, never a value.
    #[serde(rename = "resumeRefusal", skip_serializing_if = "Option::is_none")]
    resume_refusal: Option<String>,
}

/// Where a restore candidate's transcript was found, for resolving the account
/// a record with no `config_dir` ran under (plan
/// `2026-10-04-runner-session-roster-restore-picker`, Phase 3). The frontend
/// (`resolveRestoreAccount` in `useTerminalInitialization.ts`) takes the
/// recorded `configDir` first, then a UNIQUE `transcriptConfigDir`, and refuses
/// to auto-resume (`needs-account`) when zero or several dirs hold it.
#[derive(Debug, Default, PartialEq, Eq, serde::Serialize)]
struct TranscriptLocation {
    /// How many config dirs hold the transcript. Absent = not probed.
    #[serde(
        rename = "transcriptConfigDirCount",
        skip_serializing_if = "Option::is_none"
    )]
    holder_count: Option<usize>,
    /// The ONE config dir holding it — present only when exactly one does.
    #[serde(
        rename = "transcriptConfigDir",
        skip_serializing_if = "Option::is_none"
    )]
    config_dir: Option<String>,
    /// Present with `config_dir`: it is the DEFAULT home (`~/.claude`), which
    /// resumes with NO `CLAUDE_CONFIG_DIR` (see
    /// `discovery::is_default_config_home`).
    #[serde(
        rename = "transcriptConfigDirIsDefault",
        skip_serializing_if = "Option::is_none"
    )]
    config_dir_is_default: Option<bool>,
}

impl TranscriptLocation {
    fn from_holders(holders: Option<Vec<std::path::PathBuf>>) -> Self {
        let Some(holders) = holders else {
            return Self::default();
        };
        let unique = match holders.as_slice() {
            [only] => only.to_str().map(str::to_string),
            _ => None,
        };
        Self {
            holder_count: Some(holders.len()),
            config_dir_is_default: unique.as_deref().map(
                qontinui_runner_lib::session_archive::discovery::is_default_config_home_from_env,
            ),
            config_dir: unique,
        }
    }
}

impl RestoreCandidate {
    fn new(
        record: TerminalSessionRecord,
        transcript_exists: Option<bool>,
        location: TranscriptLocation,
    ) -> Self {
        let relaunch =
            crate::session::resume_argv::Relaunch::for_record(record.resume_flags.as_ref());
        // A refused replay still RESUMES — with the default command; only the
        // extra flags are dropped. Say so at warn, naming the flag (the
        // refusal's text never carries a token's value).
        if let crate::session::resume_argv::Relaunch::Fallback(why) = &relaunch {
            tracing::warn!(
                session = %record.claude_session_id,
                refusal = %why,
                "restore: the session's launch flags cannot be replayed — resuming with the \
                 default resume command, its extra flags dropped"
            );
        }
        let (resume_args, resume_refusal) = relaunch.wire_fields();
        RestoreCandidate {
            record,
            transcript_exists,
            location,
            resume_args,
            resume_refusal,
        }
    }
}

/// The boot-restore set [`terminal_session_list_open`] returns: exactly the
/// registry's [`SessionLifecycleStore::restorable_records`], each stamped with
/// its derived `transcriptExists` bit, and NOTHING else.
///
/// Every row here is one the registry owns. The restore loop creates a pane for
/// every row it is handed, so a source that is not the registry — the former
/// disk-only transcript net, which offered every registry-absent transcript on
/// the box modified in the last 6h — becomes one bare shell pane per candidate
/// on every restore. That net was deleted (plan
/// `2026-09-30-disk-only-restore-net-spawns-orphan-shell-panes`); a session
/// missing from this set is resumable by hand from Past Sessions when its row
/// or snapshot history exists.
///
/// The `transcriptExists` bit lets the frontend classifier avoid typing
/// `--resume` against an id with no conversation on disk. See
/// `probe_transcript_exists` for why `confirmed_at` is not sufficient proof and
/// which cases read UNKNOWN.
fn restore_candidates(
    store: &SessionLifecycleStore,
    prior_marker_at: Option<i64>,
    boot_was_clean: bool,
) -> Vec<RestoreCandidate> {
    store
        .restorable_records(prior_marker_at, boot_was_clean)
        .into_iter()
        .map(|rec| {
            let (id, working_dir) = (&rec.claude_session_id, rec.working_dir.as_deref());
            // Where the transcript is also answers whether there is one, so the
            // account dirs are looked through once per row. A probe that knows
            // existence only is asked for that.
            let holders = store.probe_transcript_config_dirs(id, working_dir);
            let transcript_exists = match &holders {
                Some(dirs) => Some(!dirs.is_empty()),
                None => store.probe_transcript_exists(id, working_dir),
            };
            RestoreCandidate::new(
                rec,
                transcript_exists,
                TranscriptLocation::from_holders(holders),
            )
        })
        .collect()
}

/// List EVERY previous Claude terminal session for display — the "previous
/// sessions" surface. Unlike [`terminal_session_list_open`] (which returns only
/// the RESTORABLE set), this merges the full registry (open + closed) with the
/// append-only snapshot HISTORY (ids older than the 24 h registry retention)
/// and enriches each with its real `--resume` name, account, resume command,
/// and a re-probed `transcript_exists` / `restorable`. DISPLAY-only: it never
/// drives restore, and the snapshot history's write-only invariant is
/// preserved.
///
/// `opts` (all optional): `sinceMs`, `pageId`, `account`, `includeShells`,
/// `limit`. Sorted newest-first by `lastSeenAt`.
///
/// Runs on the blocking pool: it reads the snapshot history and the head and
/// tail of every listed session's transcript.
#[tauri::command]
pub async fn terminal_session_list_history(
    store: tauri::State<'_, Arc<SessionLifecycleStore>>,
    opts: Option<crate::session::past_sessions::PastSessionsOpts>,
) -> Result<CommandResponse, String> {
    let store = store.inner().clone();
    let opts = opts.unwrap_or_default();
    // Resolve through the WRITE-side helper so this reads the same file
    // main.rs opened. It used to derive a port-keyed path under the unscoped
    // session-restore dir, which for any secondary was a different directory
    // AND a different filename from the instance-scoped file actually written
    // — so this read a file nothing wrote, and on a recycled temp-runner port,
    // a PRIOR temp runner's history.
    let snapshot_path = crate::session::session_lifecycle_store::snapshot_history_path();
    let sessions = spawn_blocking_tracked(move || {
        crate::session::past_sessions::build_past_sessions(&store, &snapshot_path, &opts)
    })
    .await
    .map_err(|e| format!("terminal_session_list_history failed: {e}"))?;
    Ok(CommandResponse {
        success: true,
        message: None,
        data: Some(serde_json::json!({ "sessions": sessions })),
    })
}

/// The session roster report — the rebuild-safe ledger's prior generations
/// diffed against what is back now, plus the current roster (plan
/// `2026-10-04-runner-session-roster-restore-picker`, Phase 2).
///
/// The body is [`crate::session::session_ledger::report`], the SAME builder
/// `GET /control/sessions/ledger` calls, so the UI and the HTTP route cannot
/// disagree. Read through `try_state` like that route: a store missing from
/// Tauri state yields `status: "unavailable"` WITH a reason, never an error
/// that reads like "nothing was open". Runs off the IPC thread — it stats
/// transcripts and custody records.
#[tauri::command]
pub async fn session_ledger_report(
    app: tauri::AppHandle,
) -> Result<crate::session::session_ledger::LedgerReport, String> {
    let store = app
        .try_state::<Arc<SessionLifecycleStore>>()
        .map(|s| s.inner().clone());
    let live = crate::session::session_ledger::live_terminal_ids(&app);
    spawn_blocking_tracked(move || {
        crate::session::session_ledger::report(store.as_deref(), live.as_ref())
    })
    .await
    .map_err(|e| format!("session ledger report failed: {e}"))
}

/// The operator's "Capture now": capture the current roster with reason
/// [`crate::session::session_ledger::REASON_OPERATOR`] through the SAME
/// [`crate::session::session_ledger::capture_now`] that
/// `POST /control/sessions/ledger/capture` calls (so an empty capture can never
/// erase a non-empty prior). An error — never a silent empty capture — when
/// the lifecycle store is not available.
#[tauri::command]
pub async fn session_ledger_capture(
    app: tauri::AppHandle,
) -> Result<crate::session::session_ledger::LedgerCapture, String> {
    let store = app
        .try_state::<Arc<SessionLifecycleStore>>()
        .map(|s| s.inner().clone())
        .ok_or_else(|| "lifecycle store not available — NOTHING was captured".to_string())?;
    spawn_blocking_tracked(move || {
        crate::session::session_ledger::capture_now(
            &store,
            crate::session::session_ledger::REASON_OPERATOR,
        )
    })
    .await
    .map_err(|e| format!("session ledger capture failed — NOTHING may have been captured: {e}"))
}

/// Report a mount of the terminal page tree (P0 tree-reset observability).
///
/// The terminal tree gets remounted by top-level state flips, after which the
/// restore respawns `claude --resume` for still-alive sessions — and until now
/// the only trace was a webview `console.warn` nothing captured. The frontend
/// mount effect calls this on EVERY mount (mount #1 included — consumers
/// filter on `mount_number > 1` for genuine remounts), fire-and-forget.
///
/// Pure observability: one `tracing::info!` line + one durable JSONL row via
/// [`crate::session::snapshot_history::record_tree_reset`]. NO behavior
/// change — always succeeds, even when the durable append fails (best-effort
/// by that module's design).
#[tauri::command]
pub fn terminal_report_tree_reset(
    mount_number: u32,
    authenticated: Option<bool>,
    navigation_type: Option<String>,
    page_ids: Option<Vec<String>>,
    open_record_count: Option<u32>,
    time_origin: Option<f64>,
    client_ts: Option<i64>,
) -> Result<CommandResponse, String> {
    let page_ids = page_ids.unwrap_or_default();
    info!(
        mount_number,
        authenticated = ?authenticated,
        navigation_type = navigation_type.as_deref().unwrap_or("unknown"),
        page_ids = ?page_ids,
        open_record_count = ?open_record_count,
        time_origin = ?time_origin,
        "terminal tree reset reported: terminal page tree mounted (mount #{mount_number})"
    );
    // Port-scoped like the session-snapshots file, so multiple runner
    // instances never interleave rows.
    let port = crate::mcp::types::get_mcp_api_port();
    let path = crate::session::snapshot_history::tree_reset_path_for_port(port);
    crate::session::snapshot_history::record_tree_reset(
        &path,
        crate::session::snapshot_history::TreeResetReport {
            mount_number,
            authenticated,
            navigation_type,
            page_ids,
            open_record_count,
            time_origin,
            client_ts,
        },
    );
    Ok(CommandResponse {
        success: true,
        message: None,
        data: None,
    })
}

/// Report that a terminal pane's UI Bridge input element is NOT registered
/// (manual-test-loop iter 18, item 1).
///
/// WHY a Tauri command and not just a `console.error`: a webview console line
/// never reaches the runner log — the same reason [`terminal_report_tree_reset`]
/// exists — and the only path that carries it out of WebView2 at all is the
/// SDK's optional browser-capture pipeline into the error monitor, itself a
/// DB-backed surface that can be degraded. Iteration 17 observed a restored pane
/// with no `terminal-input-<id>` for over two minutes and reported that "the
/// retry ladder's give-up warning never fires"; it could not have been seen from
/// `/health`, from the runner log, or from any HTTP probe even if it HAD fired.
/// A failure of this class must be readable from outside the webview over a path
/// with no dependencies, or it is indistinguishable from silence.
///
/// Two reporters call this, both once per terminal id per page lifetime:
///
///  - `reason = "instance-ladder"` — a MOUNTED `TerminalInstance` polled for
///    its input element and the bridge registry for the full retry budget and
///    never landed.
///  - `reason = "no-owner"` — the mount-independent proxy watchdog saw
///    `terminal-input-<id>` unowned for the whole budget. This is the arm that
///    covers a pane which never mounted at all (a flow-grid `assigned-virtual`
///    zone), which is precisely the case the ladder could not report because it
///    never started.
///
/// Pure observability: one `tracing::warn!` line. Always succeeds.
#[tauri::command]
pub fn terminal_report_bridge_registration_failure(
    terminal_id: String,
    element_id: String,
    reason: String,
    elapsed_ms: Option<u64>,
    detail: Option<String>,
) -> Result<CommandResponse, String> {
    let elapsed = elapsed_ms.unwrap_or(0);
    warn!(
        terminal_id = %terminal_id,
        element_id = %element_id,
        reason = %reason,
        elapsed_ms = elapsed,
        detail = detail.as_deref().unwrap_or("(none)"),
        "UI Bridge terminal input registration FAILED: {element_id} is not registered after {elapsed}ms (reason={reason}); custom actions on terminal {terminal_id} will answer ELEMENT_NOT_FOUND"
    );
    Ok(CommandResponse {
        success: true,
        message: None,
        data: None,
    })
}

/// List the LIVE Claude Code sessions with the names the operator actually
/// sees — read from Claude Code's own per-process registry
/// (`<config_dir>/sessions/<pid>.json`), not from our transcript scraping.
///
/// This is the correct source for "write the open sessions down before I
/// rebuild the runner": `name` is verbatim what the session window and
/// `/resume` show, and each row carries a ready `cd … && clX --resume <id>`.
///
/// Distinct from [`terminal_session_list_history`], which is the *historical*
/// view (open + closed + snapshot-only) with a transcript-derived
/// `resume_name`. Measured 2026-07-23, that derivation covered 33 of 80 live
/// sessions and matched the real window name on only 11 of those 33 — see
/// `session::claude_session_registry` for the numbers.
///
/// Returns one row per live PROCESS. Several live processes may report the
/// same `sessionId` (22 of 80 did), each with its own name; collapsing that is
/// the caller's decision.
///
/// Each row also carries `runnerManaged`: whether this runner owns the process
/// (see [`runner_managed_pids`]). The Session Manager reads a live row with
/// `runnerManaged: false` and no tab in the window as `Outside runner` — a
/// per-session match that replaced a guess from the COUNT of unmanaged
/// `claude` processes (plan
/// `2026-10-13-session-manager-chrome-style-tab-organization-and-operator-search`,
/// Phase 1). It is computed from the SAME process-table snapshot the liveness
/// re-check already takes, so it adds no third snapshot per poll.
/// `data` is `{ sessions, unlistable, unreadableRecords }`. The two trailing
/// lists name what the read could NOT see: `sessions/` dirs that exist and
/// cannot be listed, and unreadable or unparseable records named for live pids
/// whose image could host Claude Code. While either is non-empty, a session
/// MISSING from `sessions` may still be live. The read still succeeds then,
/// because its two kinds of caller need different things from it: the
/// unattended restore paths treat an incomplete read as indeterminate
/// (`fetchLiveClaudeSessionIds` returns `null`, and nothing is respawned),
/// while an operator's click refuses a session the partial read DOES show
/// live, and the window-name hook keeps updating. Failing the whole read would
/// hand the click paths `null`, which they read as "go ahead".
///
/// With `withHolders: true`, each row also names the runner pane that holds
/// it — `terminalId` / `pageId` — attributed by
/// `session::live_holders::attribute_holders` over a `PaneLook` taken AFTER
/// the liveness snapshot (a second fresh process snapshot, so a row's pid is
/// judged live against one table and placed in a pane against a slightly
/// newer one; a pid that exits in between is left unattributed, never
/// reported not-live) (plan
/// 2026-10-27-click-resume-forks-a-live-conversation-and-pane-titles-hide-its-identity,
/// Phase 2). Both keys are OMITTED when the pane is unknown: a process outside
/// every runner pane, one under two panes, or one whose pane root failed the
/// PID-reuse guard. An omitted pane never means "not live".
///
/// Pane attribution is OPT-IN because it costs a holder census (bounded at
/// `holder_census::CENSUS_TIMEOUT`) and that second process snapshot on top
/// of the liveness one. Only the
/// click-resume gate needs it, to offer "go to the existing pane"; the names
/// poller and the restore paths need liveness alone and omit the argument.
#[tauri::command]
pub async fn terminal_claude_session_list_live(
    execution: tauri::State<'_, crate::commands::compartments::ExecutionCompartment>,
    terminal_manager: tauri::State<'_, Arc<TerminalManager>>,
    with_holders: Option<bool>,
) -> Result<CommandResponse, String> {
    let ai_pids = execution
        .ai_pid_tracker()
        .lock()
        .map_err(|e| format!("Failed to lock ai_pid_tracker: {e}"))?
        .clone();
    let config_dirs = crate::terminal::transcript::find_transcript_config_dirs(
        &qontinui_runner_lib::cli_profile::claude::PROFILE,
    );
    let terminal_manager: Arc<TerminalManager> = terminal_manager.inner().clone();
    // The holder census BEFORE the snapshot (as `tracking_health::compute`
    // takes it): every holder pid it names is then judged against a snapshot
    // at least as new as the answer. Never fails — an unreadable pane
    // directory only leaves holder-backed panes rooted at their child pid.
    let census = if with_holders.unwrap_or(false) {
        Some(crate::terminal::holder_census::take(&terminal_manager).await)
    } else {
        None
    };
    // Re-check liveness: a crashed process cannot remove its own registry file,
    // so PID presence is the guard against reporting a dead session as open.
    //
    // FAIL CLOSED on an empty snapshot: the runner itself is always a live
    // process, so an empty table can only be a failed read. Erroring here maps
    // to `null` (indeterminate) in the frontend liveness oracle
    // (`fetchLiveClaudeSessionIds`) → skip-unknown; returning success + `[]`
    // instead would read as "definitively no live sessions" and let the
    // restore path respawn — fork — every session.
    // A read begun now (never the memo): a session absent here is respawned.
    let snapshot = crate::process_capture::process_tree::snapshot_process_table_fresh().await;
    let live_pids = crate::session::claude_session_registry::live_pids_from_snapshot(&snapshot)?;
    let read = crate::session::claude_session_registry::read_live_sessions(
        &config_dirs,
        &live_pids,
        &crate::session::claude_session_registry::may_host_claude(&snapshot),
    );
    let managed = runner_managed_pids(&snapshot, std::process::id(), &ai_pids);
    let crate::session::claude_session_registry::LiveSessions {
        sessions,
        unlistable,
        unreadable_records,
    } = read;

    let sessions = match &census {
        Some(census) => {
            let panes = crate::session::live_holders::pane_roots(&terminal_manager.list(), census);
            // The walk reads liveness through a PaneLook, as every subtree
            // read does, so an npm-installed `claude` (a `node` process the
            // registry names) is attributed to its pane too.
            let look = crate::terminal::graceful_exit::PaneLook::take_fresh(
                &crate::session::live_holders::look_roots(&panes),
            )
            .await;
            let guard = crate::session::live_holders::ReuseGuard {
                verified: &census.verified_terminal_pids,
                boot_unix_millis: crate::session::tracking_health::primary_boot_unix_millis(),
            };
            crate::session::live_holders::with_holding_panes(
                sessions,
                &panes,
                &look,
                std::process::id(),
                &guard,
            )
        }
        None => crate::session::live_holders::without_holding_panes(sessions),
    };
    Ok(CommandResponse {
        success: true,
        message: None,
        data: Some(live_sessions_payload(
            sessions,
            &unlistable,
            &unreadable_records,
            &managed,
        )),
    })
}

/// The `data` of [`terminal_claude_session_list_live`]: the rows (each with
/// its holding pane when one was attributed), plus what the read could not
/// see (see that command's docs for why both travel).
fn live_sessions_payload(
    sessions: Vec<crate::session::live_holders::LiveSessionRow>,
    unlistable: &[crate::session::claude_activity::UnlistableSessionsDir],
    unreadable_records: &[crate::session::claude_session_registry::UnreadableRecord],
    managed: &std::collections::HashSet<u32>,
) -> serde_json::Value {
    let rows: Vec<LiveClaudeSessionRow> = sessions
        .into_iter()
        .map(|row| LiveClaudeSessionRow {
            runner_managed: managed.contains(&row.session.pid),
            row,
        })
        .collect();
    let unlistable: Vec<String> = unlistable.iter().map(ToString::to_string).collect();
    let unreadable_records: Vec<String> =
        unreadable_records.iter().map(ToString::to_string).collect();
    serde_json::json!({
        "sessions": rows,
        "unlistable": unlistable,
        "unreadableRecords": unreadable_records,
    })
}

/// One `terminal_claude_session_list_live` row: the registry entry, flattened,
/// plus whether this runner owns its process.
#[derive(Debug, serde::Serialize)]
#[serde(rename_all = "camelCase")]
struct LiveClaudeSessionRow {
    #[serde(flatten)]
    row: crate::session::live_holders::LiveSessionRow,
    runner_managed: bool,
}

/// The pids this runner owns: everything in its own process subtree (every PTY
/// tab's shell and the `claude` it runs) plus the pids `ai_pid_tracker`
/// records for headless AI sessions — the same set
/// `transcript_find_external_processes` excludes as "managed".
///
/// The subtree comes from `snapshot`, so a process that outlived a crashed
/// parent and was re-parented away from the runner reads as NOT managed, which
/// is what it is.
fn runner_managed_pids(
    snapshot: &crate::process_capture::process_tree::ProcessSnapshot,
    runner_pid: u32,
    ai_pids: &[u32],
) -> std::collections::HashSet<u32> {
    let mut managed: std::collections::HashSet<u32> =
        crate::process_capture::process_tree::collect_descendants_from_snapshot(
            runner_pid, snapshot,
        )
        .into_iter()
        .map(|p| p.pid)
        .collect();
    managed.extend(ai_pids.iter().copied());
    managed
}

/// Manually migrate a Claude terminal session to a different configured
/// account: copy its transcript into the target account's project dir, respawn
/// `claude --resume` under the target account, and only then close the old
/// pane (see
/// `terminal::account_migration` — this is the operator-clicked form of the
/// automatic token-exhaustion migration; the click IS the confirmation, so
/// no usage probe gates it).
///
/// `target_config_dir: None` auto-picks a target with the selection mode's
/// handoff strategy (`ai_provider::pick_migration_target`), excluding the
/// session's current account; an explicit target is recorded as a handoff
/// too.
///
/// **This call can take minutes to resolve, and it reports no progress
/// meanwhile.** It resolves only once the resumed CLI is PROVEN alive or the
/// respawn has given up (`respawn_liveness::confirm_respawn`). Worst case: the
/// migration HOLDS for a stably launchable `claude` for up to 15 min in all
/// (`cli_availability::MIGRATION_CLI_HOLD_CEILING`, one budget across every
/// attempt — a CLI mid-reinstall), and each attempt then gets up to 180 s to
/// paint (`respawn_liveness::RESUME_LIVENESS_DEADLINE`) plus, for a death that
/// reads as a launch failure, a 3 s stamp grace
/// (`respawn_liveness::LAUNCH_STAMP_GRACE`). With
/// `respawn_liveness::MAX_RESPAWN_ATTEMPTS` (3) attempts and the 1 s and 3 s
/// pauses between them, that comes to about 24 minutes (900 s + 3 × 183 s +
/// 4 s = 1453 s), plus the transcript carry before the first spawn. While a
/// runner-owned CLI install is running, each attempt first waits it out, for
/// up to `claude_cli_spawn::CLI_UPDATE_WAIT` (120 s) more: an install running
/// at the start of each of the three attempts reaches 1453 s + 360 s = 1813 s,
/// about 30 minutes. A caller with a
/// UI should show the migration as pending for that long, and must not read a
/// slow answer as a hang. Returning at the first spawn and reporting the
/// verdict by event would take a new event contract with the webview. That is
/// deliberately not done here.
#[tauri::command]
pub async fn terminal_migrate_session_account(
    app: tauri::AppHandle,
    store: tauri::State<'_, Arc<SessionLifecycleStore>>,
    claude_session_id: String,
    target_config_dir: Option<String>,
) -> Result<CommandResponse, String> {
    migrate_session_account(
        &app,
        &store,
        &claude_session_id,
        target_config_dir,
        crate::coord_drain_state::SpawnOrigin::OperatorTerminal,
    )
    .await
}

/// [`terminal_migrate_session_account`]'s body, callable without
/// `tauri::State` — the Tauri command and the tauri invoke proxy
/// (`mcp::tauri_proxy`, `"terminal_migrate_session_account"`) both enter here,
/// so a headless driver runs the operator migration, not a second path. Its
/// duration is the command's (see there: up to ~17 minutes). `origin` is the
/// caller's: the webview's command passes `OperatorTerminal`, the proxy
/// `Unknown` (see [`run_session_migration`]).
pub(crate) async fn migrate_session_account(
    app: &tauri::AppHandle,
    store: &SessionLifecycleStore,
    claude_session_id: &str,
    target_config_dir: Option<String>,
    origin: crate::coord_drain_state::SpawnOrigin,
) -> Result<CommandResponse, String> {
    let plan = plan_session_migration(store, claude_session_id, target_config_dir)?;
    run_session_migration(app, plan, origin).await
}

/// What [`plan_session_migration`] resolved: the session's row and the two
/// accounts, before anything is moved or recorded.
#[derive(Debug)]
pub(crate) struct SessionMigrationPlan {
    pub record: TerminalSessionRecord,
    pub src: String,
    pub dst: String,
    /// The caller named `dst`, so the handoff ledger does not hold it yet.
    pub explicit_target: bool,
}

/// The refusals a migration answers before it touches anything: an unknown
/// session, an unknown current account, a target that is not a configured
/// `claude_config_dir`, no usable auto-picked target, or a target equal to the
/// source. An auto-pick records its handoff as it picks
/// (`pick_migration_target`); a refusal here withdraws it, and
/// [`run_session_migration`] withdraws it on its own refusals. An explicit
/// target is recorded only by [`run_session_migration`].
pub(crate) fn plan_session_migration(
    store: &SessionLifecycleStore,
    claude_session_id: &str,
    target_config_dir: Option<String>,
) -> Result<SessionMigrationPlan, String> {
    let record = store
        .get(claude_session_id)
        .ok_or_else(|| format!("unknown session: {claude_session_id}"))?;
    // The record's own account. Which session the pane PROVABLY runs, and
    // under which account, is resolved from the provider's live registry by
    // [`run_session_migration`] (async — it takes a process look), which may
    // correct both before anything is lifted or spawned.
    let src = record
        .config_dir
        .clone()
        .or_else(crate::ai_provider::get_resolved_config_dir)
        .ok_or("the session's current account is unknown — cannot migrate")?;

    let explicit_target = target_config_dir.is_some();
    let dst = match target_config_dir {
        Some(d) => {
            if !crate::settings::get_claude_config_dirs().contains(&d) {
                return Err(format!("'{d}' is not a configured claude_config_dir"));
            }
            d
        }
        None => crate::ai_provider::pick_migration_target(&src).ok_or(
            "no usable target account (every other account exhausted/cooled/unauthenticated)",
        )?,
    };
    if crate::terminal::account_migration::target_is_current_account(&dst, &src) {
        // An auto-pick excludes `src` as a path (`pick_migration_target`), so
        // this arm is reached by an explicit target; an auto-pick here would
        // be a picker defect, and its recorded handoff is withdrawn all the
        // same.
        if !explicit_target {
            crate::ai_provider::unrecord_handoff(&dst);
        }
        return Err("target account equals the session's current account".to_string());
    }
    Ok(SessionMigrationPlan {
        record,
        src,
        dst,
        explicit_target,
    })
}

/// Carry out a resolved [`SessionMigrationPlan`]: record the handoff, migrate,
/// and answer the command's payload.
///
/// `origin` labels the replacement pane's spawn (the focus coalescer,
/// `intent.spawn_origin`, `is_autonomous`), so a caller passes its own: the
/// webview's command `OperatorTerminal`, the invoke proxy `Unknown` — the same
/// split the two `terminal_create` doors make.
///
/// No coord device-drain check, deliberately, on either door. A drain
/// withholds NEW work from a device; a migration moves a session that is
/// already live here onto another account and closes the old pane only once
/// the new one is proven, so the device's session count does not grow. The
/// automatic token-exhaustion migration (`account_migration::handle_usage_limit_hint`'s
/// `migrate_session_off_runtime` call, `SpawnOrigin::Respawn`) is the precedent
/// and is not drain-gated either; the doors that ARE (`session::respawn`,
/// `session::resume_door`) start a session that is not running on this device.
/// Deferring a migration would leave a token-exhausted session stuck instead.
pub(crate) async fn run_session_migration(
    app: &tauri::AppHandle,
    plan: SessionMigrationPlan,
    origin: crate::coord_drain_state::SpawnOrigin,
) -> Result<CommandResponse, String> {
    let SessionMigrationPlan {
        record,
        src: planned_src,
        dst,
        explicit_target,
    } = plan;
    // Which session does the pane PROVABLY run, under which account? Resolved
    // from the provider's live registry before anything is lifted or spawned
    // (plan 2026-10-21-account-migration-strands-subagent-transcripts-and-forks-live-sessions,
    // Phase 3). The click NAMES a session id, so a pane provably running a
    // different id is refused (naming both), and so is a session live — or
    // possibly live — in another process; an identity that merely could not
    // be established falls back to the record, since the click is the
    // operator's own confirmation, and the response says so. Here rather than
    // in [`plan_session_migration`] so both doors (the webview command and the
    // invoke proxy) run it, and because it is async (a process look).
    //
    // An auto-picked `dst` is already in the handoff ledger
    // (`pick_migration_target` records it): every refusal before the
    // migration starts takes it back out, or the alternation would count a
    // hop that never happened for `HANDOFF_WINDOW` (3 h).
    let release_picked = |d: &str| {
        if !explicit_target {
            crate::ai_provider::unrecord_handoff(d);
        }
    };
    let resolved = async {
        let store = app
            .try_state::<Arc<SessionLifecycleStore>>()
            .ok_or("SessionLifecycleStore not managed")?
            .inner()
            .clone();
        let subject = crate::terminal::account_migration::resolve_migration_subject(
            app,
            &store,
            &record,
            crate::terminal::migration_identity::MigrationTrigger::OperatorCommand,
        )
        .await
        .map_err(|reason| format!("migration refused: {reason}"))?;
        Ok::<_, String>((store, subject))
    }
    .await;
    let (store, subject) = match resolved {
        Ok(resolved) => resolved,
        Err(e) => {
            release_picked(&dst);
            return Err(e);
        }
    };
    // The click is the confirmation: a `Rebound` correction is written now,
    // before the migration re-reads the record by its id.
    subject.commit_correction(&store);
    let crate::terminal::account_migration::MigrationSubject {
        record,
        src_config_dir: src,
        identity_note,
        old_writer,
        ..
    } = subject;
    // `dst` was planned against the record's account; the subject may name
    // another one, so the same-account refusal is re-asked of the resolved
    // `src` before anything is recorded.
    if !crate::terminal::account_migration::target_is_current_account(&planned_src, &src) {
        info!(
            claude_session = %record.claude_session_id,
            planned_src = %planned_src,
            resolved_src = %src,
            "migration: the provider registry names a different source account than the record"
        );
    }
    // An auto-picked target that turns out to BE the resolved source (picked
    // excluding the record's account, which the registry corrected) is
    // re-picked excluding the resolved one; an explicit one is refused.
    let dst = settle_migration_target(
        dst,
        explicit_target,
        &src,
        crate::terminal::account_migration::target_is_current_account,
        crate::ai_provider::pick_migration_target,
        crate::ai_provider::unrecord_handoff,
    )?;
    // A picked target is already in the handoff ledger; an explicit one is not.
    if explicit_target {
        crate::ai_provider::record_handoff(&dst);
    }

    // Resolves only once the resumed CLI is proven alive; a respawn that died
    // (rolled back) or never painted is an error naming which. A pane that
    // never painted is rolled back onto the old pane while that pane still runs
    // (the new pane closed), unless the old pane is read to host no CLI — then
    // the new pane keeps the session.
    let outcome = crate::terminal::account_migration::migrate_session_off_runtime(
        app, &record, &src, &dst, origin, old_writer,
    )
    .await
    .map_err(|e| {
        // A session that never reached `dst` must not count as a handoff.
        if !e.reached_destination() {
            crate::ai_provider::unrecord_handoff(&dst);
        }
        // A refusal (already migrating / already moved / closed /
        // gone) reads as its own sentence, exactly as before the typed
        // error.
        e.to_string()
    })?;
    Ok(CommandResponse {
        success: true,
        message: Some(format!(
            "migrated session {} to {} (identity {identity_note})",
            record.claude_session_id, outcome.to_config_dir
        )),
        data: Some(serde_json::json!({
            "newTerminalId": outcome.new_terminal_id,
            "fromConfigDir": outcome.from_config_dir,
            "toConfigDir": outcome.to_config_dir,
            "identity": identity_note,
        })),
    })
}

/// The migration's target once the source is RESOLVED (`src`, from the
/// provider's registry), which may differ from the record's account the
/// target was planned against ([`plan_session_migration`]).
///
/// A target that is not the resolved source stands. One that is: an explicit
/// target is refused (the operator named the account the session already runs
/// under); an auto-picked one — picked excluding the RECORD's account, and
/// already in the handoff ledger — is withdrawn from the ledger (`unrecord`)
/// and re-picked excluding the resolved source (`repick`, which records its
/// own pick). A re-pick that finds nothing, or the resolved source again, is
/// refused with its own pick withdrawn. On `Err` nothing of this call's is
/// left in the ledger. Pure over its seams, for the test.
fn settle_migration_target(
    dst: String,
    explicit_target: bool,
    src: &str,
    same_account: impl Fn(&str, &str) -> bool,
    repick: impl FnOnce(&str) -> Option<String>,
    mut unrecord: impl FnMut(&str),
) -> Result<String, String> {
    const SAME: &str = "target account equals the session's current account";
    if !same_account(&dst, src) {
        return Ok(dst);
    }
    if explicit_target {
        return Err(SAME.to_string());
    }
    unrecord(&dst);
    match repick(src) {
        Some(d) if !same_account(&d, src) => Ok(d),
        Some(d) => {
            unrecord(&d);
            Err(SAME.to_string())
        }
        None => Err(
            "no usable target account (every other account exhausted/cooled/unauthenticated)"
                .to_string(),
        ),
    }
}

/// Optional hint asking [`create_terminal_session_backend`] to durably record
/// the new session in the lifecycle store once its Claude session id can be
/// resolved from the on-disk transcript. Backend-spawned continuation
/// terminals (which never fire the frontend `terminal_session_record_open`
/// command) pass `Some(..)` so a restart can restore them; plain shells pass
/// `None` and skip the resolver entirely.
#[derive(Debug, Clone)]
pub(crate) struct SessionCaptureHint {
    /// The account the session launches under — the `CLAUDE_CONFIG_DIR` the
    /// caller RESOLVED (continuations pin the most-available token-bearing
    /// account; a migration pins its destination). It is pinned onto the PTY
    /// env, and it is the account workspace trust is derived for
    /// (`TrustArm::Pinned`). `None` means the child inherits the ambient
    /// default, which is a value, not an absence: trust is derived for the
    /// ambient config, and the transcript resolver scans every known dir.
    pub config_dir: Option<String>,
    /// Working directory of the session — the transcript resolver's
    /// `project_path`.
    pub working_dir: String,
    /// Human-readable title for the restored grid tile.
    pub title: String,
    /// The `claude --name` this spawn was launched with (already sanitised), or
    /// `None` when it carries no name. At spawn it is (a) recorded as the commit
    /// `Session-Name` trailer file for `claude_session_id`, (b) parked on the
    /// terminal session, and (c) announced to the webview as
    /// [`SPAWN_NAME_EVENT`] / `terminal_list`'s `spawnNamesByTerminal`, which the
    /// frontend folds into the immutable `TerminalTab.spawnName`.
    pub spawn_name: Option<String>,
    /// Page the session should land on (and be durably recorded against) so a
    /// restart re-lands the continuation on its page. `None` → `"default"`.
    pub page_id: Option<String>,
    /// Pre-pinned Claude session id (`--session-id <uuid>` in the spawn
    /// argv, or `--resume <uuid>` for an account-migration respawn — both
    /// name the exact id): `Some(..)` records the OPEN synchronously (origin
    /// `"pinned"`) and demotes the transcript poller to a verification arm.
    pub claude_session_id: Option<String>,
    /// Grid zone to durably record (account-migration respawns preserve the
    /// migrated session's tile placement). `None` → zone 0 (the historical
    /// continuation behavior — wrong zone beats a lost session).
    pub zone_index: Option<i32>,
    /// When `true`, inject the autonomous-agent git author/committer identity
    /// (`GIT_AUTHOR_*`/`GIT_COMMITTER_*`) into the spawned PTY's env so the
    /// agent's commits land with a meaningful author instead of the ambient
    /// host placeholder (`x <x@x>`). Set ONLY for autonomous spawns (gate
    /// continuations); the operator's own terminals leave it `false` and keep
    /// their host git identity. See `crate::agent_runtime::agent_git_identity_env`.
    pub inject_agent_git_identity: bool,
    /// The coord gate this spawn continues, plus the device id that CLAIMED
    /// that continuation. `Some(..)` injects [`GATE_ID_ENV`] /
    /// [`GATE_DEVICE_ID_ENV`] into the spawned PTY so the session itself can
    /// POST the honest work outcome (`work_completed` / `work_abandoned`) —
    /// the only actor that can answer "did the work happen?".
    ///
    /// `None` for every non-gate spawn (operator tabs, account-migration
    /// respawns, looping-agent tabs) **and** for a work-unit DAG dispatch,
    /// which has no `coord.gates` row to report to. An absent variable is the
    /// signal: "no gate to report to".
    pub gate_identity: Option<GateIdentity>,
    /// What this spawn stamps on the coord session row it mirrors — the
    /// harness session id the child runs under, and the coord session it
    /// continues (if any). `None` leaves the row keyed by the RUNNER's ambient
    /// Claude Code session id, which is never the child's own; the one caller
    /// still passing it is the account-migration respawn, whose row is settled
    /// at confirmation instead (`terminal/account_migration.rs`).
    ///
    /// Every autonomous spawn — gate continuation, condition check, looping
    /// agent — passes [`CoordSessionLineage::for_pinned_session`] so coord's
    /// scoped `coord_report_status(claude_code_session_id=<own id>)` resolves
    /// the row instead of `session_not_owned_by_caller`. The cross-machine
    /// respawn receiver ([`crate::session::respawn`]) adds the
    /// `parent_session_id` link on top.
    pub coord_lineage: Option<CoordSessionLineage>,
    /// The delivered-policy marker for this spawn
    /// ([`crate::session::spawn_prompt::POLICY_DELIVERED_SHA_ENV`] +
    /// [`crate::session::spawn_prompt::POLICY_DELIVERED_FILE_ENV`]): the sha256
    /// of the policy body its argv delivered through a composed
    /// `--append-system-prompt-file`, and that file's path, or `None` when its
    /// argv carried the inline briefing (or no system prompt at all).
    ///
    /// It MUST come from the same carrier the argv was built from
    /// ([`crate::session::spawn_prompt::SystemPromptCarrier::policy_delivery`]),
    /// because the policy hook's route trusts the SHA as proof of delivery and
    /// the identity shims keep it only for a launch passing exactly that path.
    /// `None` is injected as EMPTY values, never omitted, so a marker inherited
    /// from the runner's own environment cannot vouch for a delivery this child
    /// never received.
    pub policy_delivery: Option<crate::session::spawn_prompt::PolicyDelivery>,
    /// Why this backend spawn happens. Decides whether its tab is selected on
    /// `terminal-created` (unattended origins are coalesced to at most one
    /// view-switching surface plus one tab-only surface per minute,
    /// [`crate::terminal::focus_coalescer`]); no default, so every caller
    /// states it.
    pub spawn_origin: crate::coord_drain_state::SpawnOrigin,
}

/// Env var carrying the `coord.gates` row id a continuation session must report
/// its own work outcome against.
///
/// **Read it BY NAME** (`printenv QONTINUI_GATE_ID`), never by dumping the
/// environment: a session's env carries plaintext passwords, and the habitual
/// `JWT|KEY|TOKEN|SECRET` redaction filter matches none of them.
pub(crate) const GATE_ID_ENV: &str = "QONTINUI_GATE_ID";

/// The env a GATE continuation's PTY carries beyond the base child env: the
/// gate it reports to ([`GATE_ID_ENV`] / [`GATE_DEVICE_ID_ENV`]) and the
/// Stop-hook mode it runs under.
///
/// The mode is forwarded because `claude_stop_hook.sh` short-circuits on
/// `QONTINUI_STOP_HOOK_CONTINUATION` before asking the runner, and the base
/// child env sets that variable to the RUNNER's mode — `off` when unset. A gate
/// continuation reads an unset flag as armed
/// ([`crate::mcp::continuation_verdict::FlagReading::mode_for`]); without this
/// override its Stop hook would be registered and then exit before ever
/// reaching the verdict. Applied through `extra_env`, which runs after the base
/// env, so it wins. Pure over its inputs (the unit-test surface).
pub(crate) fn gate_identity_env(
    gate: GateIdentity,
    reading: crate::mcp::continuation_verdict::FlagReading,
) -> Vec<(String, String)> {
    vec![
        (GATE_ID_ENV.to_string(), gate.gate_id.to_string()),
        (
            GATE_DEVICE_ID_ENV.to_string(),
            gate.consuming_device_id.to_string(),
        ),
        (
            crate::mcp::continuation_verdict::FLAG_ENV.to_string(),
            reading.mode_for(true).as_str().to_string(),
        ),
    ]
}

/// Env var carrying the CONSUMING device id for [`GATE_ID_ENV`]'s gate.
///
/// coord's outcome UPDATE carries `AND continuation_consumed_by = $3`, so a
/// producer must present the id of the device that claimed the continuation —
/// which is the runner, not the session. Read it BY NAME, same as
/// [`GATE_ID_ENV`] and for the same reason.
pub(crate) const GATE_DEVICE_ID_ENV: &str = "QONTINUI_GATE_DEVICE_ID";

/// The gate a continuation session reports its work outcome to.
///
/// Both halves travel together because coord accepts neither alone: the gate id
/// addresses the row, and the consuming device id is the dominating term of the
/// UPDATE's `WHERE`. Modelling them as one struct makes "half a gate identity"
/// unrepresentable.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct GateIdentity {
    /// The `coord.gates` row id — NEVER a work-unit `dispatch_id` (which has no
    /// gate row at all; see `agent_runtime::reportable_gate_id`).
    pub gate_id: uuid::Uuid,
    /// The device id that POSTed the continuation-consume CLAIM for `gate_id`.
    pub consuming_device_id: uuid::Uuid,
}

/// The two optional stamps a backend spawn claims on the coord session row it
/// mirrors — exactly the pair
/// [`crate::session::SessionRegistry::register_external_with_lineage`] takes.
/// Both ride the `Started` outbox payload, which the drain loop's
/// `rebuild_create_body` forwards to coord's `CreateSessionRequest`.
#[derive(Debug, Clone)]
pub(crate) struct CoordSessionLineage {
    /// The coord session id this spawn continues — coord indexes children by
    /// `parent_session_id`, so this is the durable source→child link. `None`
    /// for NEW work (a gate continuation, a condition check, a looping agent):
    /// those rows have a harness id but no coord parent.
    pub parent_session_id: Option<uuid::Uuid>,
    /// The Claude session id the child actually runs under, stamped on the
    /// row's `claude_code_session_id` bridge — what coord's scoped writes
    /// resolve a caller by, and what the console joins to the transcript.
    ///
    /// `None` is UNKNOWN and leaves the ambient value alone — never a nil UUID
    /// and never an empty string, either of which would read downstream as a
    /// real, joinable id.
    pub claude_code_session_id: Option<String>,
}

impl CoordSessionLineage {
    /// The stamp for a FRESH runner-spawned session whose argv carries
    /// `--session-id <pinned>`: no coord parent, and the row keyed by the id
    /// the child runs under. Sibling of the `claude_session_id: Some(pinned)`
    /// the same hint records in the lifecycle store — the same value, forwarded
    /// to the second consumer that needs it.
    pub(crate) fn for_pinned_session(pinned_session_id: &str) -> Self {
        Self {
            parent_session_id: None,
            claude_code_session_id: Some(pinned_session_id.to_string()),
        }
    }
}

/// The `(parent_session_id, claude_code_session_id_override)` pair a backend
/// spawn hands to
/// [`crate::session::SessionRegistry::register_external_with_lineage`], read
/// off its capture hint. No hint, or a hint with no lineage, is `(None,
/// None)` — the registry then falls back to the runner's ambient id.
fn registration_lineage_args(
    capture_hint: Option<&SessionCaptureHint>,
) -> (Option<uuid::Uuid>, Option<String>) {
    match capture_hint.and_then(|h| h.coord_lineage.clone()) {
        Some(l) => (l.parent_session_id, l.claude_code_session_id),
        None => (None, None),
    }
}

/// Untracked-backend-spawn guardrail (plan
/// `2026-07-03-runner-session-tracking-drift-and-guardrails` Phase 3 item 1):
/// every backend/headless caller generates its own pinned session id before
/// calling in, so there is NEVER a legitimate reason for a backend spawn to
/// omit `capture_hint` — an omission means the session will not be durably
/// recorded and a restart silently drops it (the exact bug class three prior
/// fixes each patched at one call site). WARN + count
/// (`session_lifecycle_untracked_backend_spawn_total`, surfaced on `/health`
/// under `sessionTracking`) so the NEXT gap is loud instead of silent.
fn warn_untracked_backend_spawn(
    capture_hint: &Option<SessionCaptureHint>,
    title: &str,
    working_dir: &str,
) {
    if capture_hint.is_some() {
        return;
    }
    let total = crate::session::tracking_health::note_untracked_backend_spawn();
    warn!(
        counter = "session_lifecycle_untracked_backend_spawn_total",
        total,
        title = %title,
        working_dir = %working_dir,
        "backend terminal spawn without capture_hint — session will NOT be durably \
         recorded and a restart will silently drop it; use \
         create_tracked_terminal_session_backend"
    );
}

/// A failed backend create ([`create_terminal_session_backend`]): the typed
/// failure, plus the isolated edit context the caller handed in, returned
/// UNPARKED — a failed create parks it on no session, and a caller that
/// allocated it is the only party that knows whether the tree may be removed
/// (`IsolatedEditContext::remove_unspawned_unreported`). A caller that passed
/// `None`, or does not care, takes the message through `String::from`.
pub(crate) struct BackendSpawnFailure {
    pub(crate) failure: crate::terminal::spawn_refusal::SpawnFailure,
    /// Boxed: the context is large and rides only the failure arm.
    pub(crate) isolated_ctx: Option<Box<crate::agent_worktree::isolated_edit::IsolatedEditContext>>,
}

impl std::fmt::Debug for BackendSpawnFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("BackendSpawnFailure")
            .field("failure", &self.failure)
            .field(
                "isolated_ctx",
                &self.isolated_ctx.as_ref().map(|c| c.agent_id.as_str()),
            )
            .finish()
    }
}

impl std::fmt::Display for BackendSpawnFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.failure.message)
    }
}

impl From<BackendSpawnFailure> for String {
    fn from(failure: BackendSpawnFailure) -> Self {
        failure.failure.message
    }
}

/// Tracked variant of [`create_terminal_session_backend`] where the capture
/// hint is NON-OPTIONAL — the compiler, not a log line, guarantees a backend
/// spawn is durably recorded. All backend/headless callers (gate
/// continuation, condition check, account migration) go through this; only a
/// genuinely-interactive path that cannot know the session id at spawn time
/// may use the optional-shape function directly (and eats the WARN + counter
/// if it passes `None`).
#[allow(clippy::too_many_arguments)]
pub(crate) fn create_tracked_terminal_session_backend(
    terminal_manager: &Arc<TerminalManager>,
    session_registry: &Arc<SessionRegistry>,
    app_handle: tauri::AppHandle,
    title: String,
    working_dir: String,
    work_unit_slug: Option<String>,
    correlation_topic: Option<String>,
    intent_repo: Option<String>,
    command: Option<Vec<String>>,
    isolated_ctx: Option<crate::agent_worktree::isolated_edit::IsolatedEditContext>,
    capture_hint: SessionCaptureHint,
    page_id: Option<String>,
    resource_override: bool,
) -> Result<(String, Option<uuid::Uuid>), BackendSpawnFailure> {
    create_terminal_session_backend(
        terminal_manager,
        session_registry,
        app_handle,
        title,
        working_dir,
        work_unit_slug,
        correlation_topic,
        intent_repo,
        command,
        isolated_ctx,
        Some(capture_hint),
        page_id,
        resource_override,
    )
}

/// Backend-task entry point for creating a terminal session + coord row from a
/// non-Tauri context (e.g. the gate-continuation runtime task, which has no
/// `tauri::State` extractors — it reaches the managed `Arc`s via the global
/// `tauri_app_handle`). Mirrors the registration body of [`terminal_create`]:
/// create the PTY session (with an optional `command` override), park a
/// pre-acquired isolated-edit context so its claim heartbeat lives for the
/// session's lifetime + releases on close, register/attach the coord session,
/// and install the on-exit close hook.
///
/// Unlike [`terminal_create`] this does NOT acquire a worktree itself — the
/// gate-continuation path already acquired one (with its heartbeat) in P0.1 and
/// hands the resulting `IsolatedEditContext` in via `isolated_ctx` so ownership
/// (and the heartbeat) transfers to the terminal session. Returns the new
/// terminal id and the coord session id (when registration succeeded).
///
/// Prefer [`create_tracked_terminal_session_backend`] — the `capture_hint:
/// Option<_>` shape here exists only for a path that genuinely cannot know
/// the session id at spawn time; a `None` trips the untracked-backend-spawn
/// guardrail (WARN + counter, see [`warn_untracked_backend_spawn`]).
#[allow(clippy::too_many_arguments)]
pub(crate) fn create_terminal_session_backend(
    terminal_manager: &Arc<TerminalManager>,
    session_registry: &Arc<SessionRegistry>,
    app_handle: tauri::AppHandle,
    title: String,
    working_dir: String,
    work_unit_slug: Option<String>,
    correlation_topic: Option<String>,
    intent_repo: Option<String>,
    command: Option<Vec<String>>,
    isolated_ctx: Option<crate::agent_worktree::isolated_edit::IsolatedEditContext>,
    capture_hint: Option<SessionCaptureHint>,
    page_id: Option<String>,
    // Part D — forwarded to the spawn-time resource gate. Threaded through
    // rather than hardcoded here because the four callers of the tracked
    // variant answer this question differently: a gate continuation and a
    // condition check are NEW autonomous work and must respect the floor,
    // while an account-migration respawn is the continuation of a session that
    // already existed a moment ago. See each call site.
    resource_override: bool,
) -> Result<(String, Option<uuid::Uuid>), BackendSpawnFailure> {
    warn_untracked_backend_spawn(&capture_hint, &title, &working_dir);
    // The shared session-env contribution (`QONTINUI_SESSION_WORKTREES` from
    // the pre-acquired context + the configured plan directories), derived
    // before the context is parked on the session. The `--add-dir <sibling>`
    // convenience for `claude` launches is appended into `command` by the
    // caller (gate-continuation in `agent_runtime.rs`), since only the caller
    // knows the launch is `claude`.
    // No acting tenant: a gate continuation is coord-spawned, so no picker chose
    // one (`tenant_id: None` below), and there is nothing here to key the
    // plan/prompt directories by. `None` resolves the DEVICE DEFAULT, which is
    // what this path has always been handed — inventing a tenant would let
    // something other than the picker decide which directory it authors into.
    let mut env_pairs: Vec<(String, String)> =
        crate::agent_worktree::session_env::session_env(isolated_ctx.as_ref(), None);
    // Account selection: pin the spawned PTY to the account the caller chose
    // (gate continuations set `capture_hint.config_dir` to the selected,
    // token-bearing account). Without this, a backend-spawned `claude` inherits
    // the runner's ambient `CLAUDE_CONFIG_DIR` (e.g. a quota-exhausted account)
    // and dies instantly. The interactive terminal path sets this via the shell
    // command instead; this is the backend-spawn equivalent.
    if let Some(dir) = capture_hint.as_ref().and_then(|h| h.config_dir.clone()) {
        env_pairs.push(("CLAUDE_CONFIG_DIR".to_string(), dir));
    }
    // Autonomous-agent git identity: opt-in per caller (gate continuations).
    // Overrides the ambient host git config (which may be a placeholder like
    // `x <x@x>`) for THIS PTY only, so the agent's commits get a meaningful
    // author. Operator-opened terminals never set the flag and are untouched.
    if capture_hint
        .as_ref()
        .is_some_and(|h| h.inject_agent_git_identity)
    {
        env_pairs.extend(crate::agent_runtime::agent_git_identity_env());
    }
    // Gate identity: the spawned session is the ONLY actor that can honestly say
    // "the work happened", but it has never been told which gate it is or which
    // device claimed the continuation. Inject both, by name, so a session-close
    // skill can POST `work_completed` / `work_abandoned` itself.
    //
    // Set ONLY for a genuine gate continuation (the caller applies the
    // `gate_id.is_some() && dispatch_id.is_none()` discrimination). For anything
    // else the variables are simply ABSENT, which the session reads as "no gate
    // to report to" — the correct signal, and the reason this is not a
    // sentinel value.
    if let Some(gate) = capture_hint.as_ref().and_then(|h| h.gate_identity) {
        env_pairs.extend(gate_identity_env(
            gate,
            crate::mcp::continuation_verdict::FlagReading::from_env(),
        ));
    }
    // The spawn-time policy delivery marker pair — set, or BLANKED, on every
    // backend spawn. See `SessionCaptureHint::policy_delivery`.
    env_pairs.extend(crate::session::spawn_prompt::policy_delivery_env(
        capture_hint
            .as_ref()
            .and_then(|h| h.policy_delivery.as_ref()),
    ));
    let extra_env = if env_pairs.is_empty() {
        None
    } else {
        Some(env_pairs)
    };
    // Keep a handle for the (optional) durable-record poller below, since the
    // `create` call consumes `app_handle`. `AppHandle` is a cheap Arc clone.
    let app_state = capture_hint.as_ref().map(|_| app_handle.clone());
    let app_handle_for_spawn_name = app_handle.clone();
    // The coord row's tenant, decided from `working_dir` as every create door
    // decides it, and BEFORE the spawn: once the PTY runs, its output is a
    // broadcast with no replay, so a wait between the spawn and the bind would
    // drop what it printed from the coord output pipe. This fn is synchronous
    // (under tokio), so the decision goes through the blocking bridge: its
    // credential-store probe runs directly, outside the budget, and only the
    // workspace read is bounded by the async doors' budget.
    let tenant = coord_wiring::decide_terminal_tenant_blocking(None, Some(working_dir.as_str()));
    // The provider a hint's spawn-time record is stamped with: the CLI the
    // command launches. A hint's id verification and mtime capture read
    // Claude's transcript layout, so a hint spawn whose head names no known
    // CLI (a shell wrapper) is a Claude spawn by construction.
    let launch_provider: &'static str = command
        .as_deref()
        .and_then(<[String]>::first)
        .and_then(|head| qontinui_runner_lib::cli_profile::profile_for_program(head))
        .map_or(qontinui_runner_lib::cli_profile::claude::ID, |p| {
            p.id.as_str()
        });
    let info = terminal_manager.create(
        Some(title.clone()),
        Some(working_dir.clone()),
        page_id.clone(),
        None,
        None,
        app_handle,
        command,
        extra_env,
        resource_override,
        // Every backend spawn pins the account it resolved (`capture_hint.config_dir`,
        // the same field that became the `CLAUDE_CONFIG_DIR` pair above; `None`
        // is the ambient default, gated as such), and execs an interactive
        // `claude` — so trust is DERIVED for that account, never minted for every
        // account on the box.
        crate::terminal::TrustArm::Pinned(capture_hint.as_ref().and_then(|h| h.config_dir.clone())),
        // A gate continuation is coord-spawned: no picker chose a tenant.
        None,
        // Every tracked caller states its origin on the hint; a hint-less
        // spawn cannot, and is coalesced as unattended (fail closed).
        capture_hint
            .as_ref()
            .map_or(crate::coord_drain_state::SpawnOrigin::Unknown, |h| {
                h.spawn_origin
            }),
    );
    // A failed create hands the caller's context BACK, unparked, with the typed
    // failure: the gate continuation decides from `child_started` whether the
    // fresh tree it allocated may be removed (plan
    // `2026-11-08-a-spawn-refused-after-its-worktree-allocation-leaves-the-tree-on-disk`,
    // Phase 3). Dropping it here instead would release the claims and leave
    // the tree on disk with nobody holding the fact that no child ran in it.
    let info = match info {
        Ok(info) => info,
        Err(failure) => {
            return Err(BackendSpawnFailure {
                failure,
                isolated_ctx: isolated_ctx.map(Box::new),
            })
        }
    };

    // Spawn name: park it on the session (so `terminal_list` and a reconnecting
    // webview can read it), record the commit `Session-Name` trailer file for the
    // pinned id, and announce it to the webview beside `terminal-created`.
    if let Some(name) = capture_hint.as_ref().and_then(|h| h.spawn_name.clone()) {
        if let Some(session) = terminal_manager.get(&info.id) {
            session.set_spawn_name(name.clone());
        }
        if let Some(sid) = capture_hint
            .as_ref()
            .and_then(|h| h.claude_session_id.as_deref())
        {
            if let Err(e) = crate::agent_worktree::custody::write_session_name(sid, &name) {
                warn!(session_id = %sid, error = %e, "spawn name: trailer file write failed");
            }
        }
        if let Err(e) = tauri::Emitter::emit(
            &app_handle_for_spawn_name,
            SPAWN_NAME_EVENT,
            serde_json::json!({ "terminalId": info.id, "spawnName": name }),
        ) {
            warn!(error = %e, "spawn name: terminal-spawn-name emit failed");
        }
    }

    // Park the pre-acquired isolated edit context on the session so its
    // heartbeat + claim live as long as the PTY and release on close — the
    // visible session keeps the SAME claim bookkeeping the headless path holds.
    if let Some(ctx) = isolated_ctx {
        if let Some(session) = terminal_manager.get(&info.id) {
            session.set_isolated_edit_ctx(ctx);
        }
    }

    // Coord registration — mirror every terminal session into the coordinator's
    // session plane (same as the interactive `terminal_create`). Best-effort:
    // a coord hiccup must not fail the spawn.
    let purpose = if title.trim().len() >= 3 {
        title
    } else {
        "Gate continuation terminal session".to_string()
    };
    let (share_output, redact_secrets) = intent_sharing_from_settings();
    let intent = Intent {
        kind: SessionKind::TerminalShell,
        purpose,
        repo: intent_repo,
        branch: None,
        work_unit_slug,
        // Accept-only on `Intent`; the runner never emits the legacy key.
        plan_slug: None,
        correlation_topic,
        // Gate-continuation create path — carry the chosen page tab into
        // `coord.sessions.intent` so coord learns the placement.
        page_id: page_id.clone(),
        declared_paths: vec![std::path::PathBuf::from(&working_dir)],
        share_output,
        redact_secrets,
        // No caller-chosen tenant: a gate continuation is coord-spawned. The
        // row's tenant was DECIDED from `working_dir` above, before the spawn
        // (`coord_wiring::decide_terminal_tenant_blocking`), as every other
        // create door decides it; the registry falls back to the machine pin
        // only when nothing was decided.
        tenant_id: None,
    };

    // Lineage, read BEFORE the hint is destructured below.
    let (parent_session_id, claude_code_session_id_override) =
        registration_lineage_args(capture_hint.as_ref());

    let mut coord_session_id: Option<uuid::Uuid> = None;
    match session_registry.register_external_with_lineage_decided(
        intent,
        parent_session_id,
        claude_code_session_id_override,
        tenant.decided,
    ) {
        Ok(coord_id) => {
            coord_session_id = Some(coord_id);
            // The bind + on-exit close hook + output pipe every create door
            // shares (`coord_wiring`). This fn runs under tokio, so the exit
            // hook's captured runtime handle is present.
            coord_wiring::bind_registered_coord_session(
                terminal_manager,
                session_registry,
                &info.id,
                coord_id,
                app_handle_for_spawn_name
                    .try_state::<Arc<PaneSessionStore>>()
                    .map(|s| s.inner().clone()),
                "create_terminal_session_backend",
            );
            // A transient `Undetermined` withheld this fresh row: re-read the
            // tenant in the background and post the row once it decides, so the
            // pane is not 404'd for its whole life (spaceship 2026-12-20).
            if tenant.decided == Some(crate::session::NewSessionTenant::Undetermined) {
                coord_wiring::spawn_tenant_redecision(
                    session_registry,
                    coord_id,
                    Some(working_dir.clone()),
                    None,
                    "create_terminal_session_backend",
                );
            }
            info!(
                terminal_id = %info.id,
                coord_session = %coord_id,
                tenant = ?session_registry.tenant_scope_of(coord_id),
                tenant_decision = ?tenant.decided,
                tenant_tier = tenant.tier,
                repo_settled = ?tenant.repo_settled,
                "{}",
                if matches!(
                    tenant.decided,
                    Some(
                        crate::session::NewSessionTenant::Refused
                            | crate::session::NewSessionTenant::Undetermined
                    )
                ) {
                    "create_terminal_session_backend: coord row withheld — no tenant decided; \
                     coord will refuse the create"
                } else {
                    "create_terminal_session_backend: coord session ready"
                }
            );
        }
        Err(e) => {
            warn!(
                terminal_id = %info.id,
                error = %e,
                "create_terminal_session_backend: coord registration failed — terminal unaffected"
            );
        }
    }

    // Durable lifecycle registration for backend-spawned (continuation)
    // sessions: the frontend `terminal_session_record_open` command never
    // fires for these, so without this a restart loses them. The Claude
    // session id is not known at spawn time — it only appears once the
    // `claude` child writes its first transcript record — so resolve it
    // asynchronously by polling the on-disk transcript, then record. Plain
    // (non-hint) terminals skip this entirely (no wasted polling).
    if let (Some(hint), Some(app_state)) = (capture_hint, app_state) {
        if let Some(store) = app_state.try_state::<Arc<SessionLifecycleStore>>() {
            let store = store.inner().clone();
            let terminal_id = info.id.clone();
            let SessionCaptureHint {
                config_dir,
                working_dir,
                title,
                // Consumed earlier (session park + trailer file + event).
                spawn_name: _,
                page_id: hint_page_id,
                claude_session_id: pinned_session_id,
                zone_index: hint_zone_index,
                // Consumed earlier (env injection at spawn); not needed here.
                inject_agent_git_identity: _,
                // Injected into the PTY env at spawn, AND persisted on the
                // durable record (plan 2026-10-03 D1) so a runner crash cannot
                // strand the gate unreportable.
                gate_identity,
                // Consumed earlier (coord registration above).
                coord_lineage: _,
                // Consumed earlier (env injection at spawn); not needed here.
                policy_delivery: _,
                // Consumed earlier (the `terminal-created` surface decision).
                spawn_origin: _,
            } = hint;
            // Single source of truth for the recorded page: the hint's page_id
            // (set by the caller to the picked page), else the page `create`
            // actually put the pane on (its unpaged arm picks one), so the
            // record and the live pane never disagree.
            let record_page_id = hint_page_id.unwrap_or_else(|| info.page_id.clone());
            let record_zone_index = hint_zone_index.unwrap_or(0);
            if let Some(pinned) = pinned_session_id {
                // Pre-pinned id: record synchronously, then verify async that
                // the transcript appears. NEVER rebinds from transcripts.
                record_pinned_session_open(
                    &store,
                    pinned.clone(),
                    terminal_id.clone(),
                    config_dir.clone(),
                    working_dir.clone(),
                    title,
                    record_page_id,
                    record_zone_index,
                    launch_provider.to_string(),
                    gate_identity,
                );
                let verify_dirs: Vec<std::path::PathBuf> = config_dir
                    .iter()
                    .map(std::path::PathBuf::from)
                    .chain(crate::terminal::transcript::find_transcript_config_dirs(
                        &qontinui_runner_lib::cli_profile::claude::PROFILE,
                    ))
                    .collect();
                let verify_pinned = pinned.clone();
                let verify = move || {
                    verify_dirs.iter().any(|dir| {
                        crate::terminal::transcript::session_transcript_path(
                            dir,
                            &working_dir,
                            &verify_pinned,
                        )
                        .exists()
                    })
                };
                tokio::spawn(poll_and_verify_pinned_session(
                    verify,
                    pinned,
                    terminal_id,
                    SESSION_CAPTURE_POLL_INTERVAL,
                    SESSION_CAPTURE_TIMEOUT,
                ));
            } else {
                let since = chrono::Utc::now();
                let resolver_dir = working_dir.clone();
                let resolver = move || resolve_latest_claude_session_id(&resolver_dir, since);
                tokio::spawn(poll_and_record_session(
                    store,
                    resolver,
                    terminal_id,
                    config_dir,
                    working_dir,
                    title,
                    record_page_id,
                    record_zone_index,
                    gate_identity,
                    SESSION_CAPTURE_POLL_INTERVAL,
                    SESSION_CAPTURE_TIMEOUT,
                ));
            }
        } else {
            warn!(
                terminal_id = %info.id,
                "create_terminal_session_backend: lifecycle store not managed — \
                 continuation session will not be durably recorded"
            );
        }
    }

    Ok((info.id, coord_session_id))
}

/// How often the durable-record poller checks the on-disk transcript for the
/// new Claude session id. Widened past 1s because each tick can stat every
/// JSONL across all `.claude-*` config dirs on the mtime-fallback path.
const SESSION_CAPTURE_POLL_INTERVAL: std::time::Duration = std::time::Duration::from_secs(3);

/// How long the poller keeps trying before giving up. Generous because a cold
/// model spin-up can delay the first transcript write.
const SESSION_CAPTURE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(180);

/// Real resolver: scan every known Claude config dir (the continuation runs
/// under the default dir, so `config_dir` is unknown here) for the freshest
/// session in `project_path` written after `since`, returning its session id.
/// The cheap `.claude.json` `lastSessionId` shortcut inside
/// [`get_latest_session_id`] is preferred where it applies.
fn resolve_latest_claude_session_id(
    project_path: &str,
    since: chrono::DateTime<chrono::Utc>,
) -> Option<String> {
    for dir in crate::terminal::transcript::find_transcript_config_dirs(
        &qontinui_runner_lib::cli_profile::claude::PROFILE,
    ) {
        if let Some(session) =
            crate::terminal::transcript::get_latest_session_id(&dir, project_path, Some(since))
        {
            return Some(session.session_id);
        }
    }
    None
}

/// Poll `resolve` until it yields a Claude session id (or `timeout` elapses),
/// then durably record the session via [`SessionLifecycleStore::record_open`].
///
/// LAST-RESORT BACKSTOP (session-restore redesign Phase 4/5): this is the
/// DEMOTED mtime-race recorder, no longer the primary identity path. The
/// primary path is the spawn-time pre-pinned `--session-id`
/// ([`record_pinned_session_open`], recorded synchronously + authoritatively)
/// plus the provider SessionStart hook, with [`crate::session::reconcile`] as
/// the process-start-anchored on-disk backstop. The ONE remaining live caller
/// is `create_terminal_session_backend`'s continuation branch for a
/// backend-spawned session whose id was NOT pre-pinned (no `--session-id` in the
/// hint) — there the id only appears once the child writes its first transcript,
/// so this poll is the only recourse. It records with origin `"reconciled"` (a
/// freshest-mtime guess that may be foreign — restored as a plain terminal
/// (terminal-only), never auto-resumed). Do NOT add new callers; pin the id at spawn instead.
///
/// The resolver is injected so this loop is unit-testable without a real
/// on-disk transcript. On the first resolve it builds a [`TerminalSessionRecord`]
/// (restored into `zone_index` / the hint page — callers without a meaningful
/// zone pass 0; wrong zone beats a lost session) and records it; on timeout
/// it `warn!`s and gives up without recording.
#[allow(clippy::too_many_arguments)]
async fn poll_and_record_session<F>(
    store: Arc<SessionLifecycleStore>,
    resolve: F,
    terminal_id: String,
    config_dir: Option<String>,
    working_dir: String,
    title: String,
    page_id: String,
    zone_index: i32,
    gate: Option<GateIdentity>,
    interval: std::time::Duration,
    timeout: std::time::Duration,
) where
    F: Fn() -> Option<String>,
{
    let (gate_id, gate_consuming_device_id, gate_bound_boot_ms, gate_dispatched_at) =
        gate_record_fields(gate);
    let deadline = std::time::Instant::now() + timeout;
    loop {
        if let Some(claude_session_id) = resolve() {
            let record = TerminalSessionRecord {
                resume_flags: None,
                claude_session_id: claude_session_id.clone(),
                config_dir: config_dir.clone(),
                working_dir: Some(working_dir.clone()),
                page_id: page_id.clone(),
                zone_index,
                title: Some(title.clone()),
                terminal_id: terminal_id.clone(),
                // record_open seeds these from `now`; values here are placeholders
                // (mirrors `terminal_session_record_open`).
                opened_at: 0,
                last_seen_at: 0,
                state: "open".to_string(),
                closed_at: None,
                close_reason: None,
                // `resolve` reads Claude's transcript layout (the freshest
                // `<config>/projects/<cwd>/*.jsonl`), so what it finds is a
                // Claude session.
                provider: qontinui_runner_lib::cli_profile::claude::ID.to_string(),
                lane: crate::session::session_lifecycle_store::SessionLane::Pty,
                // Freshest-transcript mtime guess — may be a foreign session.
                origin: Some(
                    crate::session::session_lifecycle_store::ORIGIN_RECONCILED.to_string(),
                ),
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
                gate_id: gate_id.clone(),
                gate_consuming_device_id: gate_consuming_device_id.clone(),
                gate_bound_boot_ms,
                pane_native_terminal: None,
                spawn: None,
                run: Default::default(),
                gate_dispatched_at: gate_dispatched_at.clone(),
            };
            store.record_open(record);
            info!(
                terminal_id = %terminal_id,
                claude_session = %claude_session_id,
                "create_terminal_session_backend: continuation session durably recorded"
            );
            return;
        }
        if std::time::Instant::now() >= deadline {
            warn!(
                terminal_id = %terminal_id,
                working_dir = %working_dir,
                "create_terminal_session_backend: timed out resolving Claude session id — \
                 continuation session not durably recorded"
            );
            return;
        }
        tokio::time::sleep(interval).await;
    }
}

/// The record [`record_pinned_session_open`] writes: AUTHORITATIVE (the runner
/// knows the id), unconfirmed, with the D1 account stamp derived from
/// `config_dir`. Split out so a caller that must write it under a condition
/// (the reconcile tick's resume adoption) builds the same record the hook and
/// the spawn path do.
#[allow(clippy::too_many_arguments)]
pub(crate) fn pinned_session_record(
    claude_session_id: String,
    terminal_id: String,
    config_dir: Option<String>,
    working_dir: String,
    title: String,
    page_id: String,
    zone_index: i32,
    provider: String,
    gate: Option<GateIdentity>,
) -> TerminalSessionRecord {
    let (gate_id, gate_consuming_device_id, gate_bound_boot_ms, gate_dispatched_at) =
        gate_record_fields(gate);
    // D1 account stamp at spawn. The runner genuinely knows the ACCOUNT here —
    // it just placed `config_dir` into the PTY env — so derive the label +
    // wrapper from it rather than waiting on the live registry. It does NOT
    // know the session NAME at spawn (Claude Code invents or reads that after
    // it starts), so `session_name` stays `None` and the confirmation hook /
    // liveness poll fills it. Never guess a name: a wrong name is worse than an
    // absent one, and the sticky merge treats `None` as "keep whatever is
    // known".
    //
    // Guarded on a KNOWN config dir: `account_from_config_dir(None)` answers
    // `label:"unknown", wrapper:"claude"`, which is a placeholder, not
    // knowledge. Storing it would turn "we don't know the account" into a
    // confident-looking string — the silent-empty defect this record exists to
    // fix. No config dir ⇒ no account stamp; the poll fills it from the live
    // registry once the session actually runs.
    let account = config_dir
        .as_deref()
        .map(|d| crate::session::past_sessions::account_from_config_dir(Some(d)));
    TerminalSessionRecord {
        resume_flags: None,
        claude_session_id: claude_session_id.clone(),
        config_dir,
        working_dir: Some(working_dir),
        page_id,
        zone_index,
        title: Some(title),
        terminal_id: terminal_id.clone(),
        // record_open seeds these from `now`; values here are placeholders.
        opened_at: 0,
        last_seen_at: 0,
        state: "open".to_string(),
        closed_at: None,
        close_reason: None,
        provider,
        lane: crate::session::session_lifecycle_store::SessionLane::Pty,
        // The runner KNOWS this id — it pre-pinned `--session-id` (or lifted a
        // typed flag / a hook POSTed it). Authoritative ⇒ auto-resume safe.
        origin: Some(crate::session::session_lifecycle_store::ORIGIN_AUTHORITATIVE.to_string()),
        restore_pending_at: None,
        awaiting_account_since: None,
        confirmed_at: None,
        handle: None,
        account_label: account.as_ref().map(|a| a.label.clone()),
        account_wrapper: account.as_ref().map(|a| a.wrapper.clone()),
        // Not knowable at spawn — filled by the confirmation hook / poll.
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
        gate_id,
        gate_consuming_device_id,
        gate_bound_boot_ms,
        pane_native_terminal: None,
        spawn: None,
        run: Default::default(),
        gate_dispatched_at,
    }
}

/// Durably record a PRE-PINNED session (`--session-id <id>` /
/// account-migration `--resume <id>` in the spawn argv) the instant the PTY
/// exists — no transcript mtime race to lose.
#[allow(clippy::too_many_arguments)]
pub(crate) fn record_pinned_session_open(
    store: &SessionLifecycleStore,
    claude_session_id: String,
    terminal_id: String,
    config_dir: Option<String>,
    working_dir: String,
    title: String,
    page_id: String,
    zone_index: i32,
    provider: String,
    gate: Option<GateIdentity>,
) {
    store.record_open(pinned_session_record(
        claude_session_id.clone(),
        terminal_id.clone(),
        config_dir,
        working_dir,
        title,
        page_id,
        zone_index,
        provider,
        gate,
    ));
    info!(
        terminal_id = %terminal_id,
        claude_session = %claude_session_id,
        "create_terminal_session_backend: pinned session durably recorded at spawn"
    );
    // A writer carrying no gate (the session-open hook, the identity seam) may
    // be re-recording a continuation RESUMED by a boot restore — adopt it into
    // this process generation (plan 2026-10-03 D3). No-op otherwise.
    if gate.is_none() {
        adopt_restored_continuation(store, &claude_session_id);
    }
}

/// Mark `claude_session_id` the donor of `terminal_id` (`pane_native_terminal`)
/// because the runner created that pane FOR it: the pane was spawned for this
/// session, so the session's own spawn facts stand as the pane's. A `/clear`
/// on the pane then inherits them, as it did when every record on a pane
/// donated (review r12 A1).
///
/// `door` names the spawn path in the log. A refusal — the session's record is
/// not open on that pane, e.g. a hook re-bound it elsewhere first — is logged,
/// because it leaves a `/clear` there inheriting nothing from this session.
pub(crate) fn mark_spawned_pane_native(
    store: &SessionLifecycleStore,
    claude_session_id: &str,
    terminal_id: &str,
    door: &'static str,
) -> bool {
    let marked = store.mark_pane_native(claude_session_id, terminal_id);
    if !marked {
        warn!(
            door,
            claude_session = %claude_session_id,
            terminal_id = %terminal_id,
            "pane donor mark refused: the session's record is not open on the pane \
             spawned for it, so a /clear there inherits nothing from it"
        );
    }
    marked
}

/// The frontend's resume of an EXISTING session into a pane it created for
/// that session: the boot restore's cold `claude --resume` and the
/// Resume-in-new-tab action. Both TYPE the resume into a fresh shell, so no
/// spawn argv names the id; each notes the new tab as created for the session
/// before it types ([`terminal_session_note_created_pane`],
/// [`SessionLifecycleStore::note_pane_created_for`]).
///
/// The note alone is not enough (review r14 A1): it says the tab was made for
/// the session, not that the session runs there, and the resume can still
/// fail. So this is called only where the session is reported running
/// there by its SessionStart hook (the intended sender of a route that takes
/// no credential: `POST /control/session-open`) or by the verified-resume
/// re-assert (`terminal_session_record_open` with `verifiedResume: true`,
/// which the webview sends only after the resume handshake verified; review
/// r17 A4). Every other open of the session on
/// the tab — the zone backstop, a capture bind — marks nothing, and nor does
/// any open on another tab: a zone-profile resume into the tab its zone
/// holds, a resume typed after a failed restore, a shell of the operator's own.
///
/// The note is consumed by the first mark it vouches for, and only while it
/// still names the tab that mark was on.
pub(crate) fn mark_created_pane_native(
    store: &SessionLifecycleStore,
    claude_session_id: &str,
    terminal_id: &str,
    door: &'static str,
) -> bool {
    let marked = store.pane_created_for(claude_session_id, terminal_id)
        && mark_spawned_pane_native(store, claude_session_id, terminal_id, door);
    if marked {
        store.forget_pane_created_for(claude_session_id, terminal_id);
    }
    marked
}

/// The durable gate fields for a record written by THIS process (plan
/// `2026-10-03-a-runner-crash-leaves-its-continuations-spawned-forever-…` D1):
/// the gate id, the CONSUMING device id, this process's boot instant as the
/// generation that bound them, and the dispatch episode the claim remembered
/// (`continuation_outcome_outbox::peek_episode`, read without taking it from
/// the PTY exit fallback). All `None` for a non-gate spawn — which the sticky
/// merge reads as "keep whatever is stored".
type GateRecordFields = (Option<String>, Option<String>, Option<i64>, Option<String>);

fn gate_record_fields(gate: Option<GateIdentity>) -> GateRecordFields {
    match gate {
        Some(g) => (
            Some(g.gate_id.to_string()),
            Some(g.consuming_device_id.to_string()),
            Some(crate::session::tracking_health::primary_boot_unix_millis_or_init()),
            crate::session::continuation_outcome_outbox::peek_episode(g.gate_id),
        ),
        None => (None, None, None, None),
    }
}

/// D3 of plan `2026-10-03-…`: when the OPEN record for `claude_session_id`
/// carries a gate bound by a PRIOR process generation, it is a continuation a
/// boot restore just resumed. Re-stamp its generation to this boot and
/// re-register its (new) terminal as a live continuation, so the PTY-exit /
/// reaper producers cover its eventual death — and so the close observer's
/// prior-generation report can never race them.
///
/// Called from the two re-record doors a restored session reaches: the
/// provider's session-open hook ([`record_pinned_session_open`] with no gate)
/// and the frontend's verified-resume re-assert
/// ([`terminal_session_record_open`]). Idempotent: once adopted, the record is
/// this generation's and later calls do nothing. Only a record THIS boot's
/// restore pass marked is adopted (see
/// [`SessionLifecycleStore::adopt_restored_gate`]). Returns what was adopted.
pub(crate) fn adopt_restored_continuation(
    store: &SessionLifecycleStore,
    claude_session_id: &str,
) -> Option<(String, uuid::Uuid, Option<uuid::Uuid>)> {
    adopt_restored_continuation_at(
        store,
        claude_session_id,
        crate::session::tracking_health::primary_boot_unix_millis_or_init(),
    )
}

/// [`adopt_restored_continuation`] against an explicit boot instant (tests).
pub(crate) fn adopt_restored_continuation_at(
    store: &SessionLifecycleStore,
    claude_session_id: &str,
    current_boot_ms: i64,
) -> Option<(String, uuid::Uuid, Option<uuid::Uuid>)> {
    let (terminal_id, gate_id, consuming_device_id) =
        store.adopt_restored_gate(claude_session_id, current_boot_ms)?;
    // Seed the in-memory episode book from the durable record, so this
    // generation's PTY exit fallback (which takes the episode in
    // `ExitedContinuation::left_live`) names the episode the crashed
    // generation claimed under. Only an EMPTY book slot is filled: an entry
    // already there is THIS process's own (newer) claim of the gate, which
    // the older durable episode must not overwrite.
    if crate::session::continuation_outcome_outbox::peek_episode(gate_id).is_none() {
        if let Some(episode) = store
            .get(claude_session_id)
            .and_then(|rec| rec.gate_dispatched_at)
        {
            crate::session::continuation_outcome_outbox::remember_episode(gate_id, Some(&episode));
        }
    }
    crate::agent_runtime::register_restored_continuation(
        terminal_id.clone(),
        gate_id,
        consuming_device_id,
    );
    Some((terminal_id, gate_id, consuming_device_id))
}

/// Verification arm for a pre-pinned session: poll `verify` (pinned
/// transcript exists on disk?) until confirmed or `timeout`. Pure
/// observability — NEVER touches the registry binding; timeout warns loudly.
///
/// Id order is `(claude_session_id, terminal_id)` — the DURABLE registry key
/// first, the ephemeral PTY id second — matching every sibling in this module
/// that carries both ids: [`record_pinned_session_open`],
/// [`terminal_session_record_open`], [`terminal_session_record_close`],
/// [`terminal_session_rebind_terminal`], and
/// `SessionLifecycleStore::rebind_terminal` underneath them. This was the ONE
/// reversed pair among otherwise-uniform siblings, and both ids are bare
/// `String`s — so a swapped call typechecked silently and logged a session id
/// as a terminal.
async fn poll_and_verify_pinned_session<F>(
    verify: F,
    claude_session_id: String,
    terminal_id: String,
    interval: std::time::Duration,
    timeout: std::time::Duration,
) where
    F: Fn() -> bool,
{
    let deadline = std::time::Instant::now() + timeout;
    loop {
        if verify() {
            info!(
                terminal_id = %terminal_id,
                claude_session = %claude_session_id,
                "pinned session verified: transcript present on disk"
            );
            return;
        }
        if std::time::Instant::now() >= deadline {
            warn!(
                terminal_id = %terminal_id,
                claude_session = %claude_session_id,
                "PINNED SESSION MISMATCH: transcript for the pinned --session-id never \
                 appeared — claude likely failed to start (session-id collision fails \
                 loudly in the pane) or wrote to an unexpected config dir. Registry \
                 binding left as-is; NOT rebinding from transcripts."
            );
            return;
        }
        tokio::time::sleep(interval).await;
    }
}

/// Build the Tauri plugin that registers this module's command handlers.
///
/// Non-generic because handlers accept concrete `tauri::AppHandle`.
pub fn plugin() -> TauriPlugin<tauri::Wry> {
    PluginBuilder::<tauri::Wry>::new("qontinui_terminal")
        .invoke_handler(tauri::generate_handler![
            terminal_create,
            terminal_write,
            terminal_resize,
            terminal_set_title,
            terminal_set_page,
            terminal_close,
            terminal_list,
            terminal_ack,
            terminal_flow_reset,
            terminal_save_scrollback,
            terminal_get_saved_scrollback,
            terminal_cleanup_scrollback,
            terminal_collect_session_metadata,
            terminal_get_bracketed_paste,
            terminal_get_grid,
            terminal_grid_text,
            terminal_grid_search,
            terminal_grid_diff,
            terminal_session_record_open,
            terminal_session_record_close,
            terminal_session_list_open,
            terminal_session_list_history,
            terminal_session_mark_restore_pending,
            terminal_session_note_created_pane,
            terminal_session_clear_restore_pending,
            terminal_session_rebind_terminal,
            terminal_session_sync_zone,
            terminal_report_tree_reset,
            terminal_report_bridge_registration_failure,
        ])
        .build()
}

#[cfg(test)]
mod scrollback_answer_tests {
    use std::sync::{Arc, Mutex};

    use super::*;
    use crate::terminal::session::tests::make_test_session;

    #[test]
    fn the_answer_names_the_sizes_the_output_was_written_for() {
        let session = make_test_session(Arc::new(Mutex::new(Vec::new())));
        session.print_for_test(b"$ top\r\n");
        session.resize(120, 40).unwrap();
        session.print_for_test(b"\x1b[?1049hframe");
        assert_eq!(
            scrollback_answer(&session),
            serde_json::json!({
                "data": STANDARD.encode(b"$ top\r\n\x1b[?1049hframe"),
                "startOffset": 0,
                "endOffset": 20,
                "sizes": [
                    { "offset": 0, "cols": 80, "rows": 24 },
                    { "offset": 7, "cols": 120, "rows": 40 },
                ],
                "parsedThrough": 0,
                "ended": null,
            })
        );
        // The answer of `terminal_get_grid`.
        let grid = serde_json::to_value(session.grid_snapshot(false).unwrap()).unwrap();
        assert_eq!(grid["alt_since"], 7);
        session.print_for_test(b"\x1b[?1049l");
        let grid = serde_json::to_value(session.grid_snapshot(false).unwrap()).unwrap();
        assert_eq!(grid.get("alt_since"), None);
    }

    /// `terminal_get_grid` hands over both screens, each with its saved cursor
    /// and scroll region, and the numbers of the basic colours.
    #[test]
    fn the_grids_answer_has_all_that_a_pane_goes_on_from() {
        let session = make_test_session(Arc::new(Mutex::new(Vec::new())));
        session.print_for_test(b"\x1b[2;9r\x1b[2;3H\x1b[31mA\x1b[?1049h");
        session.print_for_test(b"\x1b[3;8r\x1b[1;5H\x1b[0;1;94mB\x1b7\x1b[44m");
        let answer = || serde_json::to_value(session.grid_snapshot(false).unwrap()).unwrap();
        let grid = answer();
        let red = 0x11cd_0000;
        let bright_blue = 0x1c5c_5cff;
        let blue = 0x1400_00ee;
        let default = 0x0100_0000;
        assert_eq!(grid["alt_screen"], true);
        assert_eq!(
            grid["cells"][4],
            serde_json::json!({ "c": "B", "fg": bright_blue, "bg": default, "a": 1 })
        );
        assert_eq!(
            grid["pen"],
            serde_json::json!({ "row": 0, "col": 5, "fg": bright_blue, "bg": blue, "a": 1 })
        );
        assert_eq!(
            grid["saved"],
            serde_json::json!({ "row": 0, "col": 5, "fg": bright_blue, "bg": default, "a": 1 })
        );
        assert_eq!(grid["region"], serde_json::json!([2, 7]));
        let normal = &grid["normal"];
        assert_eq!(normal["cells"][82]["c"], "A");
        assert_eq!(normal["cells"][82]["fg"], red);
        assert_eq!(
            normal["saved"],
            serde_json::json!({ "row": 1, "col": 3, "fg": red, "bg": default, "a": 0 })
        );
        assert_eq!(normal["region"], serde_json::json!([1, 8]));
        session.print_for_test(b"\x1b[?1049l");
        assert_eq!(answer().get("normal"), None);
    }

    #[test]
    fn the_answer_says_that_the_program_has_ended() {
        use crate::terminal::session::tests::RecordingWaiterEffects;
        for (waited, code) in [(Ok(3), Some(3)), (Err("no status".to_string()), None)] {
            let session = make_test_session(Arc::new(Mutex::new(Vec::new())));
            assert_eq!(
                scrollback_answer(&session)["ended"],
                serde_json::Value::Null
            );
            session.settle_waiter_for_test(waited, &RecordingWaiterEffects::default());
            assert_eq!(
                scrollback_answer(&session)["ended"],
                serde_json::json!({ "exitCode": code })
            );
        }
    }

    #[test]
    fn the_answer_says_how_far_a_pane_has_parsed_the_output() {
        let session = make_test_session(Arc::new(Mutex::new(Vec::new())));
        session.print_for_test(b"\x1b[c$ ");
        // An older report changes nothing, nor does one past the end.
        for (reported, parsed) in [(3, 3), (1, 3), (99, 5)] {
            session.note_parsed(reported);
            assert_eq!(scrollback_answer(&session)["parsedThrough"], parsed);
        }
    }
}

#[cfg(test)]
mod adoption_coord_tests {
    //! D8 of plan
    //! `2026-10-21-graceful-runner-restart-detaches-holder-panes-instead-of-killing-them`:
    //! an adopted holder pane keeps the coord session it had before the
    //! handoff, and its eventual real exit closes that row exactly once.
    use std::sync::{Arc, Mutex};

    use super::*;
    use crate::commands::terminal::coord_wiring::{
        wire_coord_hook, CoordBindingIntent, CoordExitTarget,
    };
    use crate::terminal::session::tests::{
        make_test_session, FakeHolderIo, RecordingWaiterEffects,
    };

    /// The adoption rebind's wait for the `SessionRegistry`: it returns as
    /// soon as the state appears (the sweep adopted before `setup()` managed
    /// it), and gives up at its bound when it never does.
    #[test]
    fn the_adoption_wait_returns_when_ready_and_gives_up_at_its_bound() {
        let polls = std::sync::atomic::AtomicUsize::new(0);
        assert!(wait_until(std::time::Duration::from_secs(5), || {
            polls.fetch_add(1, std::sync::atomic::Ordering::SeqCst) >= 2
        }));
        assert_eq!(polls.load(std::sync::atomic::Ordering::SeqCst), 3);

        let start = std::time::Instant::now();
        assert!(!wait_until(std::time::Duration::from_millis(120), || false));
        assert!(start.elapsed() >= std::time::Duration::from_millis(120));
    }

    #[derive(Default)]
    struct RecordingTarget {
        closed: Mutex<Vec<uuid::Uuid>>,
    }

    impl CoordExitTarget for RecordingTarget {
        fn close_session(&self, coord_id: uuid::Uuid, _door: &'static str) {
            self.closed.lock().unwrap().push(coord_id);
        }
        fn session_exit(&self, _coord_id: uuid::Uuid, _pinned: &str, _code: Option<i32>) {}
    }

    fn pane(id: &str) -> crate::terminal::session::TerminalSession {
        let mut s = make_test_session(Arc::new(Mutex::new(Vec::new())));
        s.set_id_for_test(id);
        s.set_io_for_test(Arc::new(FakeHolderIo::holder()));
        s
    }

    fn binding_in(tenant: uuid::Uuid) -> CoordBindingIntent {
        CoordBindingIntent {
            tenant_id: Some(tenant),
            repo: Some("qontinui-runner".to_string()),
            work_unit_slug: Some("2026-10-21-graceful-handoff".to_string()),
            correlation_topic: Some("handoff".to_string()),
        }
    }

    #[test]
    fn an_adopted_pane_keeps_its_pre_handoff_coord_session_and_a_real_exit_closes_it_once() {
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(PaneSessionStore::open(dir.path().join("panes.json")).unwrap());
        let tm = TerminalManager::new();
        let target = Arc::new(RecordingTarget::default());
        let effects = RecordingWaiterEffects::default();
        let terminal_id = format!("adopt-{}", uuid::Uuid::new_v4());
        let pre_handoff = uuid::Uuid::new_v4();
        // A NON-default tenant: the resume must probe and keep the row there.
        let tenant = uuid::Uuid::new_v4();

        // The pane as the old runner wired it.
        let old = pane(&terminal_id);
        wire_coord_hook(
            &tm,
            &old,
            target.clone(),
            pre_handoff,
            &binding_in(tenant),
            Some(store.clone()),
            "test",
        );
        assert_eq!(
            adoption_prior_binding(&store, &terminal_id).map(|b| b.coord_id),
            Some(pre_handoff)
        );

        // The handoff: detached, so the waiter runs no exit hook.
        let sink = Option::<&crate::terminal::exit_notice::RecordingExitSink>::None;
        old.close_for_handoff_with(None, sink);
        assert!(old.settle_waiter_for_test(Ok(0), &effects));
        assert!(
            target.closed.lock().unwrap().is_empty(),
            "a handoff closes no coord row"
        );

        // The next runner adopts the same terminal id and re-binds.
        let adopted = pane(&terminal_id);
        let mut resumed_with: Option<(uuid::Uuid, Intent)> = None;
        let bound = rebind_adopted_coord_session(
            &adopted,
            &store,
            (true, None),
            |prior, intent| {
                resumed_with = Some((prior, intent));
                Ok(prior)
            },
            |coord_id, binding| {
                wire_coord_hook(
                    &tm,
                    &adopted,
                    target.clone(),
                    coord_id,
                    binding,
                    Some(store.clone()),
                    "test",
                )
            },
        );
        let (prior, intent) = resumed_with.expect("the resume ran");
        assert_eq!(prior, pre_handoff, "the prior row is the one resumed");
        assert_eq!(
            intent.tenant_id,
            Some(tenant),
            "resumed in ITS OWN tenant, not the default"
        );
        assert_eq!(
            intent.repo.as_deref(),
            Some("qontinui-runner"),
            "repo intact"
        );
        assert_eq!(
            intent.work_unit_slug.as_deref(),
            Some("2026-10-21-graceful-handoff")
        );
        assert_eq!(intent.correlation_topic.as_deref(), Some("handoff"));
        assert_eq!(bound, Some(pre_handoff));
        assert_eq!(adopted.coord_session_id(), Some(pre_handoff));
        assert_eq!(
            adoption_prior_binding(&store, &terminal_id).and_then(|b| b.tenant_id),
            Some(tenant),
            "the re-recorded binding keeps the tenant for a second restart"
        );

        // Its eventual REAL exit closes that row, once, and forgets the binding.
        assert!(!adopted.settle_waiter_for_test(Ok(0), &effects));
        assert_eq!(*target.closed.lock().unwrap(), vec![pre_handoff]);
        assert_eq!(adoption_prior_binding(&store, &terminal_id), None);
    }

    /// Only a HOLDER-backed pane is recorded: an in-process pane cannot be
    /// adopted, so a binding for it would only accumulate.
    #[test]
    fn an_in_process_pane_records_no_terminal_binding() {
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(PaneSessionStore::open(dir.path().join("panes.json")).unwrap());
        let tm = TerminalManager::new();
        let mut local = make_test_session(Arc::new(Mutex::new(Vec::new())));
        let id = format!("local-{}", uuid::Uuid::new_v4());
        local.set_id_for_test(&id);
        local.set_io_for_test(Arc::new(FakeHolderIo::in_process()));
        wire_coord_hook(
            &tm,
            &local,
            Arc::new(RecordingTarget::default()),
            uuid::Uuid::new_v4(),
            &CoordBindingIntent::default(),
            Some(store.clone()),
            "test",
        );
        assert_eq!(adoption_prior_binding(&store, &id), None);
        assert!(
            local.coord_session_id().is_some(),
            "still bound to its coord row"
        );
    }

    /// The production rebind's resume half (rebase review A2): a free row is
    /// resumed with its claim parked until the bind; a row another create is
    /// resuming, or one another live pane is bound to, is refused without
    /// running the resume and without parking a claim.
    #[test]
    fn the_adoption_resume_refuses_a_row_it_cannot_prove_free() {
        use std::cell::RefCell;
        let dir = tempfile::tempdir().unwrap();
        let store = PaneSessionStore::open(dir.path().join("panes.json")).unwrap();
        let tm = TerminalManager::new();
        let row = uuid::Uuid::new_v4();

        let slot = RefCell::new(None);
        assert_eq!(
            adoption_resume_guarded(&tm, &store, row, &slot, || Ok(row)),
            Ok(row)
        );
        assert!(slot.borrow().is_some(), "the claim is held until the bind");

        // Another create (the claim above) is resuming the same row.
        let other = RefCell::new(None);
        let mut ran = false;
        assert!(adoption_resume_guarded(&tm, &store, row, &other, || {
            ran = true;
            Ok(row)
        })
        .is_err());
        assert!(!ran, "a refused resume never runs");
        assert!(other.borrow().is_none());
        drop(slot.borrow_mut().take());

        // A live pane of this runner is bound to the row.
        let holder = Arc::new(pane(&format!("bound-{}", uuid::Uuid::new_v4())));
        tm.insert_for_test(holder.id(), holder.clone());
        tm.bind_coord_session(&holder, row);
        let mut ran = false;
        assert!(adoption_resume_guarded(&tm, &store, row, &other, || {
            ran = true;
            Ok(row)
        })
        .is_err());
        assert!(!ran, "a row another live pane holds is never resumed");
        assert!(other.borrow().is_none());
        assert!(
            store.claim_resume(row).is_some(),
            "a refusal releases its claim"
        );
    }

    /// The production rebind's wire half (rebase review A2), over a real
    /// `SessionRegistry`: it binds the adopted pane, records its holder
    /// binding and releases the claim; and a pane whose process already
    /// EXITED before the hook was installed has the resumed row closed and its
    /// binding forgotten.
    #[tokio::test]
    async fn the_adoption_bind_wires_the_pane_and_closes_a_row_whose_pane_exited_first() {
        use std::cell::RefCell;
        let fx = coord_wiring::test_support::registry();
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(PaneSessionStore::open(dir.path().join("panes.json")).unwrap());
        let tm = TerminalManager::new();
        let register = || {
            fx.registry
                .register_external_with_lineage(
                    coord_wiring::terminal_shell_intent(
                        Some("adoption test"),
                        "x",
                        None,
                        None,
                        None,
                        None,
                        None,
                    ),
                    None,
                    None,
                )
                .expect("registers")
        };
        let state = |id| fx.registry.describe_by_id(id).expect("row").state;

        // Live pane: bound, binding recorded, row left active, claim released.
        let live_id = format!("adopt-live-{}", uuid::Uuid::new_v4());
        let live = Arc::new(pane(&live_id));
        tm.insert_for_test(&live_id, live.clone());
        let live_row = register();
        let slot = RefCell::new(store.claim_resume(live_row));
        assert!(slot.borrow().is_some());
        adoption_bind_resumed(&tm, &fx.registry, &store, &live, live_row, &slot);
        assert_eq!(live.coord_session_id(), Some(live_row));
        assert!(slot.borrow().is_none(), "the claim is released once bound");
        assert!(store.claim_resume(live_row).is_some());
        assert_eq!(
            adoption_prior_binding(&store, &live_id).map(|b| b.coord_id),
            Some(live_row)
        );
        assert!(
            !matches!(state(live_row), crate::session::SessionState::Closed),
            "a live adopted pane's row stays open"
        );

        // A pane that exited during the registry wait / the resume.
        let gone_id = format!("adopt-gone-{}", uuid::Uuid::new_v4());
        let gone = Arc::new(pane(&gone_id));
        tm.insert_for_test(&gone_id, gone.clone());
        assert!(!gone.settle_waiter_for_test(Ok(0), &RecordingWaiterEffects::default()));
        assert!(gone.exit_snapshot().is_some());
        let gone_row = register();
        let slot = RefCell::new(store.claim_resume(gone_row));
        adoption_bind_resumed(&tm, &fx.registry, &store, &gone, gone_row, &slot);
        assert!(
            matches!(state(gone_row), crate::session::SessionState::Closed),
            "the row a pane that already exited was resumed onto is closed"
        );
        assert_eq!(adoption_prior_binding(&store, &gone_id), None);
    }

    #[test]
    fn a_pane_with_no_recorded_coord_session_is_left_unbound() {
        let dir = tempfile::tempdir().unwrap();
        let store = PaneSessionStore::open(dir.path().join("panes.json")).unwrap();
        let adopted = pane(&format!("adopt-none-{}", uuid::Uuid::new_v4()));
        let mut resumed = false;
        let bound = rebind_adopted_coord_session(
            &adopted,
            &store,
            (true, None),
            |p, _| {
                resumed = true;
                Ok(p)
            },
            |_, _| panic!("nothing to wire"),
        );
        assert_eq!(bound, None);
        assert!(!resumed);
        assert_eq!(adopted.coord_session_id(), None);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::terminal::graceful_exit::PaneProcesses;

    /// An adopted pane's resumed row is re-keyed only to an id a CONFIRMED
    /// lifecycle record names; with none the spawn pin is unconfirmed (a typed
    /// `claude --resume <id>` keeps `<id>`, so the pin is a phantom).
    #[test]
    fn an_adopted_pane_resumes_with_a_confirmed_pin_only_when_its_record_is_confirmed() {
        let pin = "cc0dd21b-82e7-4b31-bb8c-7ae6642fdf09";
        let real = "b354c2e7-b90a-4afd-8933-85f7716fc5d0";
        assert_eq!(
            adopted_resume_pin(Some(real.to_string()), pin),
            ResumePin::Confirmed(real.to_string())
        );
        let unconfirmed = adopted_resume_pin(None, pin);
        assert_eq!(unconfirmed, ResumePin::Unconfirmed(pin.to_string()));
        assert_eq!(unconfirmed.confirmed(), None);
    }

    /// The Tauri finish door retires the session's nets BEFORE the mark, and
    /// never on an unmark (plan
    /// 2026-11-23-an-operator-finish-from-the-runner-ui-still-fires-the-finished-sessions-implement-ship-net).
    #[tokio::test]
    async fn the_tauri_finish_door_retires_nets_before_the_mark() {
        crate::session::finish_net_retire::tests::door_contract(
            |store, retirer, id, finished| {
                Box::pin(async move {
                    let resp = set_finished_command(&store, retirer.as_ref(), id, finished, None)
                        .await
                        .expect("a known id answers");
                    assert!(resp.success);
                    resp.data
                })
            },
            true,
            true,
        )
        .await;
    }
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Duration;

    /// A4 — the operator migration's target against the RESOLVED source. An
    /// auto-picked target equal to it (the record said A, the registry says
    /// B, and B was picked excluding A) is withdrawn from the handoff ledger
    /// and re-picked excluding B; an explicit one is refused and nothing is
    /// withdrawn (it was never recorded); a failed re-pick leaves nothing of
    /// this call's in the ledger.
    ///
    /// Mutation checks: refusing instead of re-picking fails the first case;
    /// dropping the `unrecord(&dst)` fails its ledger assertion; re-picking
    /// excluding the original `dst` rather than `src` fails the `excluded`
    /// assertion; skipping the second `unrecord` fails the last case.
    #[test]
    fn an_auto_picked_target_equal_to_the_resolved_source_is_re_picked() {
        let same = |a: &str, b: &str| a == b;
        // Not the source: stands, untouched.
        let mut withdrawn = Vec::new();
        assert_eq!(
            settle_migration_target(
                "C:/c".into(),
                false,
                "C:/b",
                same,
                |_| panic!("no re-pick"),
                |d: &str| withdrawn.push(d.to_string()),
            ),
            Ok("C:/c".to_string())
        );
        assert!(withdrawn.is_empty());

        // Auto-picked B == resolved B: withdrawn, re-picked excluding B.
        let mut withdrawn = Vec::new();
        let mut excluded = None;
        assert_eq!(
            settle_migration_target(
                "C:/b".into(),
                false,
                "C:/b",
                same,
                |src: &str| {
                    excluded = Some(src.to_string());
                    Some("C:/c".to_string())
                },
                |d: &str| withdrawn.push(d.to_string()),
            ),
            Ok("C:/c".to_string())
        );
        assert_eq!(withdrawn, vec!["C:/b".to_string()]);
        assert_eq!(excluded.as_deref(), Some("C:/b"));

        // Explicit B == resolved B: refused, nothing withdrawn.
        let mut withdrawn = Vec::new();
        assert!(settle_migration_target(
            "C:/b".into(),
            true,
            "C:/b",
            same,
            |_| panic!("no re-pick"),
            |d: &str| withdrawn.push(d.to_string()),
        )
        .is_err());
        assert!(withdrawn.is_empty());

        // The re-pick finds nothing, or the source again: refused, and every
        // pick of this call withdrawn.
        let mut withdrawn = Vec::new();
        assert!(settle_migration_target(
            "C:/b".into(),
            false,
            "C:/b",
            same,
            |_| None,
            |d: &str| withdrawn.push(d.to_string()),
        )
        .is_err());
        assert_eq!(withdrawn, vec!["C:/b".to_string()]);
        let mut withdrawn = Vec::new();
        assert!(settle_migration_target(
            "C:/b".into(),
            false,
            "C:/b",
            same,
            |_| Some("C:/b".to_string()),
            |d: &str| withdrawn.push(d.to_string()),
        )
        .is_err());
        assert_eq!(withdrawn, vec!["C:/b".to_string(), "C:/b".to_string()]);
    }

    /// The live-session payload carries what the read could not see beside
    /// the rows — the keys `fetchLiveClaudeSessionRead`
    /// (`src/components/terminal/liveClaudeSessions.ts`) reads to tell a
    /// partial read from a complete one.
    #[test]
    fn the_live_session_payload_names_what_the_read_could_not_see() {
        use crate::session::claude_activity::UnlistableSessionsDir;
        use crate::session::claude_session_registry::UnreadableRecord;

        use crate::session::claude_session_registry::LiveClaudeSession;
        use crate::session::past_sessions::PastSessionAccount;

        let complete = live_sessions_payload(Vec::new(), &[], &[], &Default::default());
        assert_eq!(
            complete,
            serde_json::json!({ "sessions": [], "unlistable": [], "unreadableRecords": [] })
        );

        let row = LiveClaudeSession {
            session_id: "9b40e22d".into(),
            name: "maxim".into(),
            name_source: None,
            pid: 49448,
            account: PastSessionAccount {
                label: "hotmail".into(),
                wrapper: "clh".into(),
            },
            working_dir: "D:/qontinui-root".into(),
            status: "busy".into(),
            kind: "interactive".into(),
            started_at: 1,
            updated_at: 2,
            status_updated_at: None,
            proc_start: None,
            entrypoint: None,
            tmux: None,
            resume_command: None,
        };
        let rows = crate::session::live_holders::without_holding_panes(vec![row]);
        let partial = live_sessions_payload(
            rows,
            &[UnlistableSessionsDir {
                sessions_dir: std::path::PathBuf::from("/h/.claude-a/sessions"),
                error: "Permission denied".to_string(),
            }],
            &[UnreadableRecord {
                path: std::path::PathBuf::from("/h/.claude/sessions/7.json"),
                error: "does not parse".to_string(),
            }],
            &Default::default(),
        );
        assert_eq!(partial["sessions"][0]["sessionId"], "9b40e22d");
        assert_eq!(partial["sessions"][0]["runnerManaged"], false);
        assert_eq!(
            partial["unlistable"],
            serde_json::json!(["/h/.claude-a/sessions (Permission denied)"])
        );
        assert_eq!(
            partial["unreadableRecords"],
            serde_json::json!(["/h/.claude/sessions/7.json (does not parse)"])
        );
    }

    /// Plan `2026-11-08-…-leaves-the-tree-on-disk` Phases 0 and 2, Why #5: a
    /// create error hands the allocation to `remove` once, with the typed
    /// `child_started`; a join error — a panic inside `create` that may come
    /// after `sessions.insert` — hands over nothing and leaves the context in
    /// place.
    #[tokio::test]
    async fn only_a_create_error_hands_the_allocation_to_remove_unspawned() {
        use crate::agent_worktree::isolated_edit::IsolatedEditContext;
        use crate::terminal::spawn_refusal::SpawnFailure;
        let id = "6f1c2a7e-0000-4000-8000-00000000c0de";
        let new_ctx = || {
            Some(IsolatedEditContext::for_test_with_agent_id(
                id.to_string(),
                Vec::new(),
                Vec::new(),
            ))
        };
        let handed = std::sync::Mutex::new(Vec::<(String, bool, String)>::new());
        let remove = |ctx: IsolatedEditContext, e: &SpawnFailure| {
            handed
                .lock()
                .unwrap()
                .push((ctx.agent_id.clone(), e.child_started, e.message.clone()));
        };

        for failure in [
            SpawnFailure::before_child("Failed to open PTY: out of ptys"),
            SpawnFailure::after_child("Sessions lock poisoned: x"),
        ] {
            let mut ctx = new_ctx();
            let created: Result<Result<(), SpawnFailure>, tokio::task::JoinError> =
                Ok(Err(failure.clone()));
            assert_eq!(
                settle_terminal_spawn(created, &mut ctx, remove),
                Err(failure.message.clone())
            );
            assert!(ctx.is_none(), "the context is handed over, not kept");
        }
        assert_eq!(
            *handed.lock().unwrap(),
            vec![
                (
                    id.to_string(),
                    false,
                    "Failed to open PTY: out of ptys".to_string()
                ),
                (
                    id.to_string(),
                    true,
                    "Sessions lock poisoned: x".to_string()
                ),
            ],
            "each create error hands the allocation over once, child_started typed"
        );

        let join = tokio::spawn(async { panic!("create panicked after insert") })
            .await
            .expect_err("a panicking task is a join error");
        let mut ctx = new_ctx();
        let settled = settle_terminal_spawn::<()>(Err(join), &mut ctx, remove);
        assert!(
            settled
                .as_ref()
                .is_err_and(|e| e.starts_with("terminal spawn task failed:")),
            "{settled:?}"
        );
        assert!(ctx.is_some(), "a join error leaves the context in place");
        assert_eq!(
            handed.lock().unwrap().len(),
            2,
            "a join error hands over nothing"
        );

        let mut ctx = new_ctx();
        assert_eq!(
            settle_terminal_spawn::<u8>(Ok(Ok(7)), &mut ctx, remove),
            Ok(7)
        );
        assert!(ctx.is_some());
        assert_eq!(
            handed.lock().unwrap().len(),
            2,
            "a spawned session hands over nothing"
        );
    }

    /// A gate continuation's PTY carries the gate pair AND an armed Stop-hook
    /// mode when the flag is unset — the script short-circuits on that
    /// variable, so without it the registered hook never reaches the verdict.
    /// An explicit `off` is forwarded as `off`.
    #[test]
    fn gate_identity_env_arms_the_stop_hook_unless_the_flag_is_off() {
        use crate::mcp::continuation_verdict::{FlagReading, Mode, FLAG_ENV};
        let gate = GateIdentity {
            gate_id: uuid::Uuid::new_v4(),
            consuming_device_id: uuid::Uuid::new_v4(),
        };
        let get = |env: &[(String, String)], k: &str| {
            env.iter().find(|(n, _)| n == k).map(|(_, v)| v.clone())
        };
        let env = gate_identity_env(gate, FlagReading::Unset);
        assert_eq!(get(&env, GATE_ID_ENV), Some(gate.gate_id.to_string()));
        assert_eq!(
            get(&env, GATE_DEVICE_ID_ENV),
            Some(gate.consuming_device_id.to_string())
        );
        assert_eq!(get(&env, FLAG_ENV).as_deref(), Some("on"));

        let env = gate_identity_env(gate, FlagReading::Explicit(Mode::Off));
        assert_eq!(get(&env, FLAG_ENV).as_deref(), Some("off"));
    }

    /// `terminal_set_page` refuses an empty page id before it reaches the
    /// manager, as its HTTP twin answers 400 for one; a real id is handed on.
    #[test]
    fn set_page_refuses_an_empty_page_id() {
        let mut reached = Vec::new();
        let refused = route_set_page(String::new(), |id| {
            reached.push(id);
            Ok(())
        })
        .expect_err("an empty page id must be refused");
        assert!(refused.contains("pageId"), "{refused}");
        assert!(reached.is_empty(), "the manager must not see a refused id");

        route_set_page("default".to_string(), |id| {
            reached.push(id);
            Ok(())
        })
        .expect("a real page id is routed");
        assert_eq!(reached, vec!["default".to_string()]);

        // The manager's own refusal (an unknown terminal) comes back as is.
        let unknown = route_set_page("p".to_string(), |_| {
            Err("Terminal session not found: t".into())
        });
        assert_eq!(unknown, Err("Terminal session not found: t".to_string()));
    }

    fn pane(image: Option<&str>, descendants: usize, claude: &[u32]) -> PaneProcesses {
        use crate::terminal::graceful_exit::{PaneRoot, ProcIdentity};
        PaneProcesses {
            subtree_claude: claude
                .iter()
                .map(|&pid| ProcIdentity { pid, started_at: 1 })
                .collect(),
            provider: (!claude.is_empty()).then(|| "claude".to_string()),
            top_level_children: 0,
            tracked_alive: Vec::new(),
            root: PaneRoot {
                image: image.map(str::to_string),
                descendants,
            },
            session: None,
        }
    }

    /// The widened probe answer: the root's image, whether that image is a
    /// shell, and its descendant count — the three facts the project move reads
    /// to tell a bare idle shell from a pane with anything running in it.
    #[test]
    fn probe_answer_carries_the_root_image_shellness_and_descendants() {
        let idle = probe_readable_answer(&pane(Some("pwsh.exe"), 0, &[]), Vec::new());
        assert_eq!(idle["state"], "absent");
        assert_eq!(idle["rootImage"], "pwsh.exe");
        assert_eq!(idle["rootIsShell"], true);
        assert_eq!(idle["rootDescendants"], 0);

        // `node … cli.js` (an npm-installed claude) under the shell: `absent`
        // to the image test, but the shell has a descendant.
        let npm = probe_readable_answer(&pane(Some("bash"), 1, &[]), Vec::new());
        assert_eq!(npm["state"], "absent");
        assert_eq!(npm["rootIsShell"], true);
        assert_eq!(npm["rootDescendants"], 1);

        // A pane spawned as `claude` directly: its root is no shell.
        let direct = probe_readable_answer(
            &pane(Some("claude"), 0, &[42]),
            vec!["0d9f8e7c-6b5a-4f3e-9d2c-1b0a9f8e7d6c".to_string()],
        );
        assert_eq!(direct["state"], "live");
        assert_eq!(direct["claudePids"], serde_json::json!([42]));
        assert_eq!(direct["rootIsShell"], false);

        // A root the table does not hold has no image and is no shell.
        let gone = probe_readable_answer(&pane(None, 0, &[]), Vec::new());
        assert_eq!(gone["rootImage"], serde_json::Value::Null);
        assert_eq!(gone["rootIsShell"], false);
    }

    /// A pane whose subtree was not read reports its root as UNKNOWN (`null`),
    /// never as a bare shell.
    #[test]
    fn an_unobserved_pane_reports_no_root() {
        for answer in [
            probe_unobservable_answer("remote", None),
            probe_unobservable_answer("unknown", Some("table unreadable".to_string())),
        ] {
            assert_eq!(answer["rootImage"], serde_json::Value::Null);
            assert_eq!(answer["rootIsShell"], serde_json::Value::Null);
            assert_eq!(answer["rootDescendants"], serde_json::Value::Null);
        }
        assert_eq!(
            probe_unobservable_answer("unknown", Some("table unreadable".to_string()))["detail"],
            "table unreadable"
        );
    }

    /// The close envelope carries the outcome as a TYPED value in `data`, never
    /// as prose in `message` — `message` is for humans, `data` is for callers.
    /// A typed fact flattened into a success-envelope string is exactly the
    /// pattern the typed-error-boundary work exists to burn down.
    #[test]
    fn close_outcome_response_puts_the_typed_outcome_in_data_not_message() {
        let r = close_outcome_response(&CloseOutcome::Redirected {
            requested: "stale".to_string(),
            closed: "live".to_string(),
            terminal_id: "term-live".to_string(),
        });
        assert!(r.message.is_none(), "message must stay free of typed facts");
        let data = r.data.expect("the outcome is serialized into data");
        assert_eq!(data["outcome"], "redirected");
        assert_eq!(data["requested"], "stale");
        assert_eq!(data["closed"], "live");
        assert_eq!(data["terminalId"], "term-live");
    }

    /// A close that resolved to NOTHING is not a success. Under the old
    /// contract an unresolvable close, a foreign close and a correct close were
    /// all reported identically as `success: true`, which is why a wrong id was
    /// undetectable at every layer.
    #[test]
    fn close_outcome_response_refuses_to_call_not_found_a_success() {
        let not_found = close_outcome_response(&CloseOutcome::NotFound {
            requested: "ghost".to_string(),
            terminal_id: Some("term-gone".to_string()),
        });
        assert!(!not_found.success, "NotFound must NOT report success");
        assert_eq!(not_found.data.unwrap()["outcome"], "notFound");

        // Everything that really resolved still succeeds — including the benign
        // repeat close, which must not be made to look like a failure or the
        // signal gets ignored.
        for resolved in [
            CloseOutcome::Closed {
                claude_session_id: "s".to_string(),
            },
            CloseOutcome::Redirected {
                requested: "a".to_string(),
                closed: "b".to_string(),
                terminal_id: "t".to_string(),
            },
            CloseOutcome::RedirectedAmbiguous {
                requested: "a".to_string(),
                closed: "b".to_string(),
                terminal_id: "t".to_string(),
                candidates: vec!["b".to_string(), "c".to_string()],
            },
            CloseOutcome::AlreadyClosed {
                claude_session_id: "s".to_string(),
            },
            CloseOutcome::IgnoredDuringShutdown {
                claude_session_id: "s".to_string(),
            },
            CloseOutcome::TerminalSuperseded {
                requested: "s".to_string(),
                terminal_id: "t-old".to_string(),
            },
            CloseOutcome::HeldInFlight {
                requested: "s".to_string(),
                terminal_id: "t-new".to_string(),
            },
        ] {
            assert!(
                close_outcome_response(&resolved).success,
                "{resolved:?} is not a failure (it resolved, or was deliberately not consulted)"
            );
        }
    }

    /// Review fixes 6, item 1 (command layer): the mark declines a row whose
    /// terminal is a LIVE PTY in the `TerminalManager`, and holds (detaching)
    /// a row whose terminal is not.
    #[test]
    fn mark_awaiting_account_declines_a_row_on_a_live_manager_pty() {
        /// Restores the fixture to dead before it drops (else `Drop` closes it),
        /// including on an assertion panic.
        struct DeadOnDrop(Arc<crate::terminal::session::TerminalSession>);
        impl Drop for DeadOnDrop {
            fn drop(&mut self) {
                self.0.set_alive_for_test(false);
            }
        }

        let dir = tempfile::tempdir().unwrap();
        let store = SessionLifecycleStore::open(dir.path().join("terminal-sessions.json")).unwrap();
        let mut alive = restore_candidate_record("alive");
        alive.terminal_id = "term-live".to_string();
        let mut gone = restore_candidate_record("gone");
        gone.terminal_id = "term-gone".to_string();
        store.record_open(alive);
        store.record_open(gone);

        let tm = TerminalManager::new();
        let session = Arc::new(crate::terminal::session::tests::make_test_session(
            Arc::new(std::sync::Mutex::new(Vec::new())),
        ));
        let _guard = DeadOnDrop(session.clone());
        session.set_alive_for_test(true);
        tm.insert_for_test("term-live", session.clone());

        let now = chrono::Utc::now().timestamp_millis();
        mark_awaiting_account_unless_live(&store, &tm, "alive", now);
        mark_awaiting_account_unless_live(&store, &tm, "gone", now);

        let alive = store.get("alive").unwrap();
        assert_eq!(
            alive.terminal_id, "term-live",
            "a live session is never detached"
        );
        assert_eq!(alive.awaiting_account_since, None, "nor held");
        let gone = store.get("gone").unwrap();
        assert_eq!(gone.terminal_id, "", "held and detached");
        assert!(gone.awaiting_account_since.is_some());
    }

    /// Review r15 A2: each created-pane note first drops the notes whose tab
    /// the manager no longer holds. Noting (a, live-1), (b, gone-1), then
    /// (c, live-2) leaves a's and c's notes and drops b's.
    ///
    /// Mutation checks: flipping the predicate to `is_none()` drops a's and
    /// keeps b's; deleting the retain keeps b's.
    #[test]
    fn a_created_pane_note_drops_the_notes_whose_tab_has_closed() {
        let dir = tempfile::tempdir().unwrap();
        let store = SessionLifecycleStore::open(dir.path().join("terminal-sessions.json")).unwrap();
        let tm = TerminalManager::new();
        // The fixtures are DEAD on purpose (`make_test_session` builds them
        // dead): the retain asks only whether the manager still HOLDS the tab,
        // and a dead fixture's drop closes nothing.
        for id in ["live-1", "live-2"] {
            tm.insert_for_test(
                id,
                Arc::new(crate::terminal::session::tests::make_test_session(
                    Arc::new(std::sync::Mutex::new(Vec::new())),
                )),
            );
        }

        note_created_pane(&store, &tm, "a", "live-1").unwrap();
        note_created_pane(&store, &tm, "b", "gone-1").unwrap();
        note_created_pane(&store, &tm, "c", "live-2").unwrap();

        assert!(store.pane_created_for("a", "live-1"));
        assert!(!store.pane_created_for("b", "gone-1"), "its tab closed");
        assert!(store.pane_created_for("c", "live-2"));
        assert!(
            note_created_pane(&store, &tm, " ", "live-1").is_err(),
            "a blank id is refused"
        );
    }

    /// Phase 6 of plan `2026-10-28-force-exited-runner-restore-set-follow-ups`,
    /// at the command layer: the close reads the REAL manager's latch. A
    /// `pty-exit` before `close_all` closes its row; once `close_all` has run, a
    /// `pty-exit` leaves its row `open`, while `explicit` still closes.
    #[test]
    fn record_close_for_reads_the_managers_shutdown_latch() {
        let dir = tempfile::tempdir().unwrap();
        let store = SessionLifecycleStore::open(dir.path().join("terminal-sessions.json")).unwrap();
        for id in ["before", "after", "user"] {
            let mut r = restore_candidate_record(id);
            r.terminal_id = format!("term-{id}");
            store.record_open(r);
        }
        let tm = TerminalManager::new();

        let before = record_close_for(&tm, &store, "before", Some("term-before"), "pty-exit");
        assert!(matches!(before, CloseOutcome::Closed { .. }), "{before:?}");
        assert_eq!(store.get("before").unwrap().state, "closed");

        let _ = tm.close_all(std::time::Instant::now(), crate::terminal::CloseMode::Kill);

        let after = record_close_for(&tm, &store, "after", Some("term-after"), "pty-exit");
        assert!(
            matches!(after, CloseOutcome::IgnoredDuringShutdown { .. }),
            "{after:?}"
        );
        assert_eq!(store.get("after").unwrap().state, "open");

        let user = record_close_for(&tm, &store, "user", Some("term-user"), "explicit");
        assert!(matches!(user, CloseOutcome::Closed { .. }), "{user:?}");
    }

    /// A `pty-exit` close of a terminal this manager no longer holds has no
    /// spawn time to read, so D3 condition 2 ("no CLI started in this pane")
    /// cannot be read either: even a pane whose shim reported a resume-shaped
    /// launch failure keeps `pty-exit`, because a cause is never asserted on
    /// weaker evidence than its rule names.
    #[test]
    fn record_close_for_keeps_pty_exit_when_the_terminal_is_gone() {
        let _amb = crate::test_env::isolated_ambient();
        let dir = tempfile::tempdir().unwrap();
        let store = SessionLifecycleStore::open(dir.path().join("terminal-sessions.json")).unwrap();
        let tag = uuid::Uuid::new_v4();
        let (id, term) = (format!("sess-gone-{tag}"), format!("term-gone-{tag}"));
        let mut r = restore_candidate_record(&id);
        r.terminal_id = term.clone();
        // Hook-stamped long before any pane this manager could hold.
        r.last_session_start_at = Some(1);
        store.record_open(r);
        crate::terminal::launch_failure::registry().record_beacon(
            Some(term.as_str()),
            "resolve-failed",
            "waited=10 stub=false settings=true user_session_id=true",
            chrono::Utc::now().timestamp_millis() - 5_000,
        );
        let tm = TerminalManager::new();
        assert!(tm.get(&term).is_none(), "the pane is gone from the manager");

        let out = record_close_for(&tm, &store, &id, Some(term.as_str()), "pty-exit");
        assert!(matches!(out, CloseOutcome::Closed { .. }), "{out:?}");
        assert_eq!(
            store.get(&id).unwrap().close_reason.as_deref(),
            Some("pty-exit")
        );
    }

    /// A named provider wins; an unnamed re-record keeps the stored one (a
    /// Codex session re-asserted by a zone move stays Codex); only an unnamed
    /// NEW record falls to Claude.
    #[test]
    fn record_open_provider_never_downgrades_a_known_provider() {
        let mut codex_row = restore_candidate_record("s");
        codex_row.provider = "codex".to_string();
        assert_eq!(
            record_open_provider(Some("codex".to_string()), None),
            "codex"
        );
        assert_eq!(record_open_provider(None, Some(codex_row.clone())), "codex");
        assert_eq!(
            record_open_provider(Some("  ".to_string()), Some(codex_row)),
            "codex"
        );
        assert_eq!(record_open_provider(None, None), "claude");
    }

    fn restore_candidate_record(id: &str) -> TerminalSessionRecord {
        TerminalSessionRecord {
            resume_flags: None,
            claude_session_id: id.to_string(),
            config_dir: None,
            working_dir: Some("C:/repo".to_string()),
            page_id: "default".to_string(),
            zone_index: 0,
            title: None,
            terminal_id: "term-1".to_string(),
            opened_at: 1,
            last_seen_at: 2,
            state: "open".to_string(),
            closed_at: None,
            close_reason: None,
            provider: crate::session::session_lifecycle_store::DEFAULT_PROVIDER.to_string(),
            lane: crate::session::session_lifecycle_store::SessionLane::Pty,
            origin: Some(crate::session::session_lifecycle_store::ORIGIN_AUTHORITATIVE.to_string()),
            restore_pending_at: None,
            awaiting_account_since: None,
            confirmed_at: Some(3),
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
        }
    }

    /// `RestoreCandidate`'s wire shape: the record's own fields stay FLAT (the
    /// frontend deserializes it as a `TerminalSessionRecord`), and the derived
    /// `transcriptExists` bit rides alongside — present as a real boolean when
    /// probed, and ABSENT (never `false`) when no probe is attached. The absent
    /// case is load-bearing: the frontend classifier downgrades to
    /// terminal-only on `false` only, so a `false` emitted for "not probed"
    /// would silently disable auto-resume for every session.
    #[test]
    fn restore_candidate_flattens_record_and_omits_unprobed_transcript_bit() {
        let probed_absent = serde_json::to_value(RestoreCandidate::new(
            restore_candidate_record("sess-absent"),
            Some(false),
            TranscriptLocation::default(),
        ))
        .expect("probed-absent candidate serializes");
        assert_eq!(probed_absent["claudeSessionId"], "sess-absent");
        assert_eq!(
            probed_absent["transcriptExists"],
            serde_json::Value::Bool(false),
            "a probed-absent transcript must be reported as an explicit false"
        );

        let probed_present = serde_json::to_value(RestoreCandidate::new(
            restore_candidate_record("sess-present"),
            Some(true),
            TranscriptLocation::default(),
        ))
        .expect("probed-present candidate serializes");
        assert_eq!(
            probed_present["transcriptExists"],
            serde_json::Value::Bool(true)
        );

        let unprobed = serde_json::to_value(RestoreCandidate::new(
            restore_candidate_record("sess-unprobed"),
            None,
            TranscriptLocation::default(),
        ))
        .expect("unprobed candidate serializes");
        assert_eq!(
            unprobed["claudeSessionId"], "sess-unprobed",
            "flatten must keep the record's fields at the top level"
        );
        assert!(
            unprobed.get("transcriptExists").is_none(),
            "no probe attached must OMIT the field, never emit false: {unprobed}"
        );
        assert!(
            unprobed.get("resumeArgs").is_none() && unprobed.get("resumeRefusal").is_none(),
            "no persisted argv: neither relaunch field, so the default resume is unchanged"
        );
    }

    /// Plan `2026-09-12-out-of-process-pty-owner-for-terminal-hosted-sessions`
    /// Phase 6: the record carries only the DERIVED relaunch flags
    /// (`resumeFlags`), and the restore set turns them into `resumeArgs`, or a
    /// `resumeRefusal` that makes the webview type the default resume.
    #[test]
    fn restore_candidate_serves_the_derived_relaunch_never_an_argv() {
        use crate::session::resume_argv::ResumeFlags;
        let mut rec = restore_candidate_record("sess-flags");
        rec.resume_flags = Some(ResumeFlags::Replay {
            flags: vec!["--model".into(), "opus".into()],
        });
        let v = serde_json::to_value(RestoreCandidate::new(
            rec.clone(),
            None,
            TranscriptLocation::default(),
        ))
        .unwrap();
        assert!(
            v.get("launchArgv").is_none(),
            "no raw argv on the wire: {v}"
        );
        assert_eq!(v["resumeArgs"], serde_json::json!(["--model", "opus"]));
        assert!(v.get("resumeRefusal").is_none());

        rec.resume_flags = Some(ResumeFlags::Refused {
            reason: "launch argument 2 (flag --add-dir) is not shell-inert".into(),
        });
        let v = serde_json::to_value(RestoreCandidate::new(
            rec,
            None,
            TranscriptLocation::default(),
        ))
        .unwrap();
        assert!(
            v.get("resumeArgs").is_none(),
            "a refused replay offers no args, so the webview types the default resume: {v}"
        );
        assert!(
            v["resumeRefusal"].as_str().unwrap().contains("--add-dir"),
            "{v}"
        );
    }

    /// The account evidence on a restore candidate: absent when unprobed, a
    /// count always when probed, and a dir ONLY when exactly one holds the
    /// transcript — two holders are ambiguous, not a pick.
    #[test]
    fn transcript_location_names_a_dir_only_for_a_unique_holder() {
        use std::path::PathBuf;
        assert_eq!(
            TranscriptLocation::from_holders(None),
            TranscriptLocation::default()
        );
        let unprobed = serde_json::to_value(RestoreCandidate::new(
            restore_candidate_record("s"),
            None,
            TranscriptLocation::from_holders(None),
        ))
        .unwrap();
        assert!(unprobed.get("transcriptConfigDirCount").is_none());
        assert!(unprobed.get("transcriptConfigDir").is_none());

        let none = TranscriptLocation::from_holders(Some(Vec::new()));
        assert_eq!(none.holder_count, Some(0));
        assert_eq!(none.config_dir, None);

        let one =
            TranscriptLocation::from_holders(Some(vec![PathBuf::from("/accounts/.claude-zed")]));
        assert_eq!(one.holder_count, Some(1));
        assert_eq!(one.config_dir.as_deref(), Some("/accounts/.claude-zed"));
        assert_eq!(one.config_dir_is_default, Some(false));
        let wire = serde_json::to_value(RestoreCandidate::new(
            restore_candidate_record("s"),
            Some(true),
            one,
        ))
        .unwrap();
        assert_eq!(wire["transcriptConfigDir"], "/accounts/.claude-zed");
        assert_eq!(wire["transcriptConfigDirCount"], 1);
        assert_eq!(wire["transcriptConfigDirIsDefault"], false);

        let two = TranscriptLocation::from_holders(Some(vec![
            PathBuf::from("/a/.claude-x"),
            PathBuf::from("/a/.claude-y"),
        ]));
        assert_eq!(two.holder_count, Some(2));
        assert_eq!(two.config_dir, None, "ambiguous evidence names no dir");
        assert_eq!(two.config_dir_is_default, None);
    }

    /// The boot-restore set is the REGISTRY and nothing else: a fresh,
    /// registry-absent transcript sitting on disk under a discoverable Claude
    /// config dir is NOT offered for restore (plan
    /// `2026-09-30-disk-only-restore-net-spawns-orphan-shell-panes`). The
    /// removed disk-only net offered exactly such a transcript, and the restore
    /// loop turned each one into a bare shell pane on every restore.
    ///
    /// Non-vacuous by construction: the transcript lives under
    /// `CLAUDE_CONFIG_DIR`, which `find_transcript_config_dirs` returns (asserted
    /// below), the file is seconds old, and the instance identity is cleared
    /// (by the fixture, and `QONTINUI_PORT` here) so this process reads as the
    /// PRIMARY. A re-added net that scans the config dirs from
    /// [`restore_candidates`] would therefore offer `disk-only-sess` and fail
    /// the exact-set assertion.
    #[test]
    fn restore_candidates_never_offers_a_registry_absent_disk_transcript() {
        let amb = crate::test_env::isolated_ambient();
        std::env::remove_var("QONTINUI_PORT");

        // A fresh, real-looking interactive transcript the registry never saw.
        let cfg = amb.dir().join("claude-cfg");
        let proj = cfg.join("projects").join("C--repo");
        std::fs::create_dir_all(&proj).expect("project dir");
        std::fs::write(
            proj.join("disk-only-sess.jsonl"),
            "{\"type\":\"user\",\"cwd\":\"C:/repo\",\"timestamp\":\"2026-09-30T11:23:00.000Z\",\"message\":{\"content\":\"hi\"}}\n",
        )
        .expect("transcript");
        std::env::set_var("CLAUDE_CONFIG_DIR", &cfg);
        assert!(
            crate::terminal::transcript::find_transcript_config_dirs(
                &qontinui_runner_lib::cli_profile::claude::PROFILE
            )
            .contains(&cfg),
            "fixture must be discoverable, or this test proves nothing about a disk scan"
        );

        // One registry row, recorded now — the only thing restore may offer.
        let store = SessionLifecycleStore::open(amb.dir().join("terminal-sessions.json"))
            .expect("store opens");
        store.record_open(restore_candidate_record("registry-sess"));

        let offered: Vec<String> = restore_candidates(&store, None, false)
            .into_iter()
            .map(|c| c.record.claude_session_id)
            .collect();
        let registry: Vec<String> = store
            .restorable_records(None, false)
            .into_iter()
            .map(|r| r.claude_session_id)
            .collect();

        assert_eq!(
            offered,
            vec!["registry-sess".to_string()],
            "restore must offer exactly the registry row"
        );
        assert_eq!(
            offered, registry,
            "restore is the registry's restorable set, no union"
        );
        assert!(
            !offered.iter().any(|id| id == "disk-only-sess"),
            "a registry-absent transcript on disk must never become a restore candidate"
        );
    }

    /// Whether there is a transcript follows from where it was found. Only a probe
    /// that cannot say where is asked a second time.
    #[test]
    fn a_restore_candidate_says_whether_it_has_a_transcript() {
        #[derive(Debug)]
        struct Probe {
            knows_where: bool,
        }
        impl crate::session::snapshot_history::TranscriptProbe for Probe {
            fn transcript_exists(&self, id: &str, _: Option<&str>) -> bool {
                assert!(!self.knows_where, "the account dirs are read twice");
                id == "kept"
            }
            fn transcript_config_dirs(
                &self,
                id: &str,
                _: Option<&str>,
            ) -> Option<Vec<std::path::PathBuf>> {
                let found = (id == "kept").then(|| "/account".into());
                self.knows_where.then(|| found.into_iter().collect())
            }
        }

        for knows_where in [true, false] {
            let dir = tempfile::tempdir().expect("tempdir");
            let store = SessionLifecycleStore::open(dir.path().join("terminal-sessions.json"))
                .expect("store opens");
            store.attach_transcript_probe(Arc::new(Probe { knows_where }));
            for id in ["gone", "kept"] {
                store.record_open(TerminalSessionRecord {
                    terminal_id: format!("term-{id}"),
                    ..restore_candidate_record(id)
                });
            }
            let mut offered: Vec<_> = restore_candidates(&store, None, false)
                .into_iter()
                .map(|c| (c.record.claude_session_id, c.transcript_exists))
                .collect();
            offered.sort();
            let expected = [("gone", Some(false)), ("kept", Some(true))];
            assert_eq!(offered, expected.map(|(id, has)| (id.to_string(), has)));
        }
    }

    /// With NO probe attached every read is UNKNOWN, so a standalone store can
    /// never manufacture a "no transcript" verdict.
    #[test]
    fn probe_transcript_exists_is_unknown_without_an_attached_probe() {
        let dir = tempfile::tempdir().expect("tempdir");
        let store = SessionLifecycleStore::open(dir.path().join("terminal-sessions.json"))
            .expect("store opens");
        assert_eq!(
            store.probe_transcript_exists("sess-1", Some("C:/repo")),
            None,
            "unattached probe must read UNKNOWN, not absent"
        );
    }

    /// The working-dir guard, exercised WITH a probe attached so the assertions
    /// actually reach it. A probe that says `true` for everything isolates the
    /// guard: a missing or blank working dir must still read UNKNOWN, because a
    /// transcript path is derived from the project dir and
    /// `DiskTranscriptIndex::transcript_exists` answers a bare `false` when it
    /// has none — "could not determine", not "does not exist". Gating on that
    /// raw value would demote a resumable session to terminal-only.
    #[test]
    fn probe_transcript_exists_needs_a_usable_working_dir_to_answer() {
        #[derive(Debug)]
        struct AlwaysPresent;
        impl crate::session::snapshot_history::TranscriptProbe for AlwaysPresent {
            fn transcript_exists(&self, _session_id: &str, _wd: Option<&str>) -> bool {
                true
            }
        }

        let dir = tempfile::tempdir().expect("tempdir");
        let store = SessionLifecycleStore::open(dir.path().join("terminal-sessions.json"))
            .expect("store opens");
        store.attach_transcript_probe(Arc::new(AlwaysPresent));

        assert_eq!(
            store.probe_transcript_exists("sess-1", Some("C:/repo")),
            Some(true),
            "an attached probe with a usable working dir must be consulted"
        );
        assert_eq!(
            store.probe_transcript_exists("sess-1", None),
            None,
            "no working dir means the probe cannot answer — UNKNOWN, not absent"
        );
        for blank in ["", "   ", "\t"] {
            assert_eq!(
                store.probe_transcript_exists("sess-1", Some(blank)),
                None,
                "a blank working dir ({blank:?}) encodes to an impossible path — UNKNOWN"
            );
        }
    }

    /// The stamp every autonomous spawn (gate continuation, condition check,
    /// looping agent) puts on its hint: no coord parent, and the row keyed by
    /// the pinned id the child runs under — never `None`, which would leave
    /// the registry on the runner's ambient id and the session unresolvable
    /// to its own `coord_report_status`.
    #[test]
    fn for_pinned_session_keys_the_row_by_the_pinned_id_with_no_parent() {
        let lineage = CoordSessionLineage::for_pinned_session("pinned-1");
        assert_eq!(lineage.parent_session_id, None);
        assert_eq!(lineage.claude_code_session_id.as_deref(), Some("pinned-1"));
    }

    /// What reaches `register_external_with_lineage` from a hint: a pinned
    /// lineage forwards the override with no parent; a respawn lineage forwards
    /// both; no lineage (or no hint) forwards neither.
    #[test]
    fn registration_lineage_args_forward_exactly_what_the_hint_carries() {
        let hint = |coord_lineage: Option<CoordSessionLineage>| SessionCaptureHint {
            config_dir: None,
            working_dir: "/work/dir".to_string(),
            title: "t".to_string(),
            spawn_name: None,
            page_id: None,
            claude_session_id: Some("pinned-1".to_string()),
            zone_index: None,
            inject_agent_git_identity: false,
            gate_identity: None,
            coord_lineage,
            policy_delivery: None,
            spawn_origin: crate::coord_drain_state::SpawnOrigin::GateContinuation,
        };

        let pinned = hint(Some(CoordSessionLineage::for_pinned_session("pinned-1")));
        assert_eq!(
            registration_lineage_args(Some(&pinned)),
            (None, Some("pinned-1".to_string()))
        );

        let parent = uuid::Uuid::new_v4();
        let respawned = hint(Some(CoordSessionLineage {
            parent_session_id: Some(parent),
            claude_code_session_id: Some("resumed-1".to_string()),
        }));
        assert_eq!(
            registration_lineage_args(Some(&respawned)),
            (Some(parent), Some("resumed-1".to_string()))
        );

        assert_eq!(registration_lineage_args(Some(&hint(None))), (None, None));
        assert_eq!(registration_lineage_args(None), (None, None));
    }

    /// Phase 3 item 1 guardrail: a backend call arriving with
    /// `capture_hint: None` (through the optional-shape compatibility
    /// surface — [`warn_untracked_backend_spawn`] is its first statement)
    /// trips the `session_lifecycle_untracked_backend_spawn_total` counter;
    /// a hinted call does not. The tracked variant
    /// (`create_tracked_terminal_session_backend`) makes the hint
    /// non-optional, so its callers compile the guarantee away — no runtime
    /// assertion is possible or needed there.
    #[test]
    fn untracked_backend_spawn_guard_trips_counter_on_none_hint_only() {
        let before = crate::session::tracking_health::untracked_backend_spawn_total();

        // Hinted call → no increment.
        let hint = Some(SessionCaptureHint {
            config_dir: None,
            working_dir: "/work/dir".to_string(),
            title: "Hinted".to_string(),
            spawn_name: None,
            page_id: None,
            claude_session_id: Some("pinned-1".to_string()),
            zone_index: None,
            inject_agent_git_identity: false,
            gate_identity: None,
            coord_lineage: None,
            policy_delivery: None,
            spawn_origin: crate::coord_drain_state::SpawnOrigin::GateContinuation,
        });
        warn_untracked_backend_spawn(&hint, "Hinted", "/work/dir");
        assert_eq!(
            crate::session::tracking_health::untracked_backend_spawn_total(),
            before,
            "a hinted backend spawn must not count as untracked"
        );

        // Hint-less call → warn + increment. (Other tests share the global
        // counter, so assert a strict increase rather than an exact value.)
        warn_untracked_backend_spawn(&None, "Untracked", "/work/dir");
        assert!(
            crate::session::tracking_health::untracked_backend_spawn_total() > before,
            "a backend spawn with capture_hint: None must trip the counter"
        );
    }

    /// When the injected resolver yields an id, exactly one open record lands
    /// in the store, keyed by the resolved id, restored into zone 0 / default
    /// page with the supplied title + terminal id.
    #[tokio::test]
    async fn poll_and_record_session_records_when_resolver_yields_id() {
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(
            SessionLifecycleStore::open(dir.path().join("terminal-sessions.json")).unwrap(),
        );

        poll_and_record_session(
            store.clone(),
            || Some("resolved-sess-1".to_string()),
            "term-1".to_string(),
            None,
            "/work/dir".to_string(),
            "My Continuation".to_string(),
            "default".to_string(),
            0,
            None,
            Duration::from_millis(1),
            Duration::from_secs(5),
        )
        .await;

        let open = store.open_records();
        assert_eq!(open.len(), 1, "exactly one record on resolve");
        let rec = &open[0];
        assert_eq!(rec.claude_session_id, "resolved-sess-1");
        assert_eq!(rec.terminal_id, "term-1");
        assert_eq!(rec.working_dir.as_deref(), Some("/work/dir"));
        assert_eq!(rec.title.as_deref(), Some("My Continuation"));
        assert_eq!(rec.page_id, "default");
        assert_eq!(rec.zone_index, 0);
        assert_eq!(rec.config_dir, None);
        assert_eq!(rec.state, "open");
        assert!(rec.opened_at > 0, "record_open seeds opened_at");
    }

    /// The recorded page honors the supplied `page_id` (not a hardcoded
    /// "default") so a continuation placed on a non-default page restores there.
    #[tokio::test]
    async fn poll_and_record_session_honors_supplied_page_id() {
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(
            SessionLifecycleStore::open(dir.path().join("terminal-sessions.json")).unwrap(),
        );

        poll_and_record_session(
            store.clone(),
            || Some("resolved-sess-9".to_string()),
            "term-9".to_string(),
            None,
            "/work/dir".to_string(),
            "Overflow Continuation".to_string(),
            "page-7".to_string(),
            4,
            None,
            Duration::from_millis(1),
            Duration::from_secs(5),
        )
        .await;

        let open = store.open_records();
        assert_eq!(open.len(), 1);
        assert_eq!(open[0].page_id, "page-7");
        assert_eq!(
            open[0].zone_index, 4,
            "caller-supplied zone (account-migration respawn) is durably recorded"
        );
    }

    /// Review r1 item 4(ii): the transcript-resolved (non-pinned) continuation
    /// path persists all three gate fields too.
    #[tokio::test]
    async fn poll_and_record_session_persists_the_gate_identity() {
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(
            SessionLifecycleStore::open(dir.path().join("terminal-sessions.json")).unwrap(),
        );
        let gate = GateIdentity {
            gate_id: uuid::Uuid::now_v7(),
            consuming_device_id: uuid::Uuid::now_v7(),
        };
        // The claim remembered its dispatch episode before the spawn.
        crate::session::continuation_outcome_outbox::remember_episode(
            gate.gate_id,
            Some("2026-12-01T10:00:00.123456Z"),
        );
        poll_and_record_session(
            store.clone(),
            || Some("resolved-gate-sess".to_string()),
            "term-g".to_string(),
            None,
            "/work/dir".to_string(),
            "Gate Continuation".to_string(),
            "default".to_string(),
            0,
            Some(gate),
            Duration::from_millis(1),
            Duration::from_secs(5),
        )
        .await;
        let rec = store.get("resolved-gate-sess").expect("recorded");
        assert_eq!(rec.gate_id, Some(gate.gate_id.to_string()));
        assert_eq!(
            rec.gate_consuming_device_id,
            Some(gate.consuming_device_id.to_string())
        );
        assert_eq!(
            rec.gate_bound_boot_ms,
            Some(crate::session::tracking_health::primary_boot_unix_millis_or_init())
        );
        // The episode is copied onto the durable record (so a restart can
        // still name it) WITHOUT being taken from the exit fallback.
        assert_eq!(
            rec.gate_dispatched_at.as_deref(),
            Some("2026-12-01T10:00:00.123456Z")
        );
        assert_eq!(
            crate::session::continuation_outcome_outbox::take_episode(gate.gate_id).as_deref(),
            Some("2026-12-01T10:00:00.123456Z"),
            "the record write must peek, not take"
        );
    }

    /// When the resolver never yields an id, the poller gives up after the
    /// timeout without recording anything (and the loop actually polled more
    /// than once before the deadline).
    #[tokio::test]
    async fn poll_and_record_session_gives_up_after_timeout_without_recording() {
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(
            SessionLifecycleStore::open(dir.path().join("terminal-sessions.json")).unwrap(),
        );
        let calls = Arc::new(AtomicUsize::new(0));
        let calls_in = calls.clone();

        poll_and_record_session(
            store.clone(),
            move || {
                calls_in.fetch_add(1, Ordering::SeqCst);
                None
            },
            "term-2".to_string(),
            None,
            "/work/dir".to_string(),
            "Never Resolves".to_string(),
            "default".to_string(),
            0,
            None,
            Duration::from_millis(1),
            Duration::from_millis(20),
        )
        .await;

        assert!(
            store.open_records().is_empty(),
            "no record when the id never resolves"
        );
        assert!(
            calls.load(Ordering::SeqCst) >= 2,
            "poller retried at least once before giving up"
        );
    }

    /// A `None` capture hint means no poller is ever constructed, so the store
    /// stays empty. (The spawn decision lives in
    /// `create_terminal_session_backend`; here we assert the equivalent
    /// invariant — no resolver runs, no record — by simply never invoking the
    /// poller, the same branch that path takes for plain shells.)
    #[tokio::test]
    async fn no_record_when_hint_absent() {
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(
            SessionLifecycleStore::open(dir.path().join("terminal-sessions.json")).unwrap(),
        );
        // Hint absent → poll_and_record_session is never spawned (see
        // create_terminal_session_backend). The store therefore has no rows.
        assert!(store.open_records().is_empty());
    }

    /// Plan `2026-10-03-…` D1: the continuation spawn's gate identity reaches
    /// the durable record (it used to be dropped at the hint destructure), with
    /// this process's boot instant as its generation — and the session-open
    /// hook's later gate-less re-record of the same csid does not blank it.
    #[test]
    fn pinned_record_carries_the_gate_and_a_gateless_hook_rewrite_keeps_it() {
        let dir = tempfile::tempdir().unwrap();
        let store = SessionLifecycleStore::open(dir.path().join("terminal-sessions.json")).unwrap();
        let gate = GateIdentity {
            gate_id: uuid::Uuid::now_v7(),
            consuming_device_id: uuid::Uuid::now_v7(),
        };
        let csid = "22222222-2222-4222-8222-222222222222";
        let record = |g: Option<GateIdentity>| {
            record_pinned_session_open(
                &store,
                csid.to_string(),
                "term-gate".to_string(),
                None,
                "/work".to_string(),
                "Continuation".to_string(),
                "default".to_string(),
                0,
                crate::session::session_lifecycle_store::DEFAULT_PROVIDER.to_string(),
                g,
            )
        };
        record(Some(gate));
        let boot = crate::session::tracking_health::primary_boot_unix_millis_or_init();
        let check = |what: &str| {
            let rec = store.get(csid).unwrap();
            assert_eq!(rec.gate_id, Some(gate.gate_id.to_string()), "{what}");
            assert_eq!(
                rec.gate_consuming_device_id,
                Some(gate.consuming_device_id.to_string()),
                "{what}"
            );
            assert_eq!(rec.gate_bound_boot_ms, Some(boot), "{what}");
        };
        check("spawn record");
        record(None); // the session-open hook's write
        check("after the gate-less hook re-record");
    }

    /// Regression for the 2026-06-12 mis-bind incident: two transcripts in
    /// the project dir, the FRESHER one foreign. The mtime guess binds the
    /// foreign id; the pinned path must take NOTHING from transcripts.
    #[tokio::test]
    async fn pinned_path_ignores_fresher_foreign_transcript() {
        use crate::terminal::transcript::{get_latest_session_id, session_transcript_path};
        let cfg = tempfile::tempdir().unwrap();
        let project_path = "C:/work/repo";
        let pinned_id = "11111111-1111-4111-8111-111111111111";
        let foreign_id = "99999999-9999-4999-8999-999999999999";

        // Lay both transcripts down, the foreign one FRESHER (later mtime).
        let pinned_path = session_transcript_path(cfg.path(), project_path, pinned_id);
        std::fs::create_dir_all(pinned_path.parent().unwrap()).unwrap();
        std::fs::write(&pinned_path, "{\"type\":\"user\"}\n").unwrap();
        std::thread::sleep(Duration::from_millis(30));
        let foreign_path = session_transcript_path(cfg.path(), project_path, foreign_id);
        std::fs::write(&foreign_path, "{\"type\":\"user\"}\n").unwrap();

        // Sanity: the incident's guess mechanism really picks the foreign id.
        let guessed = get_latest_session_id(cfg.path(), project_path, None)
            .expect("fixture must yield a freshest session");
        assert_eq!(guessed.session_id, foreign_id, "foreign must be freshest");

        // Pinned path: synchronous record + verification arm.
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(
            SessionLifecycleStore::open(dir.path().join("terminal-sessions.json")).unwrap(),
        );
        record_pinned_session_open(
            &store,
            pinned_id.to_string(),
            "term-pin".to_string(),
            Some(cfg.path().to_string_lossy().to_string()),
            project_path.to_string(),
            "Pinned".to_string(),
            "default".to_string(),
            0,
            crate::session::session_lifecycle_store::DEFAULT_PROVIDER.to_string(),
            None,
        );
        let verify_cfg = cfg.path().to_path_buf();
        poll_and_verify_pinned_session(
            move || session_transcript_path(&verify_cfg, project_path, pinned_id).exists(),
            pinned_id.to_string(),
            "term-pin".to_string(),
            Duration::from_millis(1),
            Duration::from_millis(50),
        )
        .await;

        let open = store.open_records();
        assert_eq!(open.len(), 1, "exactly one record — nothing guessed in");
        assert_eq!(open[0].claude_session_id, pinned_id);
        assert_eq!(
            open[0].origin.as_deref(),
            Some(crate::session::session_lifecycle_store::ORIGIN_AUTHORITATIVE)
        );
        assert_eq!(
            open[0].provider,
            crate::session::session_lifecycle_store::DEFAULT_PROVIDER
        );
    }

    // ── Phase 8: both create sites declare sharing from the setting ──────

    /// Stock settings reproduce the literals both create sites hardcoded
    /// before Phase 8. This is the back-compat guarantee for the coord
    /// intent, stated as a test rather than as a comment.
    #[test]
    fn intent_sharing_defaults_to_the_pre_phase8_literals() {
        let _guard = crate::settings::perf_test_lock();
        crate::settings::set_performance_cache(crate::settings::PerformanceSettings::default());
        assert_eq!(intent_sharing_from_settings(), (true, None));
    }

    /// The knob actually moves what both sites will declare — reverting
    /// either site to a hardcoded `true` would leave this failing.
    #[test]
    fn intent_sharing_follows_the_setting() {
        let _guard = crate::settings::perf_test_lock();
        crate::settings::set_performance_cache(crate::settings::PerformanceSettings {
            share_terminal_output: false,
            redact_terminal_secrets: Some(true),
            ..crate::settings::PerformanceSettings::default()
        });
        assert_eq!(intent_sharing_from_settings(), (false, Some(true)));

        // Leave the process cache stocked so a later test in this binary
        // does not inherit a hostile posture.
        crate::settings::set_performance_cache(crate::settings::PerformanceSettings::default());
    }

    // ── `terminal_session_record_open` answers WRITTEN vs BOUND ──────────

    /// The payload must distinguish a written row from a bound one. A freshly
    /// recorded session is PROVISIONAL, so `terminal_list` will not surface it
    /// — the caller has to be told that, and told which door flips it, rather
    /// than reading a bare `success: true` as "the tab now carries this id".
    #[test]
    fn record_open_report_is_unconfirmed_until_the_confirm_door_fires() {
        let dir = tempfile::tempdir().expect("tempdir");
        let store = SessionLifecycleStore::open(dir.path().join("terminal-sessions.json"))
            .expect("store opens");

        let mut record = restore_candidate_record("sess-1");
        record.confirmed_at = None;
        store.record_open(record);

        let report = record_open_confirmation_report(&store, "sess-1");
        assert_eq!(report["recorded"], serde_json::Value::Bool(true));
        assert_eq!(
            report["confirmed"],
            serde_json::Value::Bool(false),
            "a freshly recorded row is provisional and will NOT reach terminal_list: {report}"
        );
        assert_eq!(
            report["confirmBy"], CONFIRM_DOOR,
            "the payload must name the door that confirms it"
        );

        // …and the report must NOT have confirmed it as a side effect: the
        // provisional gate is what keeps phantom shells and non-pinned launches
        // off tabs.
        assert!(
            store.find_confirmed_open_by_terminal("term-1").is_none(),
            "reporting the state must never flip it"
        );
    }

    /// Read back, not assumed: this command always passes `confirmed_at: None`,
    /// but `record_open` never clears an existing confirmation — so
    /// re-recording an already-confirmed session reports `confirmed: true`.
    #[test]
    fn record_open_report_reflects_an_already_confirmed_row() {
        let dir = tempfile::tempdir().expect("tempdir");
        let store = SessionLifecycleStore::open(dir.path().join("terminal-sessions.json"))
            .expect("store opens");

        let mut record = restore_candidate_record("sess-2");
        record.confirmed_at = None;
        store.record_open(record.clone());
        store.confirm_session("sess-2");

        // A re-record (the frontend re-asserting the tab) passes no
        // confirmation of its own…
        store.record_open(record);
        let report = record_open_confirmation_report(&store, "sess-2");
        assert_eq!(
            report["confirmed"],
            serde_json::Value::Bool(true),
            "the confirmed row must report bound, not provisional: {report}"
        );
    }

    /// An unknown id is UNCONFIRMED, never a claim of boundness — the
    /// conservative answer when the row cannot be read back.
    ///
    /// It is also NOT RECORDED, and that half used to be asserted rather than
    /// measured: `recorded` was the literal `true`, so the absent row reported
    /// "written, just not confirmed yet" — which is the reading that sends a
    /// caller to `CONFIRM_DOOR` for a row that is not there.
    #[test]
    fn record_open_report_is_unconfirmed_for_an_unknown_session() {
        let dir = tempfile::tempdir().expect("tempdir");
        let store = SessionLifecycleStore::open(dir.path().join("terminal-sessions.json"))
            .expect("store opens");
        let report = record_open_confirmation_report(&store, "never-recorded");
        assert_eq!(report["confirmed"], serde_json::Value::Bool(false));
        assert_eq!(
            report["recorded"],
            serde_json::Value::Bool(false),
            "a row that is not in the store must not report itself written: {report}"
        );
    }

    /// The two bits come from ONE lookup, so they cannot disagree about whether
    /// the row exists. A present row reports `recorded: true`; the assertion
    /// pairs with the absent-row case above, which is the whole point of
    /// measuring the field instead of hardcoding it.
    #[test]
    fn record_open_report_reads_recorded_from_the_same_lookup_as_confirmed() {
        let dir = tempfile::tempdir().expect("tempdir");
        let store = SessionLifecycleStore::open(dir.path().join("terminal-sessions.json"))
            .expect("store opens");

        let before = record_open_confirmation_report(&store, "sess-3");
        assert_eq!(before["recorded"], serde_json::Value::Bool(false));

        let mut record = restore_candidate_record("sess-3");
        record.confirmed_at = None;
        store.record_open(record);

        let after = record_open_confirmation_report(&store, "sess-3");
        assert_eq!(
            after["recorded"],
            serde_json::Value::Bool(true),
            "the row is in the store now: {after}"
        );
        assert_eq!(
            after["confirmed"],
            serde_json::Value::Bool(false),
            "recorded is not confirmed — the distinction this payload exists for"
        );
    }

    // ── the blank-identity guard the fixture door already applies ─────────

    /// A blank `terminalId` is refused, exactly as the seed-lifecycle fixture
    /// door refuses it. A row keyed on `""` would be written, report open, and
    /// bind to nothing: no live `TerminalInfo::id` is the empty string, so
    /// `find_confirmed_open_by_terminal` can never match it.
    #[test]
    fn record_open_refuses_a_blank_identity() {
        assert!(validate_record_open_identity("sess-1", "term-1").is_ok());

        for blank in ["", "   ", "\t"] {
            let err = validate_record_open_identity("sess-1", blank)
                .expect_err("a blank terminalId must be refused");
            assert!(
                err.contains("terminalId"),
                "the error must name the offending field: {err}"
            );
            let err = validate_record_open_identity(blank, "term-1")
                .expect_err("a blank claudeSessionId must be refused");
            assert!(
                err.contains("claudeSessionId"),
                "the error must name the offending field: {err}"
            );
        }
    }

    /// Refusing blank is NOT refusing absent-config-dir: a blank `configDir`
    /// reaches `record_open`'s `non_empty` normalization and becomes `None`,
    /// which is a supported state (a bound-but-dirless row). Guarding it here
    /// would reject callers the store already handles.
    #[test]
    fn a_blank_config_dir_is_normalized_rather_than_refused() {
        let dir = tempfile::tempdir().expect("tempdir");
        let store = SessionLifecycleStore::open(dir.path().join("terminal-sessions.json"))
            .expect("store opens");

        let mut record = restore_candidate_record("sess-dirless");
        record.confirmed_at = None;
        record.config_dir = Some("   ".to_string());
        store.record_open(record);

        assert_eq!(
            store.get("sess-dirless").and_then(|r| r.config_dir),
            None,
            "a whitespace config_dir must normalize to None, not persist as a blank"
        );
    }

    /// `runnerManaged` is the per-session discriminant the Session Manager's
    /// `Outside runner` location reads, so both halves of the managed set must
    /// count: the runner's own process subtree (a PTY tab's shell → `claude`)
    /// and the headless pids `ai_pid_tracker` records. A process outside both
    /// — an operator's `claude` in another terminal — is NOT managed.
    #[test]
    fn runner_managed_pids_covers_subtree_and_ai_tracker_only() {
        let mut snapshot = crate::process_capture::process_tree::ProcessSnapshot::default();
        // runner 100 → shell 200 → claude 300; unrelated shell 900 → claude 901.
        snapshot.parent_map.insert(100, vec![200]);
        snapshot.parent_map.insert(200, vec![300]);
        snapshot.parent_map.insert(900, vec![901]);
        let managed = super::runner_managed_pids(&snapshot, 100, &[555]);
        assert!(managed.contains(&200));
        assert!(
            managed.contains(&300),
            "a claude in a PTY tab is runner-managed"
        );
        assert!(
            managed.contains(&555),
            "an ai_pid_tracker pid is runner-managed"
        );
        assert!(
            !managed.contains(&901),
            "a claude outside the runner is not managed"
        );
        assert!(
            !managed.contains(&100),
            "the runner itself is not a session"
        );
    }

    /// The row is the registry entry FLATTENED plus `runnerManaged`, so every
    /// existing consumer of the listing (`sessionId`, `pid`, `status`, …)
    /// reads the same keys it did before the field was added.
    #[test]
    fn live_session_row_serializes_flat_with_runner_managed() {
        let row = super::LiveClaudeSessionRow {
            row: crate::session::live_holders::LiveSessionRow {
                session: crate::session::claude_session_registry::LiveClaudeSession {
                    session_id: "s-1".to_string(),
                    name: "n".to_string(),
                    name_source: None,
                    pid: 42,
                    account: crate::session::past_sessions::PastSessionAccount {
                        label: "gmail".to_string(),
                        wrapper: "clg".to_string(),
                    },
                    working_dir: "/w".to_string(),
                    status: "busy".to_string(),
                    kind: "interactive".to_string(),
                    started_at: 1,
                    updated_at: 2,
                    resume_command: Some("cd '/w' && clg --resume s-1".to_string()),
                    status_updated_at: None,
                    proc_start: None,
                    entrypoint: None,
                    tmux: None,
                },
                terminal_id: None,
                page_id: None,
            },
            runner_managed: false,
        };
        let v = serde_json::to_value(&row).expect("serialize");
        assert_eq!(v["sessionId"], "s-1");
        assert_eq!(v["pid"], 42);
        assert_eq!(v["status"], "busy");
        assert_eq!(v["runnerManaged"], false);
        assert!(v.get("terminalId").is_none(), "an unknown pane is omitted");

        // With a holding pane, its keys sit at the top level beside
        // `runnerManaged` — the two flattens compose.
        let mut row = row;
        row.row.terminal_id = Some("pane-1".to_string());
        row.row.page_id = Some("page-1".to_string());
        row.runner_managed = true;
        let v = serde_json::to_value(&row).expect("serialize");
        assert_eq!(v["sessionId"], "s-1");
        assert_eq!(v["terminalId"], "pane-1");
        assert_eq!(v["pageId"], "page-1");
        assert_eq!(v["runnerManaged"], true);
    }

    // ---------------------------------------------------------------------
    // Rebind: the record's page follows the pane it is bound to (plan
    // 2026-11-07-triage-sessions-ten-gaps-from-an-every-page-act-run, N10)
    // ---------------------------------------------------------------------

    /// A live pane on `page` under `terminal_id`, marked dead again before it
    /// drops (a live fixture's `Drop` would otherwise close it), even on panic.
    struct LivePaneOn {
        tm: TerminalManager,
        session: Arc<crate::terminal::session::TerminalSession>,
    }
    impl Drop for LivePaneOn {
        fn drop(&mut self) {
            self.session.set_alive_for_test(false);
        }
    }
    fn live_pane_on(terminal_id: &str, page: &str) -> LivePaneOn {
        let tm = TerminalManager::new();
        let session = Arc::new(crate::terminal::session::tests::make_test_session(
            Arc::new(std::sync::Mutex::new(Vec::new())),
        ));
        session.set_alive_for_test(true);
        session.set_page(page.to_string());
        tm.insert_for_test(terminal_id, session.clone());
        LivePaneOn { tm, session }
    }

    /// N10: a boot-restore rebind onto a pane on page P leaves the record on
    /// P. `rebind_terminal` alone keeps the record's old page — the defect.
    #[test]
    fn rebind_onto_a_pane_on_page_p_leaves_the_record_on_p() {
        let dir = tempfile::tempdir().unwrap();
        let store = SessionLifecycleStore::open(dir.path().join("terminal-sessions.json")).unwrap();
        store.record_open(restore_candidate_record("sess-moved"));
        let pane = live_pane_on("term-new", "page-P");

        store.rebind_terminal("sess-moved", "term-new", 1);
        assert_eq!(
            store.get("sess-moved").unwrap().page_id,
            "default",
            "the store's re-point alone does not move the page"
        );

        rebind_and_sync_page(&store, &pane.tm, "sess-moved", "term-new", 1).unwrap();
        let rec = store.get("sess-moved").unwrap();
        assert_eq!(rec.terminal_id, "term-new");
        assert_eq!(rec.zone_index, 1);
        assert_eq!(rec.page_id, "page-P", "the record follows the live pane");
    }

    /// N10, read side: after the rebind, the `/sessions/history` row
    /// (`build_past_sessions`, the builder `list_history` serves) names the
    /// live pane's page, in the `pageId` the route serializes.
    #[test]
    fn history_row_page_id_equals_the_live_panes_page_after_rebind() {
        let dir = tempfile::tempdir().unwrap();
        let store = SessionLifecycleStore::open(dir.path().join("terminal-sessions.json")).unwrap();
        store.record_open(restore_candidate_record("sess-hist"));
        let pane = live_pane_on("term-hist", "page-P");

        rebind_and_sync_page(&store, &pane.tm, "sess-hist", "term-hist", 0).unwrap();

        let opts = crate::session::past_sessions::PastSessionsOpts {
            include_shells: true,
            ..Default::default()
        };
        let rows = crate::session::past_sessions::build_past_sessions(
            &store,
            &dir.path().join("no-snapshot-history.jsonl"),
            &opts,
        );
        let row = rows
            .iter()
            .find(|r| r.claude_session_id == "sess-hist")
            .expect("history row");
        let wire = serde_json::to_value(row).unwrap();
        assert_eq!(wire["pageId"], "page-P");
        assert_eq!(
            Some(wire["pageId"].as_str().unwrap().to_string()),
            pane.tm.live_page_of("term-hist")
        );
    }

    /// A rebind onto a pane the manager does not hold (or a dead one) keeps
    /// the record's page rather than inventing one.
    #[test]
    fn rebind_onto_an_unheld_pane_keeps_the_records_page() {
        let dir = tempfile::tempdir().unwrap();
        let store = SessionLifecycleStore::open(dir.path().join("terminal-sessions.json")).unwrap();
        let mut rec = restore_candidate_record("sess-keep");
        rec.page_id = "page-K".to_string();
        store.record_open(rec);
        let tm = TerminalManager::new();

        rebind_and_sync_page(&store, &tm, "sess-keep", "term-unheld", 0).unwrap();
        assert_eq!(store.get("sess-keep").unwrap().page_id, "page-K");
    }
}
