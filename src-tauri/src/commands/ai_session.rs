//! Tauri commands for interactive AI sessions.
//!
//! These commands allow the frontend to send messages to active Claude CLI sessions,
//! interrupt processing, query session state, and manage standalone AI sessions.

use std::sync::Arc;

use serde::{Deserialize, Serialize};
use tauri::plugin::{Builder as PluginBuilder, TauriPlugin};
use tauri::{Emitter, Manager};
use tracing::{error, info, warn};

use crate::claude_session::manager::SessionManager;
use crate::claude_session::resume::{build_replay_prompt, parse_conversation};
use crate::claude_session::state::SessionState;
// Migrated to StorageCompartment (Workstream C) — 5 handlers.
// `generate_workflow_from_session` is multi-State on Storage + Health: typed
// access for `pg_db` / `doctor_handle`, plus `health.app_state()` escape hatch
// for the legacy `generate_workflow` and `fetch_existing_specs` calls that
// pre-date the compartment split.
use crate::commands::compartments::{HealthCompartment, StorageCompartment};
use crate::commands::{AppState, CommandResponse};
use crate::database::CreateTaskRunInput;
use crate::execution_context::AiSessionContext;
use crate::mcp::shared::AiOutputEvent;
use crate::unified_workflows::UnifiedWorkflowExt;
use qontinui_runner_lib::wedge_diagnostics::spawn_blocking_tracked;

/// Session state event payload (emitted on state transitions).
#[derive(Debug, Clone, Serialize)]
pub struct SessionStateEvent {
    #[serde(rename = "taskRunId")]
    pub task_run_id: String,
    #[serde(rename = "sessionId")]
    pub session_id: String,
    pub state: String,
    /// Set to true on the first state event emitted for a session that was
    /// auto-resumed after a runner restart. Used by the frontend to show a
    /// one-time "resumed" badge/toast.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub resumed: bool,
}

/// How a session's conversation was reconstructed on resume (Phase 4
/// honesty gate). Serialized lowercase-kebab for the frontend.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum ResumeFidelity {
    /// Resumed losslessly via the on-disk `--resume` transcript.
    Lossless,
    /// Reconstructed from the lossy `output_log` summary — earlier context
    /// may be missing. `turnsCovered` carries the count.
    Summary,
}

/// What happened to the session's isolated-worktree coord claim on resume
/// (Phase 4 honesty gate). Serialized lowercase-kebab for the frontend.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum ClaimStatus {
    /// No isolated worktree was involved (shared checkout / worktree mode
    /// off) — nothing session-scoped to re-acquire.
    None,
    /// The worktree claim was cleanly re-acquired under the original owner.
    Reacquired,
    /// A peer now holds the claim under a different owner — degraded to the
    /// shared checkout in read-mostly mode (NOT clobbered).
    PeerConflict,
    /// Re-acquire failed for another reason — degraded to the shared
    /// checkout without a claim.
    Degraded,
}

/// What happened to the session's drained WIP ref on resume (Phase 4 honesty
/// gate). Serialized lowercase-kebab for the frontend.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum WipStatus {
    /// No WIP ref was captured at drain time (clean tree / no worktree).
    None,
    /// The drained WIP applied cleanly back into the worktree.
    Restored,
    /// The WIP could not be applied cleanly — kept at `refs/wip/*` for the
    /// operator to recover manually.
    KeptForManual,
}

/// Per-session recovery outcome, assembled as `resume_ai_sessions` resumes
/// each session (Phase 4). Threaded out of the resume loop and into the
/// `session-recovery-summary` event so the frontend can surface an HONEST
/// per-session status (lossy / degraded / peer-conflict are never hidden).
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionRecoveryOutcome {
    /// The resumed session's task run id (stable identity across restarts).
    pub task_run_id: String,
    /// Human-readable title shown in the banner.
    pub title: String,
    /// Lossless `--resume` vs lossy summary fallback.
    pub fidelity: ResumeFidelity,
    /// On a `summary` fidelity, the number of conversation turns the lossy
    /// summary covers (mirrors the honest-label marker). `0` for lossless.
    pub turns_covered: usize,
    /// Worktree-claim re-acquire outcome.
    pub claim_status: ClaimStatus,
    /// Drained-WIP restore outcome.
    pub wip_status: WipStatus,
}

/// Structured startup-recovery summary emitted ONCE after `resume_ai_sessions`
/// runs at boot (Phase 4). Carries the crash-vs-planned classification (from
/// the on-disk shutdown marker) plus a per-session honesty breakdown.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionRecoverySummary {
    /// `true` when the previous shutdown was NOT clean (the runner crashed /
    /// was hard-killed). Drives the prominent vs quiet banner on the
    /// frontend.
    pub crash_recovery: bool,
    /// Number of sessions successfully resumed.
    pub resumed_count: u32,
    /// Per-session honest outcomes (one entry per successfully resumed
    /// session).
    pub sessions: Vec<SessionRecoveryOutcome>,
    /// Set when coord's device drain DEFERRED the whole resume (plan
    /// `2026-09-13-drained-runner-never-reaches-idle`, Phase 3): nothing was
    /// resumed or marked failed — the rows stay `running` and resume once the
    /// drain lifts. Serialized as `deferredByDrain`; absent otherwise.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub deferred_by_drain: Option<String>,
}

/// Tauri event name for the one-shot startup recovery summary (Phase 4).
pub const SESSION_RECOVERY_SUMMARY_EVENT: &str = "session-recovery-summary";

/// Emit the startup recovery summary to the frontend, once, after resume
/// completes. A banner subscribes and renders crash-vs-planned + per-session
/// fidelity/claim/WIP honesty. No-op-safe: an emit failure is logged only.
pub fn emit_session_recovery_summary(
    app_handle: &tauri::AppHandle,
    summary: &SessionRecoverySummary,
) {
    if let Err(e) = app_handle.emit(SESSION_RECOVERY_SUMMARY_EVENT, summary) {
        warn!(
            "Failed to emit {} event: {}",
            SESSION_RECOVERY_SUMMARY_EVENT, e
        );
    }
}

/// Emit a session state change event to the frontend.
pub fn emit_session_state(
    app_handle: &tauri::AppHandle,
    task_run_id: &str,
    session_id: &str,
    state: SessionState,
) {
    emit_session_state_ex(app_handle, task_run_id, session_id, state, false);
}

/// Emit a session state change event, optionally flagging it as a resume.
pub fn emit_session_state_ex(
    app_handle: &tauri::AppHandle,
    task_run_id: &str,
    session_id: &str,
    state: SessionState,
    resumed: bool,
) {
    let event = SessionStateEvent {
        task_run_id: task_run_id.to_string(),
        session_id: session_id.to_string(),
        state: state.as_event_str().to_string(),
        resumed,
    };
    if let Err(e) = app_handle.emit("claude-session-state", &event) {
        warn!("Failed to emit claude-session-state event: {}", e);
    }

    // The backend relay (`chat_session_state`) and the per-run chat SSE stream
    // (`chat/session-state`) read `event_broadcast`, not Tauri events. Skip
    // the serialization when nobody listens, as `emit_ai_output` does.
    if crate::event_system::ws_notification_has_receivers(app_handle) {
        match session_state_ws_payload(&event) {
            Ok(payload) => crate::event_system::broadcast_ws_notification(
                app_handle,
                SESSION_STATE_WS_CHANNEL,
                &payload,
            ),
            Err(e) => warn!("Failed to serialize a session-state broadcast: {}", e),
        }
    }
}

/// `event_broadcast` channel carrying each [`SessionStateEvent`].
pub(crate) const SESSION_STATE_WS_CHANNEL: &str = "session-state";

/// The payload published on [`SESSION_STATE_WS_CHANNEL`]: the event's own wire
/// form (`taskRunId`, `sessionId`, `state`, and `resumed` when set).
pub(crate) fn session_state_ws_payload(
    event: &SessionStateEvent,
) -> serde_json::Result<serde_json::Value> {
    serde_json::to_value(event)
}

/// List recent AI sessions for the sidebar.
///
/// Returns lightweight summaries of all AI sessions (running, stopped, failed),
/// enriched with `is_live` indicating whether a live CLI process exists.
#[tauri::command]
pub async fn list_ai_sessions(
    app_state: tauri::State<'_, StorageCompartment>,
    session_manager: tauri::State<'_, Arc<SessionManager>>,
) -> Result<CommandResponse, String> {
    let result = app_state.pg_db().get_ai_sessions(50, None).await;

    match result {
        Ok(sessions) => {
            let enriched: Vec<serde_json::Value> = sessions
                .into_iter()
                .map(|s| {
                    let is_live = session_manager.get(&s.id).is_some();
                    serde_json::json!({
                        "id": s.id,
                        "task_name": s.task_name,
                        "status": s.status,
                        "updated_at": s.updated_at,
                        "created_at": s.created_at,
                        "is_live": is_live,
                    })
                })
                .collect();

            Ok(CommandResponse {
                success: true,
                message: None,
                data: Some(serde_json::json!({
                    "sessions": enriched,
                })),
            })
        }
        Err(e) => Ok(CommandResponse {
            success: false,
            message: Some(format!("Failed to list AI sessions: {}", e)),
            data: None,
        }),
    }
}

/// Send a user message to an active AI session.
///
/// If the session is Ready, the message is sent immediately.
/// If the session is Processing, the message is queued for delivery after the current turn.
///
/// Returns success with `data.queued` indicating whether the message was queued.
#[tauri::command]
pub async fn send_user_message(
    app_handle: tauri::AppHandle,
    session_manager: tauri::State<'_, Arc<SessionManager>>,
    ai_coord_registrar: tauri::State<
        '_,
        Arc<crate::claude_session::coord_register::AiCoordRegistrar>,
    >,
    task_run_id: String,
    message: String,
) -> Result<CommandResponse, String> {
    info!(
        "send_user_message: task_run_id={}, message_len={}",
        task_run_id,
        message.len()
    );

    // Graceful-drain gate (Phase 2): once a planned restart begins draining,
    // refuse new AI turns so we don't start work that the imminent kill would
    // tear in half. The drain flushes in-flight turns; new ones are rejected.
    if crate::drain::is_draining() {
        return Err(
            "runner is draining for a planned restart — new messages are refused".to_string(),
        );
    }

    // Session-automation Phase 0 (R3) — operator interaction is the ONLY signal
    // that refreshes this session's coord heartbeat. Driving the heartbeat off
    // `send_user_message` (rather than the unconditional registry heartbeat
    // loop) is what lets an idle session age to `stale` so the inject trigger
    // can fire (P0.2). Best-effort + no-op when the session isn't registered.
    ai_coord_registrar.heartbeat_on_interaction(&task_run_id);

    let session = session_manager
        .get(&task_run_id)
        .ok_or_else(|| format!("No active session found for task_run_id: {}", task_run_id))?;
    // Session-progress reporting — the same operator-interaction boundary is the
    // work-activity signal that advances `coord.sessions.last_progress_at` (the
    // producer the session-stall watcher was starved of). Orthogonal to the
    // liveness heartbeat above; same best-effort/no-op-when-unregistered posture.
    // After the lookup: an interaction revives a finished session (it clears
    // the local finished mark before its `working` report), so it happens only
    // for a message that actually reaches a live session.
    ai_coord_registrar.progress_on_interaction(&task_run_id);

    // Emit the user's message as an ai-output event so it appears in the conversation.
    // We emit directly (not via emit_ai_output) so we can include task_run_id
    // without needing a full AiSessionContext.
    {
        let now = chrono::Utc::now().timestamp_millis();
        let event = AiOutputEvent {
            id: format!("ai-{}-{}", now, rand::random::<u32>()),
            timestamp: now,
            line: message.clone(),
            source: "user_message".to_string(),
            action_id: None,
            task_run_id: Some(task_run_id.clone()),
            session_id: None,
            session_name: None,
            phase: None,
            phase_iteration: None,
        };
        if let Err(e) = app_handle.emit("ai-output", &event) {
            warn!("Failed to emit user message ai-output event: {}", e);
        }
    }

    // Persist user message to output_log for recap/summary generation
    if let Some(pg) = crate::database::pg::PgDb::try_global() {
        let formatted = format!("\n[USER_MESSAGE]\n{}\n[/USER_MESSAGE]\n", message);
        if let Err(e) = pg
            .append_task_output_ex(&task_run_id, &formatted, false, false)
            .await
        {
            warn!("Failed to persist user message to output_log: {}", e);
        }
    }

    // Build the effective message by prepending any pending context (system notes
    // from workflow generation, etc.) and the first-interaction note if applicable.
    // Pending context is delivered WITH the next user message rather than as a
    // standalone message, so Claude doesn't produce an unwanted response turn.
    let mut prefix_parts: Vec<String> = Vec::new();

    // Drain pending context (system notes queued since last user message)
    if let Some(pending) = session_manager.drain_pending_context(&task_run_id) {
        info!(
            "Prepending pending context to user message for task_run_id={}",
            task_run_id
        );
        prefix_parts.push(pending);
    }

    // First-interaction context switch
    if !session.has_user_interacted() {
        info!(
            "First user interaction detected for task_run_id={}, injecting context switch note",
            task_run_id
        );
        prefix_parts.push(
            "[SYSTEM NOTE: A user is now watching and interacting with this session. \
             Please acknowledge their message and respond conversationally while continuing \
             your work. The user's message follows.]"
                .to_string(),
        );
    }

    let effective_message = if prefix_parts.is_empty() {
        message.clone()
    } else {
        prefix_parts.push(message.clone());
        prefix_parts.join("\n\n")
    };

    match session.send_user_message(&effective_message) {
        Ok(sent_immediately) => {
            let queued = !sent_immediately;

            // Emit state change
            let new_state = session.state();
            emit_session_state(&app_handle, &task_run_id, session.session_id(), new_state);

            Ok(CommandResponse {
                success: true,
                message: Some(if queued {
                    "Message queued - will be sent after current turn completes".to_string()
                } else {
                    "Message sent".to_string()
                }),
                data: Some(serde_json::json!({
                    "queued": queued,
                    "state": new_state.as_event_str(),
                })),
            })
        }
        Err(e) => Ok(CommandResponse {
            success: false,
            message: Some(format!("Failed to send message: {}", e)),
            data: None,
        }),
    }
}

/// Interrupt the currently processing AI session.
///
/// Sends an interrupt control request to the Claude CLI process.
/// The CLI will stop its current turn and return to Ready state.
#[tauri::command]
pub async fn interrupt_ai_session(
    app_handle: tauri::AppHandle,
    session_manager: tauri::State<'_, Arc<SessionManager>>,
    task_run_id: String,
) -> Result<CommandResponse, String> {
    info!("interrupt_ai_session: task_run_id={}", task_run_id);

    let session = session_manager
        .get(&task_run_id)
        .ok_or_else(|| format!("No active session found for task_run_id: {}", task_run_id))?;

    match session.interrupt() {
        Ok(()) => {
            let new_state = session.state();
            emit_session_state(&app_handle, &task_run_id, session.session_id(), new_state);

            Ok(CommandResponse {
                success: true,
                message: Some("Interrupt requested".to_string()),
                data: Some(serde_json::json!({
                    "state": new_state.as_event_str(),
                })),
            })
        }
        Err(e) => Ok(CommandResponse {
            success: false,
            message: Some(format!("Failed to interrupt: {}", e)),
            data: None,
        }),
    }
}

/// Get the current state of an AI session.
///
/// Returns the session state and metadata.
#[tauri::command]
pub async fn get_ai_session_state(
    session_manager: tauri::State<'_, Arc<SessionManager>>,
    task_run_id: String,
) -> Result<CommandResponse, String> {
    match session_manager.get(&task_run_id) {
        Some(session) => Ok(CommandResponse {
            success: true,
            message: None,
            data: Some(serde_json::json!({
                "state": session.state().as_event_str(),
                "sessionId": session.session_id(),
                "userInteracted": session.has_user_interacted(),
                "pid": session.pid(),
            })),
        }),
        None => Ok(CommandResponse {
            success: true,
            message: Some("No active session".to_string()),
            data: Some(serde_json::json!({
                "state": null,
            })),
        }),
    }
}

/// Undo the COORD-side side effects `create_ai_session` performs before the
/// task-run insert has been awaited, when that insert then fails — or when the
/// spawn it ran beside fails, which strands the same registration and the run
/// it started.
///
/// Two things now run unconditionally between building the insert future and
/// polling it: `register_session_in` (hoisted ahead of the spawn because the
/// minted coord session id seeds the agent_logs emitter) and
/// `AgentLogEmitter::start` (which opens the session's queue in the shared
/// emitter service). Before the insert and the spawn were run concurrently,
/// the command returned on a failed insert BEFORE either happened. Without
/// this teardown an unreachable Postgres leaves coord holding a registered
/// session for a `task_run_id` that has no row, plus an agent-log queue that
/// nothing closes.
///
/// Idempotent in both arms: `close_session` no-ops on a `task_run_id` that was
/// never registered (index miss — e.g. the registration gate is off), and the
/// emitter is `None` whenever the agent-logs gate is off or its id was
/// unresolvable.
fn teardown_coord_session_for_failed_task_run(
    registrar: &crate::claude_session::coord_register::AiCoordRegistrar,
    emitter: Option<&crate::claude_session::coord_register::AgentLogEmitter>,
    task_run_id: &str,
) {
    registrar.close_session(task_run_id);
    if let Some(emitter) = emitter {
        emitter.close();
    }
}

/// [`teardown_coord_session_for_failed_task_run`]'s resume twin: a resumed
/// session that did not come up (its spawn failed, or its spawn task panicked)
/// was registered with coord BEFORE that spawn (`register_session_in`). It opened
/// no run.
/// `None` registrar (not managed) and a never-registered id are both no-ops.
///
/// Not for an id a live session holds: [`settle_resume_spawn`] asks the
/// `SessionManager` and calls this only when none does.
fn end_registration_of_failed_resume(
    registrar: Option<&crate::claude_session::coord_register::AiCoordRegistrar>,
    task_run_id: &str,
) {
    if let Some(registrar) = registrar {
        registrar.close_session(task_run_id);
    }
}

/// The command's answer for the spawn that ran beside the task-run insert, once
/// that insert has succeeded. A spawn that was refused, or whose task panicked,
/// never produced a session: `teardown` ends the coord registration
/// `register_session_in` made before it, as
/// [`teardown_coord_session_for_failed_task_run`] does for a failed insert. One
/// that did produce a session is a run: `came_up` opens it
/// (`AiCoordRegistrar::open_launched_run`).
///
/// `came_up` and `teardown` are the seams the tests drive. The arms live here, and not inline in the command, so a test that drives
/// both failing shapes fails when either stops tearing down.
fn settle_create_spawn(
    spawn_result: Result<Result<(), String>, tokio::task::JoinError>,
    task_run_id: &str,
    working_dir: Option<String>,
    came_up: impl FnOnce(),
    teardown: impl FnOnce(),
) -> CommandResponse {
    match spawn_result {
        Ok(Ok(())) => {
            came_up();
            CommandResponse {
                success: true,
                message: Some("AI session ready".to_string()),
                data: Some(serde_json::json!({
                    "task_run_id": task_run_id,
                    "state": "ready",
                    "working_dir": working_dir,
                })),
            }
        }
        Ok(Err(e)) => {
            teardown();
            CommandResponse {
                success: false,
                message: Some(format!("Failed to create AI session: {}", e)),
                data: None,
            }
        }
        Err(e) => {
            // The spawn task itself panicked: same teardown as above.
            teardown();
            CommandResponse {
                success: false,
                message: Some(format!("Task failed: {}", e)),
                data: None,
            }
        }
    }
}

/// Create a standalone AI session.
///
/// Creates a task run record in the database, spawns a Claude CLI session
/// in the background, and returns the task_run_id immediately.
#[tauri::command]
pub async fn create_ai_session(
    app_handle: tauri::AppHandle,
    session_manager: tauri::State<'_, Arc<SessionManager>>,
    ai_coord_registrar: tauri::State<
        '_,
        Arc<crate::claude_session::coord_register::AiCoordRegistrar>,
    >,
    app_state: tauri::State<'_, StorageCompartment>,
    task_name: Option<String>,
) -> Result<CommandResponse, String> {
    open_ai_session(
        app_handle,
        &session_manager,
        &ai_coord_registrar,
        &app_state,
        task_name,
        AiSessionLaunch::chat(),
    )
    .await
}

/// How [`open_ai_session`] launches the session.
pub(crate) struct AiSessionLaunch {
    /// Caller-authoritative permission posture.
    pub permission: crate::session::launch_spec::PermissionMode,
    /// The CLI's cwd. `None` ⇒ the runner's own cwd (the chat default).
    pub working_dir: Option<String>,
    /// The task run's `workflow_type`. Only `"chat"` rows are resumed at
    /// boot (`get_resumable_chat_sessions_for_runner`), and that resume
    /// re-spawns in bypass — so a prompted session must NOT be `"chat"`.
    pub workflow_type: &'static str,
}

impl AiSessionLaunch {
    /// The UI's "new chat": bypass, the runner's cwd, resumed at boot.
    pub(crate) fn chat() -> Self {
        Self {
            permission: crate::session::launch_spec::PermissionMode::BypassPermissions,
            working_dir: None,
            workflow_type: "chat",
        }
    }
}

/// The body of [`create_ai_session`], shared with the Terminal page's
/// structured launch (`commands::structured_session`), which differs only in
/// its [`AiSessionLaunch`].
pub(crate) async fn open_ai_session(
    app_handle: tauri::AppHandle,
    session_manager: &tauri::State<'_, Arc<SessionManager>>,
    ai_coord_registrar: &tauri::State<
        '_,
        Arc<crate::claude_session::coord_register::AiCoordRegistrar>,
    >,
    app_state: &tauri::State<'_, StorageCompartment>,
    task_name: Option<String>,
    launch: AiSessionLaunch,
) -> Result<CommandResponse, String> {
    let task_run_id = uuid::Uuid::new_v4().to_string();
    let name = task_name.unwrap_or_else(|| "New Chat".to_string());

    info!(
        "create_ai_session: task_run_id={}, name={}",
        task_run_id, name
    );

    // Agent-registry spawn authorization (plan
    // `2026-07-28-migrate-claude-md-into-qontinui.md` Phase 4c, served clause
    // `agent-spawn-authorization`). This is the UI's "new chat": a
    // request-scoped session the user explicitly asked for, so it is an
    // `in_session_subagent` — implied-by-task and bounded, NOT a standing
    // continuation. With no registry row it therefore keeps the legacy
    // default (allow); a user who deselects it in the agent registry is
    // honoured here.
    //
    // `None` for the agent name on purpose: `task_name` is a free-form chat
    // title ("New Chat"), not a registry agent key, so passing it would both
    // never match a row and let a chat titled after a policy-required agent
    // trip the cold-start floor. The class row is the right key here.
    let authz = crate::agent_authorization::authorize_spawn(
        None,
        crate::agent_authorization::SpawnPath::InSessionSubagent,
        // The runner UI's own "new chat": an operator at this runner, so the
        // coord device drain never defers it (D3) — the UI shows the draining
        // banner instead.
        crate::coord_drain_state::SpawnOrigin::OperatorChat,
    )
    .await;
    if let Some(refusal) = authz.refusal() {
        return Ok(CommandResponse {
            success: false,
            message: Some(refusal),
            data: None,
        });
    }

    // 1. Create the task-run record in PG — CONCURRENTLY with the spawn below
    // (Phase 6, B7), not before it. The row is keyed by a `task_run_id` this
    // command already minted, so nothing in the spawn depends on the INSERT
    // having landed; serializing them simply added a full database round-trip
    // to the front of every AI-session open. The future is polled to completion
    // alongside the spawn in the `join!` further down, and a failed insert still
    // fails the command (tearing the spawned session back down) so the
    // "no task run ⇒ no session" contract is unchanged.
    let input = CreateTaskRunInput::new(task_run_id.clone(), name.clone())
        .with_prompt("AI session")
        .with_workflow_type(launch.workflow_type);
    let create_task_run = app_state.pg_db().create_task_run(&input);

    // Session-automation Phase 0 (R1) — register the authenticated session into
    // coord.sessions carrying its task_run_id, so it is visible + addressable +
    // correctly stale to coord. Best-effort: a registration failure never
    // blocks the live AI session.
    //
    // Done BEFORE spawn (it only needs the task_run_id) so the minted coord
    // session id is available to seed the Phase-1b agent_logs emitter, which the
    // stdout reader + waiter threads need at spawn time. The R6 idempotency
    // guard makes this the single Started write.
    //
    // The session's tenant follows the workspace + repo it is spawned into —
    // the launch's own directory, else the runner's process cwd: the same
    // directory the spawn below resolves (plan 2026-09-20 Phase 5).
    let spawn_cwd = launch
        .working_dir
        .clone()
        .map(std::path::PathBuf::from)
        .or_else(|| std::env::current_dir().ok());
    let coord_session_id = ai_coord_registrar
        .register_session_in(&task_run_id, &name, None, spawn_cwd.as_deref())
        .await;

    // Phase 1b/1c — build the interactive-agent log emitter when the
    // `QONTINUI_AGENT_LOGS_FROM_SESSIONS` gate is ON (the default) and the
    // coord session id resolved. `None` (gate disabled, or id unresolved) is a
    // strict no-op threaded through spawn.
    let agent_log_emitter =
        coord_session_id.and_then(crate::claude_session::coord_register::AgentLogEmitter::start);
    // Kept behind for the failed-insert teardown below: the emitter is MOVED
    // into the spawn closure, but a failed task-run insert has to close its
    // agent-log queue too (see the `create_result.is_err()` arm). Cloning the
    // handle is cheap — it is a channel sender plus three ids.
    let emitter_for_teardown = agent_log_emitter.clone();

    // 2. Spawn and wait for session to be ready.
    // ClaudeSession::spawn blocks until the CLI completes its init handshake,
    // so the session is Ready when this returns. This prevents a race condition
    // where sendMessage is called before the session is registered.
    let sm = session_manager.inner().clone();
    let handle = app_handle.clone();
    let trid = task_run_id.clone();
    let name_for_ctx = name.clone();
    let permission = launch.permission;
    let working_dir_override = launch.working_dir.clone();
    let spawn_task = spawn_blocking_tracked(move || {
        let working_dir = working_dir_override.unwrap_or_else(|| {
            std::env::current_dir()
                .map(|p| p.to_string_lossy().to_string())
                .unwrap_or_else(|_| ".".to_string())
        });

        // Create an AiSessionContext so output events include the taskRunId.
        // Without this, emit_ai_output would emit events with taskRunId=null
        // and the frontend would be unable to filter them.
        let session_ctx = AiSessionContext::for_session(&trid, &name_for_ctx);

        // Pin the Claude CLI session id to the task_run_id on this fresh launch
        // (Phase 3, restart resilience). This makes the on-disk transcript land
        // at a DETERMINISTIC path (`<config_dir>/projects/<encoded(cwd)>/
        // <task_run_id>.jsonl`), so a later restart can resume LOSSLESSLY via
        // `--resume <task_run_id>` instead of replaying a lossy output_log
        // summary. `is_resume:false` → `--session-id` (new), not `--resume`.
        let cli_session_ctx = crate::claude_session::runner::CliSessionContext {
            cli_session_id: trid.clone(),
            is_resume: false,
        };

        match crate::claude_session::ClaudeSession::spawn(
            &working_dir,
            &trid,
            &handle,
            Some(session_ctx), // Tags output events with taskRunId
            None,              // finding_ctx
            None,              // progress_ctx
            None,              // pid_tracker
            None,              // model_override
            None,              // worktree
            None,              // tool_policy
            Some(&cli_session_ctx),
            agent_log_emitter, // Phase 1b/1c agent_logs emitter (None unless gated)
            // The launch's posture: bypass for the chat (`AiSessionLaunch::chat`),
            // `Prompt` only for the Terminal page's structured launch.
            permission,
        ) {
            Ok(session) => {
                let session = Arc::new(session);

                if let Err(e) = sm.register(&trid, session.clone()) {
                    warn!("Failed to register AI session: {}", e);
                    return Err(format!("Failed to register AI session: {}", e));
                }

                // Emit ready state — session is ready for the user's first message.
                // No initial prompt is sent; the first user message will include
                // a context switch note via send_user_message's first-interaction logic.
                emit_session_state(&handle, &trid, &trid, session.state());

                info!("AI session ready: task_run_id={}", trid);
                Ok(())
            }
            Err(e) => {
                warn!("Failed to spawn AI session: {}", e);
                Err(e.message)
            }
        }
    });

    let working_dir_for_response = launch.working_dir;

    // The PG insert and the CLI spawn are independent — run them together and
    // pay `max(db, spawn)` instead of `db + spawn`.
    let (create_result, spawn_result) = tokio::join!(create_task_run, spawn_task);

    if create_result.is_err() {
        // Contract preserved: no task-run row ⇒ no session. The spawn may have
        // succeeded in parallel, so tear it back down rather than leaking a live
        // CLI child bound to a row that does not exist.
        if let Some(session) = session_manager.remove(&task_run_id) {
            if let Err(e) = session.close() {
                warn!(
                    "create_ai_session: failed to close the session spawned alongside a failed \
                     task-run insert ({task_run_id}): {e}"
                );
            }
        }
        teardown_coord_session_for_failed_task_run(
            ai_coord_registrar,
            emitter_for_teardown.as_ref(),
            &task_run_id,
        );
        return Ok(CommandResponse {
            success: false,
            message: Some("Failed to create task run record".to_string()),
            data: None,
        });
    }

    // 3. Best-effort emergent-task row so the deconflicter/banner have
    // somewhere to attach. Runs in the outer async context (PG access is
    // not available inside spawn_blocking without a runtime hop) and never
    // blocks the response — a failure here just means no advisory banner
    // for this session, not a broken AI session. See coord-as-deconflicter
    // plan §4.3.
    if let Ok(Ok(())) = &spawn_result {
        if let Err(e) = app_state
            .pg_db()
            .create_emergent_task(&task_run_id, "in_progress", "session_emergent", None)
            .await
        {
            warn!(
                "create_ai_session: create_emergent_task failed for {}: {}",
                task_run_id, e
            );
        }
        // NOTE: coord.sessions registration already happened above (pre-spawn,
        // so the minted session id could seed the agent_logs emitter); the R6
        // idempotency guard makes a re-register here unnecessary.
    }

    // 4. Return result
    Ok(settle_create_spawn(
        spawn_result,
        &task_run_id,
        working_dir_for_response,
        || {
            // Run ledger facts (plan 2026-10-23-session-duration-…, Phase 4):
            // the runner UI's own "new chat", or its structured launch.
            ai_coord_registrar.open_launched_run(
                &task_run_id,
                crate::session::run_record_emitter::SpawnFacts::new(
                    crate::coord_drain_state::SpawnOrigin::OperatorChat,
                ),
                || session_manager.holds_live_session(&task_run_id),
            )
        },
        || {
            teardown_coord_session_for_failed_task_run(
                ai_coord_registrar,
                emitter_for_teardown.as_ref(),
                &task_run_id,
            )
        },
    ))
}

/// Close an AI session.
///
/// Gracefully closes the Claude CLI session and updates the task run status.
#[tauri::command]
pub async fn close_ai_session(
    app_handle: tauri::AppHandle,
    session_manager: tauri::State<'_, Arc<SessionManager>>,
    ai_coord_registrar: tauri::State<
        '_,
        Arc<crate::claude_session::coord_register::AiCoordRegistrar>,
    >,
    app_state: tauri::State<'_, StorageCompartment>,
    task_run_id: String,
) -> Result<CommandResponse, String> {
    info!("close_ai_session: task_run_id={}", task_run_id);

    // Remove and close the session
    if let Some(session) = session_manager.remove(&task_run_id) {
        let _ = session.close();
    }

    // Session-automation Phase 0 (R5) — emit the coord `closed` event + evict
    // the R4 index so coord.sessions doesn't leak a ghost row. Best-effort.
    ai_coord_registrar.close_session(&task_run_id);

    // Update DB status
    let _ = app_state
        .pg_db()
        .update_task_run_status(&task_run_id, "stopped")
        .await;

    // Emit closed state
    emit_session_state(
        &app_handle,
        &task_run_id,
        &task_run_id,
        SessionState::Closed,
    );

    Ok(CommandResponse {
        success: true,
        message: Some("AI session closed".to_string()),
        data: Some(serde_json::json!({
            "state": "closed",
        })),
    })
}

/// Rename an AI session.
///
/// Updates the task_name for the task run in the database.
#[tauri::command]
pub async fn rename_ai_session(
    app_state: tauri::State<'_, StorageCompartment>,
    task_run_id: String,
    name: String,
) -> Result<CommandResponse, String> {
    info!(
        "rename_ai_session: task_run_id={}, name={}",
        task_run_id, name
    );

    let result: Result<(), String> = app_state
        .pg_db()
        .update_task_name(&task_run_id, &name)
        .await;

    match result {
        Ok(()) => Ok(CommandResponse {
            success: true,
            message: Some("Session renamed".to_string()),
            data: Some(serde_json::json!({
                "task_run_id": task_run_id,
                "name": name,
            })),
        }),
        _ => Ok(CommandResponse {
            success: false,
            message: Some("Failed to rename session".to_string()),
            data: None,
        }),
    }
}

/// Get the output log for an AI session.
///
/// Returns the full conversation output. Combines the persisted DB output_log
/// with any in-memory accumulated output from the live session that hasn't
/// been persisted yet (e.g., the current or most recent AI response).
#[tauri::command]
#[expect(
    clippy::string_slice,
    reason = "legacy str byte slice — migrate to str::get / char_indices / str_utils::truncate_str; plan 2026-09-14-runner-str-byte-slice-class-has-no-lint-gate"
)]
pub async fn get_ai_output(
    app_state: tauri::State<'_, StorageCompartment>,
    session_manager: tauri::State<'_, Arc<SessionManager>>,
    task_run_id: String,
) -> Result<CommandResponse, String> {
    let db_output = app_state
        .pg_db()
        .get_task_output(&task_run_id)
        .await
        .unwrap_or_default();

    // If there's a live session, append any unpersisted AI output.
    // The accumulated_output contains all AI text from the current session.
    // The DB output_log may be missing the most recent AI response if the
    // turn hasn't completed yet or the persister thread hasn't flushed.
    let mut combined_output = db_output;
    if let Some(session) = session_manager.get(&task_run_id) {
        let live_output = session.get_output();
        if !live_output.is_empty() {
            // Check if the live output contains text not yet in the DB.
            // The DB has [USER_MESSAGE] and [AI_RESPONSE] blocks.
            // The live accumulated_output has raw AI text (no tags).
            // We append it as an [AI_RESPONSE] block so parseOutputLog can find it.
            let db_len_without_whitespace = combined_output.trim().len();
            if db_len_without_whitespace == 0 {
                // DB is empty, just wrap the live output
                combined_output = format!("\n[AI_RESPONSE]\n{}\n[/AI_RESPONSE]\n", live_output);
            } else {
                // Check if the live output is already covered by DB content.
                // A simple heuristic: if the last [AI_RESPONSE] block in the DB
                // ends with the same content as the live output, it's already persisted.
                let already_persisted = combined_output.contains("[AI_RESPONSE]")
                    && combined_output
                        .rfind("[/AI_RESPONSE]")
                        .map(|pos| {
                            // Find the start of the last AI_RESPONSE block
                            let before = &combined_output[..pos];
                            if let Some(start) = before.rfind("[AI_RESPONSE]") {
                                let block_content =
                                    combined_output[start + "[AI_RESPONSE]".len()..pos].trim();
                                // If the live output starts with or equals the last block, it's covered
                                live_output.trim().starts_with(block_content)
                                    || block_content.starts_with(live_output.trim())
                            } else {
                                false
                            }
                        })
                        .unwrap_or(false);

                if !already_persisted {
                    // Append the live output as a new AI_RESPONSE block
                    combined_output.push_str(&format!(
                        "\n[AI_RESPONSE]\n{}\n[/AI_RESPONSE]\n",
                        live_output
                    ));
                }
            }
        }
    }

    Ok(CommandResponse {
        success: true,
        message: if combined_output.is_empty() {
            Some("No output available".to_string())
        } else {
            None
        },
        data: Some(serde_json::json!({
            "task_run_id": task_run_id,
            "output_log": combined_output,
        })),
    })
}

/// Generate a workflow from an AI session conversation.
///
/// Reads the conversation output log and uses the workflow generator
/// to create a UnifiedWorkflow from the conversation context.
/// When `source_content` is provided, uses that specific message instead
/// of the full conversation, and enriches the context with spec generation
/// instructions and existing page specs.
#[tauri::command]
pub async fn generate_workflow_from_session(
    app_handle: tauri::AppHandle,
    storage: tauri::State<'_, StorageCompartment>,
    health: tauri::State<'_, HealthCompartment>,
    session_manager: tauri::State<'_, Arc<SessionManager>>,
    task_run_id: String,
    description: Option<String>,
    include_ui_bridge: Option<bool>,
    source_content: Option<String>,
) -> Result<CommandResponse, String> {
    info!(
        "generate_workflow_from_session: task_run_id={}, has_source_content={}",
        task_run_id,
        source_content.is_some()
    );

    // Get conversation from DB output_log (needed as fallback if no source_content)
    let output_log = match storage.pg_db().get_task_output(&task_run_id).await {
        Ok(log) if !log.is_empty() => log,
        _ => {
            if source_content.is_none() {
                return Ok(CommandResponse {
                    success: false,
                    message: Some("No conversation history available".to_string()),
                    data: None,
                });
            }
            String::new()
        }
    };

    // Determine the plan text to use for generation
    let plan_text = source_content.as_deref().unwrap_or(&output_log);

    // When generating from a specific message, fetch existing specs and build
    // enriched context with spec generation instructions
    let inline_context = if source_content.is_some() {
        // `fetch_existing_specs` is a pre-compartment helper that takes
        // `&AppState`. Use the explicit `app_state()` escape hatch so the
        // dependency stays greppable for a future split.
        let existing_specs = fetch_existing_specs(health.app_state()).await;
        build_spec_aware_context(plan_text, &existing_specs)
    } else {
        format!(
            "The following is a conversation between a user and an AI assistant. \
             Use this conversation context to generate an appropriate workflow:\n\n{}",
            plan_text
        )
    };

    // Build generation request with conversation as inline context
    let request = crate::workflow_generation::GenerateWorkflowRequest {
        // Stream C: AI-session-launched workflows default to the runner app.
        // A future iteration may let the user pick an app at session start.
        app_id: crate::spec_api::storage::RUNNER_APP_ID.to_string(),
        description: description
            .unwrap_or_else(|| "Generate workflow from chat conversation".to_string()),
        inline_context: Some(inline_context),
        category: None,
        tags: None,
        max_iterations: None,
        provider: None,
        model: None,
        skip_ai_summary: None,
        log_source_selection: None,
        prompt_template: None,
        auto_include_contexts: Some(true),
        context_ids: None,
        max_fix_iterations: Some(3),
        discovery_mode: None,
        include_ui_bridge_instructions: include_ui_bridge,
        reflection_mode: None,
        investigate_codebase: Some(true),
        include_design_guidance: None,
        auto_run: None,
        model_overrides: None,
        generate_specification: Some(true),
        verification_depth: None,
        discover_ui_bridge_specs: None,
        simple_mode: None,
        pipeline_depth: None,
        tool_tags: None,
        exploration_settings: None,
        target_runner_port: None,
    };

    // Emit a UI-only note that generation is starting (not sent to AI session --
    // the AI would respond prematurely while generation is still running).
    {
        let start_note = "Generating workflow from conversation...";
        let now = chrono::Utc::now().timestamp_millis();
        let event = AiOutputEvent {
            id: format!("sys-{}-{}", now, rand::random::<u32>()),
            timestamp: now,
            line: start_note.to_string(),
            source: "system_note".to_string(),
            action_id: None,
            task_run_id: Some(task_run_id.clone()),
            session_id: None,
            session_name: None,
            phase: None,
            phase_iteration: None,
        };
        if let Err(e) = app_handle.emit("ai-output", &event) {
            warn!("Failed to emit generation-start system note: {}", e);
        }
    }

    let doctor_handle = health.doctor_handle().lock().await.clone();
    let pg_db = storage.pg_db().clone();
    let pg_clone = pg_db.clone();
    let artifact_task_run_id = task_run_id.clone();
    // See transcript.rs rationale — threading AppState here lets brief-mode
    // runs advertise the correct runner port in the Builder prompt.
    // `generate_workflow` is a pre-compartment helper; escape-hatch via
    // health.app_state() keeps the legacy passthrough greppable.
    let app_state_for_gen = health.app_state().clone();

    let gen_result = spawn_blocking_tracked(move || {
        let (response, mut artifact) = crate::workflow_generation::generate_workflow(
            request,
            doctor_handle.as_ref(),
            Some(&pg_clone),
            None,
            Some(&*app_state_for_gen),
        );
        artifact.task_run_id = Some(artifact_task_run_id.clone());
        (response, artifact)
    })
    .await;

    // Save pipeline artifact to PG (async, outside spawn_blocking)
    if let Ok((_, ref artifact)) = gen_result {
        if let Err(e) = pg_db.save_generation_artifact(artifact).await {
            tracing::warn!("Failed to save pipeline artifact to PG: {}", e);
        }
    }
    let gen_result = gen_result.map(|(response, _)| response);

    match gen_result {
        Ok(response) => {
            // Save workflow to database and store reference in AI session task run
            if response.success {
                if let Some(ref workflow) = response.workflow {
                    // Persist to workflow library so it appears in the UI
                    let create_req = crate::unified_workflows::CreateUnifiedWorkflowRequest {
                        name: workflow.name.clone(),
                        description: workflow.description.clone(),
                        category: workflow.category.clone(),
                        tags: workflow.tags.clone(),
                        setup_steps: workflow.setup_steps.clone(),
                        verification_steps: workflow.verification_steps.clone(),
                        agentic_steps: workflow.agentic_steps.clone(),
                        completion_steps: workflow.completion_steps.clone(),
                        max_iterations: workflow.max_iterations,
                        timeout_seconds: workflow.timeout_seconds,
                        provider: workflow.provider.clone(),
                        model: workflow.model.clone(),
                        skip_ai_summary: false,
                        log_source_selection: None,
                        context_ids: None,
                        disabled_context_ids: None,
                        auto_include_contexts: Some(workflow.auto_include_contexts),
                        prompt_template: workflow.prompt_template.clone(),
                        log_watch_enabled: Some(workflow.log_watch_enabled),
                        health_check_enabled: Some(workflow.health_check_enabled),
                        health_check_urls: if workflow.health_check_urls.is_empty() {
                            None
                        } else {
                            Some(workflow.health_check_urls.clone())
                        },
                        preflight_check_enabled: Some(workflow.preflight_check_enabled),
                        enable_sweep: Some(workflow.enable_sweep),
                        max_sweep_iterations: Some(workflow.max_sweep_iterations),
                        targeted_error_ids: None,
                        generated_by_task_run_id: Some(task_run_id.clone()),
                        stages: if workflow.stages.is_empty() {
                            None
                        } else {
                            Some(workflow.stages.clone())
                        },
                        stop_on_failure: Some(workflow.stop_on_failure),
                        constraint_overrides: Some(workflow.constraint_overrides.clone()),
                        approval_gate: Some(workflow.approval_gate),
                        reflection_mode: Some(workflow.reflection_mode),
                        completion_prompts_first: Some(workflow.completion_prompts_first),
                        model_overrides: Some(workflow.model_overrides.clone()),
                        dependency_graph: workflow.dependency_graph.clone(),
                        cost_annotations: workflow.cost_annotations.clone(),
                        quality_report: workflow.quality_report.clone(),
                        acceptance_criteria: workflow.acceptance_criteria.clone(),
                        ai_reviewed: Some(workflow.ai_reviewed),
                        workflow_architecture: workflow.workflow_architecture.clone(),
                        enforce_token_budget: Some(workflow.enforce_token_budget),
                        strict_cwd: workflow.strict_cwd,
                        tool_tags: workflow.tool_tags.clone(),
                        flow_control_json: None,
                        phase_timeouts_json: None,
                        rollback_policy: workflow.rollback_policy.clone(),
                        htn_enabled: workflow.htn_enabled,
                        htn_ui_bridge_url: workflow.htn_ui_bridge_url.clone(),
                        htn_state_machine_path: workflow.htn_state_machine_path.clone(),
                    };

                    match storage.pg_db().create_unified_workflow(&create_req).await {
                        Ok(saved) => {
                            info!(
                                "Saved generated workflow '{}' to library (id={})",
                                saved.name, saved.id
                            );
                        }
                        Err(e) => {
                            warn!("Failed to save generated workflow to library: {}", e);
                        }
                    }

                    // Store generated_workflow_id in the AI session task run's result_data
                    {
                        let wf_id = &workflow.id;
                        let wf_name = &workflow.name;
                        let result_data = serde_json::json!({
                            "generated_workflow_id": wf_id,
                            "generated_workflow_name": wf_name,
                        });
                        let rd_str = result_data.to_string();
                        if let Err(e) = storage
                            .pg_db()
                            .update_task_result_data(&task_run_id, &rd_str)
                            .await
                        {
                            warn!("Failed to update AI session task run result_data: {}", e);
                        }
                    }
                }
            }

            // Notify the active Claude CLI session about the generated workflow
            if response.success {
                if let Some(ref workflow) = response.workflow {
                    // Count steps via normalize_to_stages (handles both flat and staged)
                    let step_count: usize = workflow
                        .normalize_to_stages()
                        .iter()
                        .map(|s| {
                            s.setup_steps.len()
                                + s.verification_steps.len()
                                + s.agentic_steps.len()
                                + s.completion_steps.len()
                        })
                        .sum();
                    let system_note = format!(
                        "[SYSTEM NOTE: A workflow '{}' ({} steps) has been successfully generated from this conversation. \
                         The conversation is now idle. Do NOT respond to this note — do not ask questions, do not \
                         offer next steps, do not produce any output. Simply stop and wait silently. \
                         If the user sends a new message later, respond to that message only.]",
                        workflow.name, step_count
                    );

                    // Emit as ai-output event so it appears in chat UI
                    {
                        let now = chrono::Utc::now().timestamp_millis();
                        let event = AiOutputEvent {
                            id: format!("sys-{}-{}", now, rand::random::<u32>()),
                            timestamp: now,
                            line: system_note.clone(),
                            source: "system_note".to_string(),
                            action_id: None,
                            task_run_id: Some(task_run_id.clone()),
                            session_id: None,
                            session_name: None,
                            phase: None,
                            phase_iteration: None,
                        };
                        if let Err(e) = app_handle.emit("ai-output", &event) {
                            warn!("Failed to emit system note ai-output event: {}", e);
                        }
                    }

                    // Persist to output_log via PG
                    {
                        let formatted =
                            format!("\n[SYSTEM_NOTE]\n{}\n[/SYSTEM_NOTE]\n", system_note);
                        if let Err(e) = storage
                            .pg_db()
                            .append_task_output_ex(&task_run_id, &formatted, false, false)
                            .await
                        {
                            warn!("Failed to persist system note to output_log: {}", e);
                        }
                    }

                    // Queue as pending context — will be prepended to the next user
                    // message so Claude learns about the generation without triggering
                    // an extra response turn (every standalone message to Claude
                    // triggers a response, which is why VS Code CLI doesn't have this
                    // problem — it never injects automated messages).
                    session_manager.push_pending_context(&task_run_id, system_note);
                }
            }

            // Notify AI if generation failed
            if !response.success {
                let error_msg = response.error.as_deref().unwrap_or("unknown error");
                let fail_note = format!(
                    "[SYSTEM NOTE: Workflow generation failed: {}. \
                     Do NOT respond to this note — do not ask questions or offer suggestions. \
                     Wait silently for the user to send a message.]",
                    error_msg
                );

                let now = chrono::Utc::now().timestamp_millis();
                let event = AiOutputEvent {
                    id: format!("sys-{}-{}", now, rand::random::<u32>()),
                    timestamp: now,
                    line: fail_note.clone(),
                    source: "system_note".to_string(),
                    action_id: None,
                    task_run_id: Some(task_run_id.clone()),
                    session_id: None,
                    session_name: None,
                    phase: None,
                    phase_iteration: None,
                };
                if let Err(e) = app_handle.emit("ai-output", &event) {
                    warn!("Failed to emit generation-failed system note: {}", e);
                }

                {
                    let formatted = format!("\n[SYSTEM_NOTE]\n{}\n[/SYSTEM_NOTE]\n", fail_note);
                    if let Err(e) = storage
                        .pg_db()
                        .append_task_output_ex(&task_run_id, &formatted, false, false)
                        .await
                    {
                        warn!("Failed to persist generation-failed system note: {}", e);
                    }
                }

                // Queue as pending context for next user message
                session_manager.push_pending_context(&task_run_id, fail_note);
            }

            Ok(CommandResponse {
                success: response.success,
                message: response.error.clone(),
                data: Some(serde_json::json!({
                    "task_run_id": task_run_id,
                    "success": response.success,
                    "workflow": response.workflow,
                    "error": response.error,
                    "validation_errors": response.validation_errors,
                    "model_used": response.model_used,
                })),
            })
        }
        Err(e) => Ok(CommandResponse {
            success: false,
            message: Some(format!("Generation task failed: {}", e)),
            data: None,
        }),
    }
}

/// Promote a running AI session into an isolated git worktree (Phase 4).
///
/// The Tauri-facing sibling of `POST /sessions/{id}/promote-to-worktree`.
/// Both routes funnel through `crate::mcp::ai_session::promote_session_inner`
/// so behaviour stays in lockstep.
///
/// On success returns the new worktree's id, path, and branch name in `data`.
/// On failure returns `success: false` with the error message; the original
/// session is left re-registered in `SessionManager` so the chat UI keeps
/// working.
///
/// TODO(worktrees Phase 4 stretch): extend `create_ai_session` with
/// `start_in_worktree: Option<bool>` so a session can be born inside a
/// worktree instead of needing a separate promotion call.
#[tauri::command]
pub async fn promote_session_to_worktree(
    app_handle: tauri::AppHandle,
    task_run_id: String,
) -> Result<CommandResponse, String> {
    info!("promote_session_to_worktree: task_run_id={}", task_run_id);

    match crate::mcp::ai_session::promote_session_inner(&app_handle, &task_run_id).await {
        Ok(resp) => Ok(CommandResponse {
            success: true,
            message: Some(format!(
                "Session promoted to worktree {} (branch={})",
                resp.worktree_id, resp.branch_name
            )),
            data: Some(serde_json::json!({
                "task_run_id": task_run_id,
                "worktree_id": resp.worktree_id,
                "worktree_path": resp.worktree_path,
                "branch_name": resp.branch_name,
            })),
        }),
        Err((status, message)) => Ok(CommandResponse {
            success: false,
            message: Some(format!("[{}] {}", status.as_u16(), message)),
            data: None,
        }),
    }
}

/// Commit a running session's accumulated file-set to its cwd's current branch.
///
/// The Tauri-facing sibling of `POST /sessions/{id}/commit-progress`. Both
/// routes funnel through `crate::mcp::ai_session::commit_session_progress_inner`
/// so behaviour stays in lockstep.
///
/// Behaviour summary (full details in `commit_session_progress_inner`):
/// - The session must be live in this runner. cwd is the worktree path if the
///   session was promoted via `promote_session_to_worktree`, otherwise the
///   runner's repo root (so the commit lands on whatever branch the user
///   currently has checked out).
/// - The file-set comes from PG `session_touched_files` (populated by the
///   dispatcher for every Edit/Write tool call).
/// - Empty tracker → success with `commit_hash: null`. Files matching HEAD →
///   success with `commit_hash: null`. Anything else → success with the new
///   HEAD SHA. The tracker is cleared on success (or no-op); on failure it's
///   left so a retry can see the same file-set.
///
/// On success returns the new commit hash (or null), file count, branch
/// name, and the auto-generated commit message in `data`. On failure returns
/// `success: false` with the error message; no parent refresh is needed
/// because committing doesn't mutate session state the chat UI cares about.
#[tauri::command]
#[expect(
    clippy::string_slice,
    reason = "legacy str byte slice — migrate to str::get / char_indices / str_utils::truncate_str; plan 2026-09-14-runner-str-byte-slice-class-has-no-lint-gate"
)]
pub async fn commit_session_progress(
    app: tauri::AppHandle,
    task_run_id: String,
) -> Result<CommandResponse, String> {
    info!("commit_session_progress: task_run_id={}", task_run_id);

    match crate::mcp::ai_session::commit_session_progress_inner(&app, &task_run_id).await {
        Ok(resp) => Ok(CommandResponse {
            success: true,
            message: Some(match &resp.commit_hash {
                Some(hash) => format!(
                    "Committed {} file(s) to {} ({})",
                    resp.file_count,
                    resp.branch,
                    &hash[..hash.len().min(7)]
                ),
                None => format!(
                    "No changes to commit (tracked {} file(s) on {})",
                    resp.file_count, resp.branch
                ),
            }),
            data: Some(serde_json::json!({
                "task_run_id": task_run_id,
                "commit_hash": resp.commit_hash,
                "file_count": resp.file_count,
                "branch": resp.branch,
                "message": resp.message,
            })),
        }),
        Err((status, message)) => Ok(CommandResponse {
            success: false,
            message: Some(format!("[{}] {}", status.as_u16(), message)),
            data: None,
        }),
    }
}

/// Probe the per-session "ready-to-commit" state for the traffic-light UI.
///
/// Frontend equivalent of an HTTP GET — runs the §1 dirty-subset query against
/// the `session_touched_files` rows for `task_run_id` and returns a
/// `CommitState` describing whether the tracker is empty / clean / dirty /
/// mid-merge. Called by `useCommitState` on mount and on a 30 s interval per
/// tab.
///
/// Gated by the background-work verdict: the tracker read (no `git`) always
/// runs, and [`crate::mcp::ai_session::poll_commit_state`] decides whether the
/// `git` probe does. Under memory pressure the answer may be the last known
/// state with `stale: true`, or — with no recent one — `success: false`
/// (UNKNOWN), never a fresh-looking guess.
///
/// All errors collapse to `success: false` with the inner message in
/// `message`. The `data` field carries the `CommitState` JSON blob.
#[tauri::command]
pub async fn get_session_commit_state(
    app: tauri::AppHandle,
    task_run_id: String,
) -> Result<CommandResponse, String> {
    use crate::mcp::ai_session::{
        commit_state_poll_ctx, poll_commit_state, probe_commit_state, session_touched_files,
    };

    let failed = |msg: String| CommandResponse {
        success: false,
        message: Some(msg),
        data: None,
    };
    let files = match session_touched_files(&app, &task_run_id).await {
        Ok(files) => files,
        Err((_status, msg)) => return Ok(failed(msg)),
    };
    let verdict = crate::resource_guard::background_work_verdict();
    match poll_commit_state(
        &verdict,
        &commit_state_poll_ctx(),
        &task_run_id,
        files,
        crate::git_status_subset::now_ms(),
        probe_commit_state,
    )
    .await
    {
        Ok(state) => Ok(CommandResponse {
            success: true,
            message: state.stale.then(|| {
                "Last known commit state, not a fresh one — the probe was skipped under \
                 memory pressure."
                    .to_string()
            }),
            data: Some(serde_json::to_value(&state).unwrap_or_default()),
        }),
        Err(msg) => Ok(failed(msg)),
    }
}

/// One row of the file-ownership heatmap (Phase 3 of
/// `conflict-tooling-pauses-aligned-plan.md`).
///
/// Mirrors a single `project.session_touched_files` row, with `recorded_at`
/// flattened to epoch milliseconds so the frontend can compute decay
/// without a date-parsing detour.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TouchedFileRow {
    pub file_path: String,
    pub task_run_id: String,
    /// Epoch milliseconds (UTC).
    pub recorded_at_ms: u64,
}

/// Recent rows from `project.session_touched_files` for the file-ownership
/// heatmap panel.
///
/// Returns up to 5000 most-recent rows whose `recorded_at` falls inside the
/// last `window_secs` seconds. Rows are ordered most-recent first; the
/// frontend groups by `file_path`, computes contention (>1 distinct
/// `task_run_id` per file) and recency decay, and renders a sortable
/// table. See `src/components/terminal/FileOwnershipHeatmap.tsx`.
///
/// Implementation is a slim inline PG query — by design, mirroring the
/// vet-pass note in the plan ("Use `pg_db.pool().get()` for a connection").
/// The 5000-row safety cap keeps the panel tractable on heavy
/// multi-session days; the 30 s default window in the frontend keeps the
/// typical row count well below the cap.
#[tauri::command]
#[expect(
    clippy::disallowed_methods,
    reason = "legacy Row::get — migrate to try_get; dossier row-get-panic-kills-spawned-loop"
)]
pub async fn recent_session_touched_files(
    app_state: tauri::State<'_, StorageCompartment>,
    window_secs: u64,
) -> Result<Vec<TouchedFileRow>, String> {
    let conn = app_state
        .pg_db()
        .pool()
        .get()
        .await
        .map_err(|e| format!("PG pool error: {}", e))?;

    // tokio_postgres binds bigint as i64. Saturating cast guards against an
    // i64-overflowing `window_secs` (would only happen on caller error).
    let window_secs_i64: i64 = window_secs.try_into().unwrap_or(i64::MAX);

    let rows = conn
        .query(
            r#"SELECT file_path,
                      task_run_id,
                      (EXTRACT(EPOCH FROM recorded_at) * 1000)::bigint AS recorded_at_ms
               FROM project.session_touched_files
               WHERE recorded_at > NOW() - make_interval(secs => $1)
               ORDER BY recorded_at DESC
               LIMIT 5000"#,
            &[&window_secs_i64],
        )
        .await
        .map_err(|e| format!("PG recent_session_touched_files: {}", e))?;

    Ok(rows
        .iter()
        .map(|r| TouchedFileRow {
            file_path: r.get::<_, String>(0),
            task_run_id: r.get::<_, String>(1),
            // Saturating cast: `recorded_at_ms` is computed by PG as a
            // bigint; pre-1970 timestamps would be negative, but
            // `project.session_touched_files` is append-only with NOW() so
            // this is defensive only.
            recorded_at_ms: r.get::<_, i64>(2).max(0) as u64,
        })
        .collect())
}

/// Honest-label marker prepended to a SUMMARY-fallback replay so the
/// operator/agent knows the resume is LOSSY (the full on-disk transcript was
/// unavailable). The `{n}` is the actual number of conversation turns the
/// summary covers — see [`build_honest_summary_prompt`].
///
/// This is the UX honesty gate (Phase 3, plan
/// `2026-06-06-runner-dev-loop-and-restart-resilience`): we never silently
/// present a reconstructed-from-output_log summary as a complete resume.
fn honest_summary_marker(turns_covered: usize) -> String {
    format!(
        "[SYSTEM_NOTE] Resumed from the last {turns_covered} turns \
         (full transcript unavailable — earlier context may be missing).\n\n"
    )
}

/// Prepend [`honest_summary_marker`] to a `build_replay_prompt` summary so the
/// lossy nature of the resume is labelled. `turns_covered` is the count of
/// parsed turns the summary was built from.
fn build_honest_summary_prompt(replay_prompt: &str, turns_covered: usize) -> String {
    format!("{}{}", honest_summary_marker(turns_covered), replay_prompt)
}

/// Re-acquire the coord `kind=worktree` claim(s) for a resumed chat session and
/// restore its drained WIP state, BEFORE re-spawning the CLI.
///
/// Closes the P0c gap: the legacy resume path never re-`acquire`d the worktree
/// claim, orphaning it for the TTL (a peer could steal it). We derive the same
/// stable `agent_session_id` Phase 2's drain used
/// (`drain::stable_ai_session_id(task_run_id)`) as the claim owner token. The
/// re-acquire allocates a FRESH worktree (coord mints a new agent id, and the
/// `kind=worktree` claim is keyed on that worktree's path), so it takes a new
/// claim rather than renewing the original; the original's expires with its TTL.
///
/// Returns the effective working dir for the re-spawn (the worktree path when
/// re-acquire succeeded, else `None` → caller keeps the shared cwd); any
/// `[SYSTEM_NOTE]` strings to surface (peer-conflict / manual-WIP-recovery);
/// and the re-acquired `IsolatedEditContext` (`Some` only when re-acquire
/// succeeded). The caller MUST hand the context to the resumed
/// `ClaudeSession` (via `set_isolated_edit_ctx`) so the claim heartbeat lives
/// for the session's lifetime and the claim RELEASES (via the context's Drop)
/// when the session ends — NOT `mem::forget` it (that orphans the claim past
/// session end and blocks a peer from re-acquiring the worktree).
///
/// Graceful degrade (mirrors the launch path): worktree mode off / no persisted
/// worktree / acquire fails → returns `(None, notes, None)` and resume continues
/// in the shared checkout with no claim. A peer holding the claim under a
/// DIFFERENT owner is surfaced (note) and NOT clobbered — resume goes
/// read-mostly/shared.
async fn reacquire_and_restore_session_worktree(
    task_run_id: &str,
    pg: &Arc<crate::database::pg::PgDb>,
) -> (
    Option<String>,
    Vec<String>,
    Option<crate::agent_worktree::isolated_edit::IsolatedEditContext>,
    ClaimStatus,
    WipStatus,
) {
    use crate::agent_worktree::isolated_edit::{acquire, AcquireRequest};

    let mut notes: Vec<String> = Vec::new();

    // 1. Which repo(s)/worktree(s) was this session editing? Sourced from the
    //    persisted `project.worktrees` rows keyed by task_run_id (written by
    //    `promote_to_worktree`). No row → the session ran in the shared cwd;
    //    nothing session-scoped to re-acquire.
    let worktree_rows = match pg.get_worktrees_for_task_run(task_run_id).await {
        Ok(rows) => rows,
        Err(e) => {
            warn!(
                "AI session resume: worktree lookup failed for {} ({}); shared-checkout fallback",
                task_run_id, e
            );
            return (None, notes, None, ClaimStatus::None, WipStatus::None);
        }
    };
    if worktree_rows.is_empty() {
        return (None, notes, None, ClaimStatus::None, WipStatus::None);
    }

    // 2. Map each worktree's `repo_path` (the source checkout) back to a bare
    //    repo slug for the acquire facade. A slug we can't resolve is skipped
    //    (best-effort) rather than failing the whole resume.
    let mut repos: Vec<String> = Vec::new();
    for row in &worktree_rows {
        if let Some(slug) = crate::agent_worktree::canonical_paths::repo_slug_for_path(
            std::path::Path::new(&row.repo_path),
        ) {
            if !repos.contains(&slug) {
                repos.push(slug);
            }
        } else {
            warn!(
                "AI session resume: could not resolve repo slug for {} (worktree {}); skipping",
                row.repo_path, row.id
            );
        }
    }
    if repos.is_empty() {
        return (None, notes, None, ClaimStatus::None, WipStatus::None);
    }

    // 3. Re-acquire under the SAME stable agent_session_id the drain used, so
    //    the owner token (`<machine_id>:<agent_session_id>`) matches the
    //    original claim → idempotent renew within TTL / clean re-take after.
    let agent_session_id = crate::drain::stable_ai_session_id(task_run_id);
    let intent = format!("resume chat session {task_run_id}");
    // Plan 2026-10-10 D7 (narrowed by vet V5): every NON-PRIMARY repo the
    // session had its own worktree for is plausibly edited, so it is re-requested
    // as an edit sibling — otherwise a co-requested consumer that declares it
    // would have it redirected at the read-only sibling store on resume.
    let edit_siblings = crate::agent_worktree::edit_sibling::resume_edit_siblings(&repos);

    match acquire(AcquireRequest {
        repos: &repos,
        intent: Some(&intent),
        declared_overlap_paths: None,
        plan_id: None,
        phase: None,
        agent_session_id: Some(agent_session_id),
        spawn_tenant: None,
        shared_branch: crate::agent_worktree::SharedBranchPolicy::Honor,
        edit_siblings: &edit_siblings,
        // An interactive spawn has a user waiting: no retry budget.
        transport_retry: std::time::Duration::ZERO,
        continuation_gate_id: None,
    })
    .await
    {
        Ok(Some(ctx)) => {
            let workdir = ctx
                .worktrees
                .first()
                .map(|w| w.worktree_path.to_string_lossy().to_string());
            info!(
                "AI session resume: re-acquired worktree claim(s) for {} (repos={:?}, agent_session_id={})",
                task_run_id, repos, agent_session_id
            );

            // 4. Restore the drained WIP ref into each re-acquired worktree
            //    (Phase 2 wrote `refs/wip/<agent_session_id>` per worktree).
            //    `wip_status` is the WORST outcome across worktrees: a single
            //    not-clean apply degrades the whole session to KeptForManual
            //    (the honest banner state).
            let mut wip_status = WipStatus::None;
            for w in &ctx.worktrees {
                match crate::drain::restore_wip_ref(&w.worktree_path, &agent_session_id) {
                    Ok(outcome) if outcome.ref_existed && outcome.applied_clean => {
                        if wip_status == WipStatus::None {
                            wip_status = WipStatus::Restored;
                        }
                        info!(
                            "AI session resume: restored WIP {} into {} (ref deleted={})",
                            outcome.ref_name,
                            w.worktree_path.display(),
                            outcome.ref_deleted
                        );
                    }
                    Ok(outcome) if outcome.ref_existed => {
                        // Apply was not clean — ref kept; surface for manual apply.
                        wip_status = WipStatus::KeptForManual;
                        notes.push(format!(
                            "[SYSTEM_NOTE] Uncommitted work from before the restart could not be \
                             applied cleanly in {}. It is preserved at `{}` — run \
                             `git -C {} stash apply {}` to recover it manually.",
                            w.repo,
                            outcome.ref_name,
                            w.worktree_path.display(),
                            outcome.ref_name
                        ));
                        warn!(
                            "AI session resume: WIP {} did not apply cleanly into {}; kept for manual recovery",
                            outcome.ref_name,
                            w.worktree_path.display()
                        );
                    }
                    Ok(_) => { /* no ref captured — clean drain or clean tree */ }
                    Err(e) => {
                        warn!(
                            "AI session resume: WIP restore probe failed in {}: {}",
                            w.worktree_path.display(),
                            e
                        );
                    }
                }
            }

            // The IsolatedEditContext owns the claim heartbeat. Hand it BACK
            // to the caller, which parks it on the resumed `ClaudeSession`
            // (`set_isolated_edit_ctx`) so the heartbeat lives for the
            // session's lifetime AND the claim RELEASES (via the context's
            // Drop) when the session ends. We must NOT `mem::forget` it: that
            // would keep the heartbeat alive until process exit and never
            // release the claim, blocking a peer from re-acquiring the
            // worktree after this session dies.
            (
                workdir,
                notes,
                Some(ctx),
                ClaimStatus::Reacquired,
                wip_status,
            )
        }
        Ok(None) => {
            // Worktree mode off — shared-checkout fallback, no claim.
            (None, notes, None, ClaimStatus::None, WipStatus::None)
        }
        Err(e) => {
            // A `ClaimConflict` (peer holds it under a different owner) or any
            // other allocate error → DO NOT clobber. Surface + degrade to the
            // shared checkout in read-mostly mode. A genuine peer-conflict is
            // classified distinctly (PeerConflict) so the banner can be HONEST
            // that another agent now holds the worktree, vs a generic transport
            // failure (Degraded).
            let is_peer_conflict =
                matches!(e, crate::agent_worktree::AllocateError::ClaimConflict(_));
            let msg = e.to_string();
            warn!(
                "AI session resume: worktree re-acquire for {} failed ({}); \
                 resuming in shared/read-mostly mode without a claim",
                task_run_id, msg
            );
            notes.push(format!(
                "[SYSTEM_NOTE] Could not re-acquire the isolated worktree for this session after \
                 the restart ({msg}). Another agent may now hold it — resuming in shared, \
                 read-mostly mode. Re-check ownership before making edits."
            ));
            let claim_status = if is_peer_conflict {
                ClaimStatus::PeerConflict
            } else {
                ClaimStatus::Degraded
            };
            (None, notes, None, claim_status, WipStatus::None)
        }
    }
}

/// The door name the AI-session resume's removal logs and reports under.
const RESUME_DOOR: &str = "AI session resume";

/// A resumed session's spawn that failed inside the blocking closure: the
/// failure text, whether a child may have run in the tree, and the
/// re-acquired context, handed back so the failure arm can give it to the
/// remover instead of dropping it unreported inside the closure.
///
/// It does not say whether a live session still holds the task run id, because
/// the failing site cannot tell: a refused registration usually means ANOTHER
/// session holds the id (a poisoned session table means none does), and a
/// failed initial prompt means THIS attempt's session does.
/// [`settle_resume_spawn`] asks the `SessionManager` after the closure has
/// returned and this attempt's own session, if it was never registered, has
/// been dropped.
struct ResumeSpawnFailure {
    message: String,
    child_started: bool,
    /// Boxed: the context is large and rides only the failure arm.
    ctx: Option<Box<crate::agent_worktree::isolated_edit::IsolatedEditContext>>,
}

/// A resume refused BEFORE any spawn was attempted: no child ran in the
/// re-acquired tree, so it is handed to `remove` with `child_started = false`
/// (the remover still keeps a tree a restored WIP made dirty). `None` — no
/// worktree was re-acquired — hands nothing over.
fn abandon_before_resume_spawn(
    ctx: Option<crate::agent_worktree::isolated_edit::IsolatedEditContext>,
    reason: &str,
    remove: impl FnOnce(crate::agent_worktree::isolated_edit::IsolatedEditContext, bool, &str),
) {
    if let Some(ctx) = ctx {
        remove(ctx, false, reason);
    }
}

/// Settle a resumed session's blocking spawn (plan
/// `2026-11-08-a-spawn-refused-after-its-worktree-allocation-leaves-the-tree-on-disk`,
/// Phase 3): a spawn failure hands the context it carries to `remove` with its
/// `child_started`; a join error (a panic, possibly after the CLI went live)
/// hands nothing over. The answer keeps the shape the resume loop matches on.
///
/// A session that came up is a run: `is_up` opens it
/// (`AiCoordRegistrar::open_launched_run`). So is one whose initial prompt failed
/// while it goes on running.
///
/// It also ends the coord registration the session got before its spawn, through
/// `end_registration`, after EVERY failure (a refused spawn, including one
/// refused after its CLI started; a failed registration or initial prompt; a
/// join error, where the task panicked and how far it got is unknown) unless
/// `holds_live_session` says a live session holds the task run id. The id keys
/// the run and the registration, so that session owns them: its own close ends
/// them (and its process exit ends the run), and ending them here would leave
/// it running with neither. A resume whose initial prompt failed holds the id
/// itself; a resume refused because another session already held it does not,
/// and the session that did keeps it. The predicate is asked only on a failure,
/// once the attempt's own unregistered session has been dropped (which closes
/// it).
///
/// `remove`, `holds_live_session`, `is_up` and `end_registration` are the seams
/// the tests drive; the resume passes `IsolatedEditContext::remove_unspawned`,
/// `SessionManager::holds_live_session`, `AiCoordRegistrar::open_launched_run` and
/// [`end_registration_of_failed_resume`].
fn settle_resume_spawn(
    joined: Result<Result<(), ResumeSpawnFailure>, tokio::task::JoinError>,
    remove: impl FnOnce(crate::agent_worktree::isolated_edit::IsolatedEditContext, bool, &str),
    holds_live_session: impl FnOnce() -> bool,
    is_up: impl FnOnce(),
    end_registration: impl FnOnce(),
) -> Result<Result<(), String>, tokio::task::JoinError> {
    match joined {
        Ok(Ok(())) => {
            is_up();
            Ok(Ok(()))
        }
        Ok(Err(failure)) => {
            if let Some(ctx) = failure.ctx {
                remove(*ctx, failure.child_started, &failure.message);
            }
            if holds_live_session() {
                is_up();
            } else {
                end_registration();
            }
            Ok(Err(failure.message))
        }
        Err(join) => {
            if holds_live_session() {
                is_up();
            } else {
                end_registration();
            }
            Err(join)
        }
    }
}

/// Resume interrupted AI sessions on startup.
///
/// Queries for task runs with status='running' and workflow_type='chat'
/// owned by this runner instance, reconstructs the conversation from the
/// persisted `[USER_MESSAGE]` / `[AI_RESPONSE]` / `[SYSTEM_NOTE]` blocks in
/// `output_log`, builds a replay prompt, spawns a fresh Claude CLI session
/// for each, sends the replay prompt as the initial turn, and re-registers
/// the session in `SessionManager` under the original `task_run_id`.
///
/// Each session is handled independently — one failing row never blocks the
/// others and never panics startup. Rows that cannot be resumed (no output
/// log, unparseable conversation, spawn failure, `auto_continue=false`) are
/// marked failed in PG with a `resume_failed:` error message so the sidebar
/// reflects reality rather than showing a phantom "running" state.
///
/// `crash_recovery` is the boot classification from the on-disk shutdown
/// marker (see `session::shutdown_marker`): `true` when the previous shutdown
/// was NOT clean. It is threaded onto the returned [`SessionRecoverySummary`]
/// so the caller can emit a single `session-recovery-summary` event and the
/// frontend can choose a prominent (crash) vs quiet (planned) banner.
///
/// Returns a [`SessionRecoverySummary`] carrying the resumed count, the
/// crash-vs-planned flag, and a per-session honesty breakdown (resume
/// fidelity + claim status + WIP status).
pub async fn resume_ai_sessions(
    session_manager: Arc<SessionManager>,
    app_handle: tauri::AppHandle,
    crash_recovery: bool,
) -> SessionRecoverySummary {
    use crate::claude_session::resume::{build_replay_prompt, parse_conversation};
    use crate::claude_session::ClaudeSession;

    // An empty summary carries only the boot classification — used for every
    // early exit (no sessions / not-yet-ready) so the caller still learns
    // whether this was a crash boot.
    let empty_summary = || SessionRecoverySummary {
        crash_recovery,
        resumed_count: 0,
        sessions: Vec::new(),
        deferred_by_drain: None,
    };

    // Coord's device drain (plan `2026-09-13-drained-runner-never-reaches-idle`,
    // D3): a boot resume is autonomous. Checked before the first query, so a
    // deferral neither resumes a session nor marks one failed — the rows stay
    // `running`, and the boot task waits for the drain to lift and calls this
    // again.
    if let crate::coord_drain_state::DrainGate::Defer { reason, .. } =
        crate::coord_drain_state::drain_gate_for_work(
            crate::coord_drain_state::SpawnOrigin::BootResume,
            "boot_resume:ai_sessions",
        )
    {
        warn!("AI session resume: deferred — {reason}");
        return SessionRecoverySummary {
            deferred_by_drain: Some(reason),
            ..empty_summary()
        };
    }

    // Grab AppState from Tauri's managed state — same pattern other resume
    // paths use. If unavailable we're being invoked before setup completes;
    // there's nothing to resume in that case.
    let app_state: Arc<AppState> = match app_handle.try_state::<Arc<AppState>>() {
        Some(s) => s.inner().clone(),
        None => {
            warn!("AI session resume: AppState not yet available; skipping");
            return empty_summary();
        }
    };

    // Session-automation Phase 0 (R2) — the coord registrar (managed Tauri
    // state). Resolved here (not injected) because this fn is called internally
    // with bare args. `None` only before `.setup()` finished managing it, in
    // which case resume simply doesn't register (best-effort).
    let ai_coord_registrar = app_handle
        .try_state::<Arc<crate::claude_session::coord_register::AiCoordRegistrar>>()
        .map(|s| s.inner().clone());

    let my_port = app_state
        .api_port
        .load(std::sync::atomic::Ordering::Relaxed);
    if my_port == 0 {
        warn!("AI session resume: api_port not set yet; skipping");
        return empty_summary();
    }

    let pg = app_state.pg_db.clone();

    let rows = match pg.get_resumable_chat_sessions_for_runner(my_port).await {
        Ok(rows) => rows,
        Err(e) => {
            error!("AI session resume: failed to query resumable chats: {}", e);
            return empty_summary();
        }
    };

    if rows.is_empty() {
        info!("AI session resume: no resumable chat sessions found");
        return empty_summary();
    }

    info!(
        "AI session resume: found {} candidate chat session(s)",
        rows.len()
    );

    let mark_failed = |id: String, reason: String, pg: Arc<crate::database::pg::PgDb>| async move {
        let msg = format!("resume_failed: {}", reason);
        if let Err(e) = pg.fail_task_run(&id, &msg).await {
            warn!("Failed to mark chat session {} as failed: {}", id, e);
        }
    };

    let mut resumed: u32 = 0;
    let mut outcomes: Vec<SessionRecoveryOutcome> = Vec::new();

    for (task_run_id, task_name, auto_continue) in rows {
        if !auto_continue {
            info!(
                "AI session resume: skipping {} (auto_continue disabled)",
                task_run_id
            );
            continue;
        }

        // Load the full task run (including output_log — the lightweight
        // chat-sessions query doesn't carry it).
        let full = match pg.get_task_run(&task_run_id).await {
            Ok(Some(tr)) => tr,
            Ok(None) => {
                warn!("AI session resume: task run {} vanished", task_run_id);
                continue;
            }
            Err(e) => {
                warn!(
                    "AI session resume: failed to load task run {}: {}",
                    task_run_id, e
                );
                continue;
            }
        };

        if full.output_log.trim().is_empty() {
            info!(
                "AI session resume: {} has no conversation history, marking failed",
                task_run_id
            );
            mark_failed(
                task_run_id.clone(),
                "no conversation history".to_string(),
                pg.clone(),
            )
            .await;
            continue;
        }

        let turns = parse_conversation(&full.output_log);
        if turns.is_empty() {
            info!(
                "AI session resume: {} has no parseable turns, marking failed",
                task_run_id
            );
            mark_failed(
                task_run_id.clone(),
                "could not parse conversation".to_string(),
                pg.clone(),
            )
            .await;
            continue;
        }

        // ── (A) Re-acquire the worktree claim + (C) restore drained WIP ────
        // Closes the P0c gap. Runs in the async context (PG + coord I/O).
        // Returns the worktree path to re-spawn into (when re-acquire
        // succeeded) plus any operator-facing notes (peer-conflict / manual
        // WIP recovery). Graceful-degrades to the shared cwd on any failure.
        let (workdir_override, system_notes, reacquired_ctx, claim_status, wip_status) =
            reacquire_and_restore_session_worktree(&task_run_id, &pg).await;

        // Effective working dir: the re-acquired worktree, else the dedicated
        // relay-chat workdir this task run originally spawned in (its presence
        // on disk is the marker — see `backend_relay::relay_session_workdir`),
        // else the shared cwd. Restoring the relay workdir is what keeps the
        // transcript-keyed `--resume` lossless AND keeps the session's coord
        // digital-twin tools: re-provision coord-mcp there (re-mint evicts the
        // stale nonce and rewrites `.mcp.json` for the respawned CLI).
        //
        // A `match` rather than `unwrap_or_else`: the provisioning pass blocks
        // (secure-store read, keychain fallback), so it runs on the blocking
        // pool and is awaited, which a closure cannot do.
        let working_dir = match workdir_override.clone() {
            Some(dir) => dir,
            None => match crate::mcp::backend_relay::existing_relay_session_workdir(&task_run_id) {
                Some(relay_dir) => {
                    crate::coord_mcp::provision_coord_mcp_for_session_off_worker(
                        &relay_dir,
                        Some(my_port),
                        None,
                    )
                    .await;
                    relay_dir
                }
                None => std::env::current_dir()
                    .map(|p| p.to_string_lossy().to_string())
                    .unwrap_or_else(|_| ".".to_string()),
            },
        };

        // ── (B) Prefer lossless `--resume`; honestly label the summary ─────
        // The chat path pins the CLI session id to the task_run_id, so an
        // on-disk transcript at `<cfg>/projects/<encoded(cwd)>/<id>.jsonl`
        // means we can resume losslessly via `--resume` and SKIP the lossy
        // output_log summary entirely. Only when no transcript exists do we
        // fall back to `build_replay_prompt` — and we LABEL it honestly so the
        // operator/agent knows earlier context may be missing.
        //
        // A `--resume` finds its conversation only under the account that
        // wrote it, so the resumed session runs under THAT account (pinned),
        // or under the ambient default when that is where the transcript is —
        // never a fresh pick, which would usually land on another account and
        // find nothing. A transcript whose account cannot authenticate is
        // treated as not resumable, so the replay summary is sent instead.
        // Every discovered config dir (multi-account) plus the effective dir
        // for the active account is searched.
        let (can_full_resume, resume_account, resume_inherit_ambient) = {
            // Blocking (a config-dir sweep, canonicalize, credential reads and,
            // on macOS, the `security` subprocess): off the async worker.
            let probe_dir = working_dir.clone();
            let probe_id = task_run_id.clone();
            let decision = spawn_blocking_tracked(move || {
                let cli = crate::settings::get_ai_settings().claude_cli;
                // The dir a no-choice spawn would run under, never the shared
                // resolved dir a sibling's pick may have just rewritten.
                let (effective_config_dir, _config_dir_source) =
                    crate::ai_provider::get_effective_config_dir_for(&cli, None);
                crate::terminal::transcript::resume_account_on_this_machine(
                    effective_config_dir.as_deref(),
                    &probe_dir,
                    &probe_id,
                    &cli,
                )
            })
            .await
            .unwrap_or_else(|e| {
                crate::terminal::transcript::ResumeAccount::NotResumable {
                    reason: format!("the resume-account probe task failed: {e}"),
                }
            });
            match decision.into_session_account() {
                Ok((account, inherit_ambient)) => (true, account, inherit_ambient),
                Err(reason) => {
                    info!(
                        "AI session resume: {} cannot resume losslessly ({}) — using the replay summary",
                        task_run_id, reason
                    );
                    (false, None, false)
                }
            }
        };

        // The replay prompt is only used on the summary fallback. When we have
        // a full transcript we send NO initial prompt (the --resume restores
        // the real conversation; injecting a summary would be redundant +
        // lossy). `notes_prefix` carries any worktree SYSTEM_NOTEs onto
        // whichever initial turn we DO send.
        let notes_prefix = if system_notes.is_empty() {
            String::new()
        } else {
            format!("{}\n\n", system_notes.join("\n\n"))
        };

        let initial_prompt: Option<String> = if can_full_resume {
            info!(
                "AI session resume: {} has an on-disk transcript — resuming losslessly via --resume",
                task_run_id
            );
            // Even on a lossless resume, surface worktree notes (if any) as a
            // standalone initial turn so the operator sees the conflict/WIP
            // status. No notes → no initial prompt at all.
            if notes_prefix.is_empty() {
                None
            } else {
                Some(notes_prefix.trim_end().to_string())
            }
        } else {
            let replay_prompt = build_replay_prompt(&turns, None);
            if replay_prompt.is_empty() {
                // Refused before any spawn: no child ran in the re-acquired
                // tree, so it is handed to the remover (removed only when it
                // proves it holds nothing — a restored WIP keeps it) and the
                // allocation reported, instead of dropping it on disk (plan
                // `2026-11-08-a-spawn-refused-after-its-worktree-allocation-leaves-the-tree-on-disk`,
                // Phase 3).
                abandon_before_resume_spawn(
                    reacquired_ctx,
                    "empty replay prompt",
                    |ctx, child_started, reason| {
                        ctx.remove_unspawned(RESUME_DOOR, child_started, reason)
                    },
                );
                mark_failed(
                    task_run_id.clone(),
                    "empty replay prompt".to_string(),
                    pg.clone(),
                )
                .await;
                continue;
            }
            // Honesty gate: label the lossy summary with the turn count it
            // covers, prefixed by any worktree notes.
            Some(format!(
                "{}{}",
                notes_prefix,
                build_honest_summary_prompt(&replay_prompt, turns.len())
            ))
        };

        // Capture the per-session honesty signals BEFORE the spawn closure
        // moves/consumes the locals. `fidelity` is lossless iff we resumed from
        // an on-disk transcript; otherwise it's the lossy summary, and
        // `turns_covered` records how many turns that summary spans.
        let fidelity = if can_full_resume {
            ResumeFidelity::Lossless
        } else {
            ResumeFidelity::Summary
        };
        let turns_covered = if can_full_resume { 0 } else { turns.len() };
        let outcome_title = task_name.clone();

        // Spawn the Claude CLI session on a blocking thread — ClaudeSession::spawn
        // blocks waiting for the init handshake. This mirrors create_ai_session.
        let sm = session_manager.clone();
        let handle = app_handle.clone();
        let trid = task_run_id.clone();
        let name_for_ctx = task_name.clone();
        let initial_for_spawn = initial_prompt;
        let working_dir_for_spawn = working_dir;
        let resume_from_transcript = can_full_resume;
        // The re-acquired claim context (Some only when re-acquire succeeded).
        // Moved into the spawn closure and parked on the resumed session AFTER
        // register, so its Drop releases the claim when the session ends.
        let reacquired_ctx_for_spawn = reacquired_ctx;

        // R2 — re-register the resumed session with coord BEFORE spawn (the R6
        // idempotency guard makes the later post-spawn register a no-op), so
        // the minted coord session id can seed the Phase-1b agent_logs emitter
        // the spawn's stdout/waiter threads consume. `None` registrar → no id.
        // The tenant follows the workspace + repo it re-spawns into (plan
        // 2026-09-20 Phase 5).
        let coord_session_id = match ai_coord_registrar.as_ref() {
            Some(reg) => {
                reg.register_session_in(
                    &task_run_id,
                    &task_name,
                    None,
                    Some(std::path::Path::new(&working_dir_for_spawn)),
                )
                .await
            }
            None => None,
        };
        // Phase 1b/1c emitter — `None` (default) unless the
        // `QONTINUI_AGENT_LOGS_FROM_SESSIONS` gate is ON and the id resolved.
        let agent_log_emitter = coord_session_id
            .and_then(crate::claude_session::coord_register::AgentLogEmitter::start);

        let joined = spawn_blocking_tracked(move || -> Result<(), ResumeSpawnFailure> {
            let mut session_ctx = AiSessionContext::for_session(&trid, &name_for_ctx);
            // A lossless resume runs under the transcript's account (see (B)).
            session_ctx.account = resume_account;
            session_ctx.inherit_ambient_account = resume_inherit_ambient;

            // Pin/resume the CLI session id to the task_run_id. `is_resume` is
            // true ONLY when an on-disk transcript exists (→ `--resume`); else
            // we still `--session-id`-pin so a SUBSEQUENT restart can resume
            // losslessly from the transcript this launch creates.
            let cli_session_ctx = crate::claude_session::runner::CliSessionContext {
                cli_session_id: trid.clone(),
                is_resume: resume_from_transcript,
            };

            let session = ClaudeSession::spawn(
                &working_dir_for_spawn,
                &trid,
                &handle,
                Some(session_ctx),
                None, // finding_ctx
                None, // progress_ctx
                None, // pid_tracker
                None, // model_override
                None, // worktree
                None, // tool_policy
                Some(&cli_session_ctx),
                agent_log_emitter, // Phase 1b/1c agent_logs emitter (None unless gated)
                // Autonomous / chat spawn: never prompts (plan 2026-09-20 Phase 9).
                crate::session::launch_spec::PermissionMode::BypassPermissions,
            );
            // Every failure from here on hands the re-acquired context back.
            // `ClaudeSession::spawn`'s typed failure says which side of the CLI
            // process it came from, so a pre-child refusal there lets the
            // remover take a fresh, empty tree back; register / the initial
            // prompt run against a live CLI, so those keep it (report only).
            let session = match session {
                Ok(session) => Arc::new(session),
                Err(e) => {
                    // door-scan: keep(handed-back) the failure carries the context to settle_resume_spawn
                    return Err(ResumeSpawnFailure {
                        message: format!("spawn failed: {}", e.message),
                        child_started: e.child_started,
                        ctx: reacquired_ctx_for_spawn.map(Box::new),
                    });
                }
            };

            if let Err(e) = sm.register(&trid, session.clone()) {
                // door-scan: keep(handed-back) the failure carries the context to settle_resume_spawn
                return Err(ResumeSpawnFailure {
                    message: format!("register failed: {}", e),
                    child_started: true,
                    // `register` fails when a session already holds this id
                    // (or its table is poisoned). This attempt's own session
                    // is dropped when the closure returns, which closes it;
                    // `settle_resume_spawn` then asks whether another session
                    // holds the id.
                    ctx: reacquired_ctx_for_spawn.map(Box::new),
                });
            }

            // Park the re-acquired worktree claim on the now-registered
            // session so the heartbeat lives for its lifetime and the claim
            // RELEASES (via the context's Drop) when the session closes — the
            // P3 fix for the `mem::forget` leak that orphaned the claim past
            // session end. `None` (worktree mode off / shared-checkout
            // fallback / peer-conflict degrade) is a no-op.
            if let Some(ctx) = reacquired_ctx_for_spawn {
                session.set_isolated_edit_ctx(ctx);
            }

            // Send an initial turn ONLY when we have something to say:
            //   - summary fallback → the honest-labelled replay summary, or
            //   - lossless resume  → just the worktree SYSTEM_NOTEs (if any).
            // `send_initial_prompt` requires Ready state (spawn just
            // established it), writes to stdin, transitions to Processing, and
            // crucially does NOT set `user_has_interacted` — so the next real
            // user message still triggers the first-interaction context-switch
            // note. It does not append to output_log, so the next restart's
            // replay won't double-count.
            if let Some(prompt) = initial_for_spawn.as_deref() {
                if let Err(e) = session.send_initial_prompt(prompt) {
                    // door-scan: keep(handed-back) the failure carries the context to settle_resume_spawn
                    return Err(ResumeSpawnFailure {
                        message: format!("send_initial_prompt failed: {}", e),
                        child_started: true,
                        // Registered above and still running, so the
                        // `SessionManager` holds it and `settle_resume_spawn`
                        // finds it there. Parked above; taken back so the
                        // remover reports it.
                        ctx: session.take_isolated_edit_ctx().map(Box::new),
                    });
                }
            }

            // Emit the state event with resumed=true so the frontend can
            // surface a one-time "resumed" badge/toast.
            emit_session_state_ex(&handle, &trid, session.session_id(), session.state(), true);

            Ok(())
        })
        .await;
        let spawn_result = settle_resume_spawn(
            joined,
            |ctx, child_started, message| ctx.remove_unspawned(RESUME_DOOR, child_started, message),
            || {
                let held = session_manager.holds_live_session(&task_run_id);
                if held {
                    info!(
                        "AI session resume: a live session holds {}, so the failed resume leaves \
                         its registration and run to that session",
                        task_run_id
                    );
                }
                held
            },
            || {
                // Run ledger facts: a boot-time resume of an AI session, a new
                // run of the same session id.
                if let Some(registrar) = ai_coord_registrar.as_deref() {
                    registrar.open_launched_run(
                        &task_run_id,
                        crate::session::run_record_emitter::SpawnFacts::new(
                            crate::coord_drain_state::SpawnOrigin::BootResume,
                        ),
                        || session_manager.holds_live_session(&task_run_id),
                    );
                }
            },
            // `register_session_in` ran before the spawn: a resume that did not
            // come up, and that no live session holds the id for, must not leave
            // that registration behind.
            || end_registration_of_failed_resume(ai_coord_registrar.as_deref(), &task_run_id),
        );

        // Best-effort emergent-task row for the resumed session (deconflicter
        // attaches to the assigned_session_id). Identical pattern to
        // create_ai_session above; the partial unique index makes it a no-op
        // if a row already exists from a prior boot. See plan §4.3.
        if let Ok(Ok(())) = &spawn_result {
            if let Err(e) = pg
                .create_emergent_task(&task_run_id, "in_progress", "session_emergent", None)
                .await
            {
                warn!(
                    "AI session resume: create_emergent_task failed for {}: {}",
                    task_run_id, e
                );
            }
            // NOTE: coord.sessions re-registration already happened above
            // (pre-spawn, to seed the agent_logs emitter); R6 idempotency makes
            // a re-register here unnecessary.
        }

        match spawn_result {
            Ok(Ok(())) => {
                info!(
                    "AI session resume: resumed {} (fidelity={:?} claim={:?} wip={:?})",
                    task_run_id, fidelity, claim_status, wip_status
                );
                resumed += 1;
                outcomes.push(SessionRecoveryOutcome {
                    task_run_id: task_run_id.clone(),
                    title: outcome_title,
                    fidelity,
                    turns_covered,
                    claim_status,
                    wip_status,
                });
            }
            Ok(Err(e)) => {
                warn!("AI session resume: {} failed: {}", task_run_id, e);
                mark_failed(task_run_id.clone(), e, pg.clone()).await;
            }
            Err(join_err) => {
                warn!(
                    "AI session resume: spawn task for {} panicked: {}",
                    task_run_id, join_err
                );
                mark_failed(
                    task_run_id.clone(),
                    format!("spawn task panicked: {}", join_err),
                    pg.clone(),
                )
                .await;
            }
        }
    }

    SessionRecoverySummary {
        deferred_by_drain: None,
        crash_recovery,
        resumed_count: resumed,
        sessions: outcomes,
    }
}

/// Tries both the cached external app specs and the runner's own specs.
/// Returns a JSON string of whatever specs are available, or an empty message.
pub(crate) async fn fetch_existing_specs(app_state: &AppState) -> String {
    let client = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(3))
        .build()
        .unwrap_or_default();

    let mut specs_parts: Vec<String> = Vec::new();

    let self_base = crate::mcp::types::get_self_base_url(app_state);

    // Fetch cached external app specs — separate architecture specs from page specs
    match client
        .get(format!("{}/ui-bridge/sdk/cached-specs", self_base))
        .send()
        .await
    {
        Ok(resp) if resp.status().is_success() => {
            if let Ok(body) = resp.text().await {
                if body.len() > 5 {
                    // Parse the response to separate architecture specs from page specs
                    if let Ok(parsed) = serde_json::from_str::<serde_json::Value>(&body) {
                        let specs_array = parsed
                            .get("data")
                            .and_then(|d| d.as_array())
                            .or_else(|| parsed.as_array());

                        if let Some(specs) = specs_array {
                            let mut arch_parts: Vec<String> = Vec::new();
                            let mut page_specs: Vec<&serde_json::Value> = Vec::new();

                            for spec in specs {
                                let spec_json_str = spec.get("spec_json").and_then(|v| v.as_str());
                                let is_arch = spec_json_str
                                    .map(crate::spec_utils::is_architecture_spec_str)
                                    .unwrap_or(false);

                                if is_arch {
                                    if let Some(s) = spec_json_str {
                                        if let Ok(parsed_spec) =
                                            serde_json::from_str::<serde_json::Value>(s)
                                        {
                                            let project_name = spec
                                                .get("app_name")
                                                .and_then(|v| v.as_str())
                                                .unwrap_or("unknown");
                                            arch_parts.push(
                                                crate::spec_utils::format_architecture_markdown(
                                                    &parsed_spec,
                                                    project_name,
                                                ),
                                            );
                                        }
                                    }
                                } else {
                                    page_specs.push(spec);
                                }
                            }

                            // Add architecture specs section
                            if !arch_parts.is_empty() {
                                specs_parts.push(format!(
                                    "### Project Architecture\n\n{}",
                                    arch_parts.join("\n")
                                ));
                            }

                            // Add page specs section (re-serialize only the page specs)
                            if !page_specs.is_empty() {
                                if let Ok(page_json) = serde_json::to_string_pretty(&page_specs) {
                                    specs_parts
                                        .push(format!("### External App Specs\n{}", page_json));
                                }
                            }
                        }
                    } else {
                        // Fallback: couldn't parse, use raw body
                        specs_parts.push(format!("### External App Specs\n{}", body));
                    }
                }
            }
        }
        _ => {
            info!("No cached external app specs available");
        }
    }

    // Fetch runner's own page specs
    match client
        .get(format!("{}/ui-bridge/control/specs", self_base))
        .send()
        .await
    {
        Ok(resp) if resp.status().is_success() => {
            if let Ok(body) = resp.text().await {
                if body.len() > 5 {
                    specs_parts.push(format!("### Runner Page Specs\n{}", body));
                }
            }
        }
        _ => {
            info!("No runner page specs available");
        }
    }

    if specs_parts.is_empty() {
        "No existing specs found".to_string()
    } else {
        specs_parts.join("\n\n")
    }
}

/// Build enriched inline context for spec-aware workflow generation.
///
/// Combines the plan text with spec generation instructions and any
/// existing specs so the AI can create/update page specs alongside
/// the workflow.
pub(crate) fn build_spec_aware_context(plan_text: &str, existing_specs: &str) -> String {
    format!(
        r#"The following AI plan message describes what should be built. Generate a workflow
that implements this plan, including creating or updating semantic page specs.

## Plan
{plan_text}

## Semantic Page Spec Generation

When the plan describes creating NEW pages:
- Generate a `.spec.uibridge.json` file for each new page as part of the agentic steps
- Use the plan's description to define semantic spec groups (what the page SHOULD do)
- Wire individual UI elements with element-presence assertions using the SDK's auto-generated semantic IDs
- Include form-validation, state-consistency, and accessibility assertions
- Set `source: "ai-generated"` on all assertion groups

When the plan describes MODIFYING existing pages:
- The existing specs are provided below — update them to reflect the planned changes
- Add new assertions for new functionality, update existing ones for changed behavior

### Spec File Format

Each `.spec.uibridge.json` file follows this structure:
```json
{{
  "version": "1.0",
  "description": "Page description",
  "groups": [
    {{
      "id": "group-id",
      "name": "Group Name",
      "description": "What this group verifies",
      "category": "ui-elements",
      "source": "ai-generated",
      "assertions": [
        {{
          "id": "assert-id",
          "description": "What this assertion checks",
          "category": "element-presence",
          "severity": "critical",
          "enabled": true,
          "target": {{
            "type": "search",
            "criteria": {{ "role": "button", "textContent": "Submit" }}
          }},
          "assertionType": "exists"
        }}
      ]
    }}
  ],
  "metadata": {{
    "component": "ComponentName",
    "pageUrl": "/page-path",
    "tags": ["generated"]
  }}
}}
```

### Available Assertion Types
- `exists` / `notExists` — element presence or absence
- `visible` / `hidden` — element visibility
- `enabled` / `disabled` — interactive element state
- `focused` — keyboard focus
- `checked` / `unchecked` — checkbox/radio state
- `hasText` / `containsText` — exact or partial text match
- `hasValue` — form input value
- `count` — number of matching elements
- `attribute` — element attribute value
- `hasClass` — CSS class presence
- `cssProperty` — computed CSS property

### Severity Levels
- `critical` — core functionality that must work
- `warning` — important features
- `info` — nice-to-have checks

### Target Types
**Search target** (preferred — finds elements by semantic criteria):
```json
{{ "type": "search", "criteria": {{ "role": "button", "textContent": "Save" }} }}
```

**Element ID target** (use when element ID is known):
```json
{{ "type": "elementId", "elementId": "settings-dark-mode-toggle" }}
```

### Implementation Guidelines
- The SDK's AutoRegisterProvider automatically assigns stable semantic IDs to interactive elements
- Create verification steps that load and run the generated specs
- Group assertions semantically (e.g., "form-elements", "navigation", "state-management")

### Existing Specs
{existing_specs}
"#
    )
}

pub fn plugin() -> TauriPlugin<tauri::Wry> {
    PluginBuilder::<tauri::Wry>::new("qontinui_ai_session")
        .invoke_handler(tauri::generate_handler![
            list_ai_sessions,
            send_user_message,
            interrupt_ai_session,
            get_ai_session_state,
            create_ai_session,
            close_ai_session,
            rename_ai_session,
            get_ai_output,
            generate_workflow_from_session,
            promote_session_to_worktree,
            commit_session_progress,
            recent_session_touched_files,
        ])
        .build()
}

#[cfg(test)]
mod resume_tests {
    use super::*;

    #[test]
    fn honest_marker_reports_actual_turn_count() {
        let marker = honest_summary_marker(7);
        assert!(marker.starts_with("[SYSTEM_NOTE]"));
        assert!(
            marker.contains("last 7 turns"),
            "marker must state the actual N turns it covers: {marker}"
        );
        assert!(
            marker.contains("full transcript unavailable"),
            "marker must flag the resume as lossy: {marker}"
        );
    }

    #[test]
    fn summary_fallback_is_labelled_with_n() {
        // The summary path (no on-disk transcript) prepends the honest marker
        // to the replay prompt, with N = number of turns covered.
        let replay = "<conversation_history>...</conversation_history>";
        let n = 3usize;
        let labelled = build_honest_summary_prompt(replay, n);
        assert!(
            labelled.starts_with("[SYSTEM_NOTE]"),
            "summary fallback must be honestly labelled"
        );
        assert!(labelled.contains("last 3 turns"));
        assert!(
            labelled.ends_with(replay),
            "the original replay prompt must follow the marker verbatim"
        );
    }

    #[test]
    fn full_resume_path_has_no_honesty_marker() {
        // On the lossless `--resume` path we send NO summary, so the honesty
        // marker MUST be absent. We model the decision: when can_full_resume is
        // true and there are no worktree notes, the initial prompt is None;
        // with notes it is just the notes (never the lossy marker).
        let notes_only = "[SYSTEM_NOTE] Could not re-acquire the isolated worktree.";
        assert!(
            !notes_only.contains("full transcript unavailable"),
            "the lossless-resume initial turn must never carry the lossy summary marker"
        );
        // And the summary builder is simply never invoked on this path — the
        // marker string only originates from honest_summary_marker, which the
        // full-resume branch does not call.
        assert!(!notes_only.contains(&honest_summary_marker(1)));
    }

    // ── Phase 4 — recovery-summary assembly + serde honesty contract ────────

    fn outcome(
        id: &str,
        fidelity: ResumeFidelity,
        turns: usize,
        claim: ClaimStatus,
        wip: WipStatus,
    ) -> SessionRecoveryOutcome {
        SessionRecoveryOutcome {
            task_run_id: id.to_string(),
            title: format!("title-{id}"),
            fidelity,
            turns_covered: turns,
            claim_status: claim,
            wip_status: wip,
        }
    }

    #[test]
    fn summary_assembles_count_and_crash_flag() {
        let summary = SessionRecoverySummary {
            deferred_by_drain: None,
            crash_recovery: true,
            resumed_count: 2,
            sessions: vec![
                outcome(
                    "a",
                    ResumeFidelity::Lossless,
                    0,
                    ClaimStatus::Reacquired,
                    WipStatus::Restored,
                ),
                outcome(
                    "b",
                    ResumeFidelity::Summary,
                    5,
                    ClaimStatus::PeerConflict,
                    WipStatus::KeptForManual,
                ),
            ],
        };
        assert!(summary.crash_recovery);
        assert_eq!(summary.resumed_count, 2);
        assert_eq!(summary.sessions.len(), 2);
    }

    #[test]
    fn summary_serializes_camelcase_with_honest_kebab_statuses() {
        // The frontend banner type mirrors this exact wire shape; pin it so a
        // rename can't silently break the honesty surfacing.
        let summary = SessionRecoverySummary {
            deferred_by_drain: None,
            crash_recovery: true,
            resumed_count: 1,
            sessions: vec![outcome(
                "task-1",
                ResumeFidelity::Summary,
                3,
                ClaimStatus::PeerConflict,
                WipStatus::KeptForManual,
            )],
        };
        let v = serde_json::to_value(&summary).expect("serialize");

        assert_eq!(v["crashRecovery"], serde_json::json!(true));
        assert_eq!(v["resumedCount"], serde_json::json!(1));

        let s = &v["sessions"][0];
        assert_eq!(s["taskRunId"], serde_json::json!("task-1"));
        assert_eq!(s["title"], serde_json::json!("title-task-1"));
        // Honesty contract: lossy / degraded / peer-conflict states are
        // surfaced verbatim as kebab-case enum tags.
        assert_eq!(s["fidelity"], serde_json::json!("summary"));
        assert_eq!(s["turnsCovered"], serde_json::json!(3));
        assert_eq!(s["claimStatus"], serde_json::json!("peer-conflict"));
        assert_eq!(s["wipStatus"], serde_json::json!("kept-for-manual"));
    }

    #[test]
    fn lossless_clean_session_serializes_honestly() {
        let summary = SessionRecoverySummary {
            deferred_by_drain: None,
            crash_recovery: false,
            resumed_count: 1,
            sessions: vec![outcome(
                "task-2",
                ResumeFidelity::Lossless,
                0,
                ClaimStatus::Reacquired,
                WipStatus::None,
            )],
        };
        let v = serde_json::to_value(&summary).expect("serialize");
        assert_eq!(v["crashRecovery"], serde_json::json!(false));
        let s = &v["sessions"][0];
        assert_eq!(s["fidelity"], serde_json::json!("lossless"));
        assert_eq!(s["claimStatus"], serde_json::json!("reacquired"));
        assert_eq!(s["wipStatus"], serde_json::json!("none"));
    }

    #[test]
    fn recovery_event_name_is_stable() {
        // The frontend `useSessionRecovery` hook listens on this exact name.
        assert_eq!(SESSION_RECOVERY_SUMMARY_EVENT, "session-recovery-summary");
    }
}

#[cfg(test)]
mod failed_task_run_teardown_tests {
    use super::*;
    use crate::claude_session::coord_register::AiCoordRegistrar;
    use crate::session::local_store::OutboxWriter;
    use crate::test_env::env_lock;

    fn registrar() -> (AiCoordRegistrar, tempfile::TempDir) {
        let dir = tempfile::tempdir().expect("tempdir");
        let outbox =
            Arc::new(OutboxWriter::open(dir.path().join("outbox.jsonl")).expect("outbox open"));
        (
            AiCoordRegistrar::with_tenant_resolver(outbox, uuid::Uuid::new_v4(), || None),
            dir,
        )
    }

    /// G3 REGRESSION. `create_ai_session` now registers the coord session and
    /// starts the agent_logs emitter BEFORE the task-run INSERT is awaited (the
    /// insert and the CLI spawn run concurrently in a `join!`). A failed insert
    /// must therefore tear the coord session down as well as the CLI session —
    /// otherwise coord holds a registered session for a `task_run_id` whose row
    /// never existed, and its agent-log queue is never closed.
    #[test]
    fn failed_task_run_insert_leaves_no_coord_session() {
        let _env = env_lock();
        std::env::remove_var("QONTINUI_SESSION_AUTOMATION_REGISTER");
        let (reg, _dir) = registrar();
        let task_run_id = uuid::Uuid::new_v4().to_string();

        // What the command does before the `join!` — minus the tenant
        // resolution `register_session_in` adds, which needs a workdir and
        // network and is not what this test is about.
        let coord_session_id = reg
            .register_session(&task_run_id, "New Chat", None)
            .expect("registration enabled by default");
        assert_eq!(reg.session_id_for(&task_run_id), Some(coord_session_id));
        assert_eq!(
            reg.task_run_id_for(&coord_session_id).as_deref(),
            Some(task_run_id.as_str())
        );

        // PG is unreachable → `create_task_run` errs → this arm runs.
        teardown_coord_session_for_failed_task_run(&reg, None, &task_run_id);

        assert_eq!(
            reg.session_id_for(&task_run_id),
            None,
            "a failed task-run insert must not leave a coord session registered against a \
             task_run_id that has no row"
        );
        assert_eq!(
            reg.task_run_id_for(&coord_session_id),
            None,
            "the reverse mapping must be evicted too — a dangling coord id resolves to nothing"
        );
    }

    /// The teardown is idempotent and safe on the paths where nothing was
    /// registered (kill switch off, unresolvable id) and on a repeat call.
    #[test]
    fn teardown_is_idempotent_and_safe_when_nothing_was_registered() {
        let _env = env_lock();
        std::env::remove_var("QONTINUI_SESSION_AUTOMATION_REGISTER");
        let (reg, _dir) = registrar();
        let task_run_id = uuid::Uuid::new_v4().to_string();

        // Never registered — must not panic.
        teardown_coord_session_for_failed_task_run(&reg, None, &task_run_id);

        reg.register_session(&task_run_id, "New Chat", None)
            .expect("registration enabled by default");
        teardown_coord_session_for_failed_task_run(&reg, None, &task_run_id);
        // Repeat close of an already-closed session.
        teardown_coord_session_for_failed_task_run(&reg, None, &task_run_id);
        assert_eq!(reg.session_id_for(&task_run_id), None);
    }

    /// A registrar whose run-record emitter writes into the returned outbox, so
    /// a test reads the run rows a registration and its teardown produce.
    fn run_fixture() -> (AiCoordRegistrar, Arc<OutboxWriter>, tempfile::TempDir) {
        use crate::session::run_record_emitter::{AgenticRunLedger, RunRecordEmitter};

        let (reg, dir) = registrar();
        let run_outbox =
            Arc::new(OutboxWriter::open(dir.path().join("run-outbox.jsonl")).expect("run outbox"));
        reg.attach_run_record_emitter(Arc::new(RunRecordEmitter::with_parts(
            run_outbox.clone(),
            uuid::Uuid::new_v4(),
            Box::new(|_terminal: &str| None),
            Box::new(|| true),
            AgenticRunLedger::open(
                None,
                Arc::new(crate::session::run_seq_counter::RunSeqCounter::in_memory()),
            ),
        )));
        (reg, run_outbox, dir)
    }

    /// The events of the run rows written so far, in order.
    fn run_events(run_outbox: &OutboxWriter) -> Vec<String> {
        run_outbox
            .pending()
            .expect("run outbox readable")
            .iter()
            .map(|row| {
                row.payload["body"]["event"]
                    .as_str()
                    .unwrap_or("?")
                    .to_string()
            })
            .collect()
    }

    /// Register a fresh session the way a launch door does before its spawn.
    /// `workdir: None` takes
    /// `register_session_in`'s no-network path (no `.await` before
    /// `register_inner`), so a bare runtime drives the future to completion.
    fn register_launch(reg: &AiCoordRegistrar) -> String {
        let task_run_id = uuid::Uuid::new_v4().to_string();
        tokio::runtime::Builder::new_current_thread()
            .build()
            .expect("runtime")
            .block_on(reg.register_session_in(&task_run_id, "New Chat", None, None))
            .expect("registration enabled by default");
        task_run_id
    }

    /// What a launch door does once its session is up. `live`: whether its
    /// process still runs by then.
    fn comes_up(reg: &AiCoordRegistrar, task_run_id: &str, live: bool) {
        use crate::coord_drain_state::SpawnOrigin;
        use crate::session::run_record_emitter::SpawnFacts;

        let facts = SpawnFacts::new(SpawnOrigin::OperatorChat);
        reg.open_launched_run(task_run_id, facts, || live);
    }

    /// A headless process is a run of its own, whatever terminal record its
    /// session has: a closed or live pane's, or the worker's own confirmed one.
    #[test]
    fn a_headless_launch_is_a_run_beside_any_record_of_its_session() {
        use crate::session::run_record_emitter::tests::rec;
        use crate::session::session_lifecycle_store::{SessionLane, SessionLifecycleStore};

        let _env = env_lock();
        std::env::remove_var("QONTINUI_SESSION_AUTOMATION_REGISTER");
        for (label, lane, closed) in [
            ("a closed pane", SessionLane::Pty, true),
            ("a live pane", SessionLane::Pty, false),
            ("the worker's own", SessionLane::Structured, false),
        ] {
            let (reg, run_outbox, dir) = run_fixture();
            let store = Arc::new(
                SessionLifecycleStore::open(dir.path().join("terminal-sessions.json"))
                    .expect("store"),
            );
            reg.attach_lifecycle_store(store.clone());
            let task_run_id = register_launch(&reg);
            let mut row = rec(&task_run_id);
            row.lane = lane;
            store.record_open(row);
            if closed {
                store.record_close(&task_run_id, "pty-exit");
            }
            assert!(store.get(&task_run_id).unwrap().confirmed_at.is_some());

            comes_up(&reg, &task_run_id, true);
            comes_up(&reg, &task_run_id, true);
            assert_eq!(run_events(&run_outbox), ["start"], "{label}");
            reg.close_session(&task_run_id);
            assert_eq!(run_events(&run_outbox), ["start", "end"], "{label}");
        }
    }

    /// A person resumes a chat in a terminal and closes that terminal. The chat's
    /// own process is still there, and so is its run.
    #[test]
    fn a_terminal_record_that_closes_leaves_the_headless_run_open() {
        use crate::session::run_record_emitter::tests::rec;
        use crate::session::session_lifecycle_store::SessionLifecycleStore;

        let _env = env_lock();
        std::env::remove_var("QONTINUI_SESSION_AUTOMATION_REGISTER");
        let (reg, run_outbox, dir) = run_fixture();
        let reg = Arc::new(reg);
        let store = Arc::new(
            SessionLifecycleStore::open(dir.path().join("terminal-sessions.json")).expect("store"),
        );
        reg.attach_lifecycle_store(store.clone());
        let observer = Arc::downgrade(&reg);
        store.attach_close_observer(move |csid| {
            if let Some(reg) = observer.upgrade() {
                reg.close_session_of_record(csid);
            }
        });
        let task_run_id = register_launch(&reg);
        comes_up(&reg, &task_run_id, true);
        store.record_open(rec(&task_run_id));
        store.record_close(&task_run_id, "pty-exit");
        assert_eq!(reg.session_id_for(&task_run_id), None, "it was observed");
        assert_eq!(run_events(&run_outbox), ["start"]);

        // The runner's own observer goes the same way.
        let observer = include_str!("../main.rs")
            .split_once("lifecycle_store.attach_close_observer(")
            .expect("the observer is attached")
            .1;
        let close = observer.split_once("r.close_session").expect("it closes").1;
        assert!(close.starts_with("_of_record(csid)"));
    }

    /// A join error: what a panicked spawn task answers.
    fn join_error() -> tokio::task::JoinError {
        tokio::runtime::Builder::new_current_thread()
            .build()
            .expect("runtime")
            .block_on(async { tokio::spawn(async { panic!("spawn task panicked") }).await })
            .expect_err("a panicking task is a join error")
    }

    /// The run ledger's half of the create path. The registration comes before the
    /// spawn and opens no run; a spawn that fails leaves no row at all, and one
    /// that works is the run. Each shape is driven through
    /// [`settle_create_spawn`], which holds the command's three arms, so the test
    /// fails when a failing arm stops tearing the registration down, and when the
    /// ready arm starts to or opens no run.
    #[test]
    fn a_failed_create_spawn_is_no_run_and_one_that_works_is() {
        let _env = env_lock();
        std::env::remove_var("QONTINUI_SESSION_AUTOMATION_REGISTER");

        // (label, what the spawn task answered, whether it failed)
        let cases = vec![
            ("spawn refused", Ok(Err("boom".to_string())), true),
            ("spawn task panicked", Err(join_error()), true),
            ("spawn ready", Ok(Ok(())), false),
        ];
        for (label, result, failed) in cases {
            let (reg, run_outbox, _dir) = run_fixture();
            let task_run_id = register_launch(&reg);

            let response = settle_create_spawn(
                result,
                &task_run_id,
                Some("/w/repo".to_string()),
                || comes_up(&reg, &task_run_id, true),
                || teardown_coord_session_for_failed_task_run(&reg, None, &task_run_id),
            );

            assert_eq!(response.success, !failed, "{label}: the answer");
            assert_eq!(
                response.data.map(|d| d["working_dir"].clone()),
                (!failed).then(|| serde_json::json!("/w/repo")),
                "{label}: a ready session names the directory it was launched in"
            );
            let expected: &[&str] = if failed { &[] } else { &["start"] };
            assert_eq!(run_events(&run_outbox), expected, "{label}: the run");
            assert_eq!(
                reg.session_id_for(&task_run_id).is_some(),
                !failed,
                "{label}: the registration"
            );
        }
    }

    /// A process that exits between its spawn and the opening of its run found no
    /// run to end. And a second report that the session is up opens no second run.
    #[test]
    fn a_process_that_went_before_its_run_opened_is_one_start_and_one_end() {
        let _env = env_lock();
        std::env::remove_var("QONTINUI_SESSION_AUTOMATION_REGISTER");

        let (reg, run_outbox, _dir) = run_fixture();
        let task_run_id = register_launch(&reg);
        comes_up(&reg, &task_run_id, false);
        assert_eq!(run_events(&run_outbox), ["start", "end"]);

        let (reg, run_outbox, _dir) = run_fixture();
        let task_run_id = register_launch(&reg);
        comes_up(&reg, &task_run_id, true);
        comes_up(&reg, &task_run_id, true);
        assert_eq!(run_events(&run_outbox), ["start"]);

        // One that was never registered is nobody's run.
        comes_up(&reg, &uuid::Uuid::new_v4().to_string(), true);
        assert_eq!(run_events(&run_outbox), ["start"]);
    }

    /// The resume's half. Driven through [`settle_resume_spawn`], which ends a
    /// failed resume's registration unless a live session
    /// holds the task run id, with a fresh registrar per shape so an earlier
    /// teardown cannot make a later assertion vacuous. The rows are the seam's
    /// inputs, each distinct: what the spawn task answered, and what the
    /// `SessionManager` says about the id.
    /// - a failure (whether or not its CLI had started) and a panicked task are no
    ///   run when no live session holds the id;
    /// - both keep the registration when one does, and that session is a run: its
    ///   own close ends them, and its process exit ends the run. That is a resume whose
    ///   initial prompt failed on a registered session, and one refused because
    ///   another session already held the id;
    /// - a resume that came up never asks.
    ///
    /// Not covered here: which real failure sees which holder answer. That is
    /// `SessionManager::holds_live_session`'s, and the closure that hands it to
    /// the seam in `resume_ai_sessions` is not entered by any test.
    #[test]
    fn a_failed_resume_is_no_run_unless_a_live_session_holds_the_id() {
        let _env = env_lock();
        std::env::remove_var("QONTINUI_SESSION_AUTOMATION_REGISTER");

        fn failure(child_started: bool) -> Result<(), ResumeSpawnFailure> {
            Err(ResumeSpawnFailure {
                message: "boom".to_string(),
                child_started,
                ctx: None,
            })
        }

        // (label, what the spawn task answered, what the manager says about the
        // id — `None`: the seam must not ask, whether there is no session).
        let cases = vec![
            (
                "failure, no live session holds the id",
                Ok(failure(true)),
                Some(false),
                true,
            ),
            (
                "failure before its CLI started, no live session holds the id",
                Ok(failure(false)),
                Some(false),
                true,
            ),
            (
                "failure, a live session holds the id",
                Ok(failure(true)),
                Some(true),
                false,
            ),
            (
                "spawn task panicked, no live session holds the id",
                Err(join_error()),
                Some(false),
                true,
            ),
            (
                "spawn task panicked, a live session holds the id",
                Err(join_error()),
                Some(true),
                false,
            ),
            ("resume came up", Ok(Ok(())), None, false),
        ];
        for (label, joined, holder, no_session) in cases {
            let (reg, run_outbox, _dir) = run_fixture();
            let task_run_id = register_launch(&reg);

            let came_up = matches!(joined, Ok(Ok(())));
            let asked = std::cell::Cell::new(0_usize);
            let out = settle_resume_spawn(
                joined,
                |_, _, _| {},
                || {
                    asked.set(asked.get() + 1);
                    holder.expect("a resume that came up must not ask who holds the id")
                },
                || comes_up(&reg, &task_run_id, true),
                || end_registration_of_failed_resume(Some(&reg), &task_run_id),
            );

            assert_eq!(
                out.as_ref().is_ok_and(|answer| answer.is_ok()),
                came_up,
                "{label}: the answer"
            );
            assert_eq!(
                asked.get(),
                usize::from(holder.is_some()),
                "{label}: asked once on a failure, never on success"
            );
            let expected: &[&str] = if no_session { &[] } else { &["start"] };
            assert_eq!(run_events(&run_outbox), expected, "{label}: the run");
            assert_eq!(
                reg.session_id_for(&task_run_id).is_some(),
                !no_session,
                "{label}: the registration"
            );
        }
    }

    /// The helper the resume seam calls: idempotent, and a no-op without a
    /// registrar. (The create seam's closure calls
    /// `teardown_coord_session_for_failed_task_run`.)
    #[test]
    fn ending_a_failed_resume_twice_emits_one_end_and_needs_no_registrar() {
        let _env = env_lock();
        std::env::remove_var("QONTINUI_SESSION_AUTOMATION_REGISTER");

        let (reg, run_outbox, _dir) = run_fixture();
        let task_run_id = register_launch(&reg);
        comes_up(&reg, &task_run_id, true);

        end_registration_of_failed_resume(None, &task_run_id);
        assert_eq!(
            run_events(&run_outbox),
            ["start"],
            "no registrar: nothing ends"
        );

        end_registration_of_failed_resume(Some(&reg), &task_run_id);
        end_registration_of_failed_resume(Some(&reg), &task_run_id);
        assert_eq!(
            run_events(&run_outbox),
            ["start", "end"],
            "the second end is not emitted"
        );
    }
}

/// Plan `2026-11-08-a-spawn-refused-after-its-worktree-allocation-leaves-the-tree-on-disk`
/// Phase 3: a spawn failure hands its context to the remover with its own
/// `child_started`; a failure carrying no context, and a join error, hand
/// over nothing.
#[cfg(test)]
mod resume_unspawned_tests {
    use super::*;
    use crate::agent_worktree::isolated_edit::IsolatedEditContext;

    fn ctx() -> Option<IsolatedEditContext> {
        Some(IsolatedEditContext::for_test_with_agent_id(
            "6f1c2a7e-0000-4000-8000-00000000beef".to_string(),
            Vec::new(),
            Vec::new(),
        ))
    }

    #[tokio::test]
    async fn a_spawn_failure_hands_its_context_to_the_remover_with_its_child_flag() {
        for child_started in [false, true] {
            let mut handed = Vec::new();
            let joined = Ok(Err(ResumeSpawnFailure {
                message: "spawn failed: boom".to_string(),
                child_started,
                ctx: ctx().map(Box::new),
            }));
            let out = settle_resume_spawn(
                joined,
                |c, started, msg| handed.push((c.agent_id.clone(), started, msg.to_string())),
                || false,
                || {},
                || {},
            );
            assert_eq!(
                out.expect("not a join error"),
                Err("spawn failed: boom".to_string()),
                "the failure text is answered"
            );
            assert_eq!(
                handed,
                vec![(
                    "6f1c2a7e-0000-4000-8000-00000000beef".to_string(),
                    child_started,
                    "spawn failed: boom".to_string()
                )]
            );
        }

        let mut calls = 0;
        let joined = Ok(Err(ResumeSpawnFailure {
            message: "no ctx".to_string(),
            child_started: false,
            ctx: None,
        }));
        let _ = settle_resume_spawn(joined, |_, _, _| calls += 1, || false, || {}, || {});
        assert_eq!(calls, 0, "no context, nothing to hand over");

        let join = tokio::spawn(async { panic!("panicked after the CLI went live") })
            .await
            .expect_err("a panicking task is a join error");
        let mut calls = 0;
        let out = settle_resume_spawn(Err(join), |_, _, _| calls += 1, || false, || {}, || {});
        assert!(out.is_err());
        assert_eq!(calls, 0, "a join error hands nothing over");
    }

    /// Plan Phase 3 (review A8c): the resume's empty-replay refusal comes
    /// before any spawn, so it hands the re-acquired context to the remover
    /// with `child_started = false`, once.
    #[test]
    fn an_empty_replay_refusal_hands_the_tree_to_the_remover_as_unspawned() {
        let mut handed = Vec::new();
        abandon_before_resume_spawn(ctx(), "empty replay prompt", |c, started, why| {
            handed.push((c.agent_id.clone(), started, why.to_string()))
        });
        assert_eq!(
            handed,
            vec![(
                "6f1c2a7e-0000-4000-8000-00000000beef".to_string(),
                false,
                "empty replay prompt".to_string()
            )]
        );
        let mut calls = 0;
        abandon_before_resume_spawn(None, "x", |_, _, _| calls += 1);
        assert_eq!(calls, 0);
    }
}
