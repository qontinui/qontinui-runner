//! ClaudeSession - interactive bidirectional session with Claude CLI.
//!
//! Manages the lifecycle of a Claude CLI process using the stream-json protocol.
//! Supports multiple turns, user message queuing, and interrupt.

use std::collections::VecDeque;
use std::io::{BufRead, BufReader, Read};
use std::path::{Path, PathBuf};
use std::process::{Child, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use tauri::Emitter;
use tracing::{debug, error, info, warn};

// `RunnerObservableBridge` is in scope so `bridge.pull` / `bridge.reconcile`
// resolve through the trait on the registry's `Arc<dyn …>` entries.
use qontinui_runner_lib::observable_bridge::RunnerObservableBridge;

use crate::claude_protocol::request_id::next_request_id;
use crate::claude_protocol::types::{OutgoingControlRequest, UserInputMessage};
use crate::findings::{
    Finding, FindingCategoryExt, FindingParser, FindingSeverityExt, ParsedFinding,
};
use crate::mcp::shared::{emit_ai_output, AiSessionContext, FindingContext, ProgressContext};
use crate::session::structured_exit::{
    decide, last_stderr_line, restart_allowed, untrack_exited_pid, ChildExit, ExitDecision,
    ExitObservation, RestartCause,
};
use crate::workflow_state::{ParsedProgress, ProgressParser};

use super::dispatcher;
use super::outgoing::Outgoing;
use super::restored_conversation::{self, Conversation};
use super::runner::{cli_session_pin, stream_json_launch_spec, CliPin};
use super::state::{SessionState, SessionStateTracker};
use super::turn_start::TurnStarter;
use super::writer::StdinWriter;

#[cfg(target_os = "windows")]
use std::os::windows::io::AsRawHandle;

/// Metadata about a git worktree this session has been promoted into.
///
/// When `Some`, the underlying Claude CLI process has its `cwd` set to
/// `path` and any file work it does is isolated to the `branch` checkout.
/// Phase 3 (dispatcher.rs) reads `id` to scope the file registry so two
/// concurrent sessions writing to the same logical file but in different
/// worktrees do not flag each other as conflicts.
#[derive(Debug, Clone)]
pub struct WorktreeInfo {
    /// Worktrees table primary key (matches the `worktrees.id` TEXT column).
    pub id: String,
    /// Absolute path to the worktree checkout directory (also the CLI cwd).
    pub path: PathBuf,
    /// Git branch name created for this worktree.
    pub branch: String,
}

/// The structured lane's [`crate::session::failure_recovery::StructuredRestart`]:
/// everything [`ClaudeSession::restart_in_place`] needs, captured by the
/// waiter thread when the child exits.
struct StructuredLaneRestart {
    /// Why the exit is restarted; decides what the restart sends.
    cause: RestartCause,
    /// Why this exit must not be restarted at all.
    refusal: Option<&'static str>,
    /// The CLI session the dead child ran, which a restart resumes.
    cli_session_id: String,
    /// The dead session's turns, which know what its CLI never got to.
    turns: Arc<TurnStarter>,
    /// The caller recovers this session itself; its replacement stays so.
    recovery_owned_by_caller: bool,
    app: tauri::AppHandle,
    session_id: String,
    session_ctx: Option<AiSessionContext>,
    working_dir: String,
    /// The account the dead session ran under, in the form a respawn
    /// re-carries it ([`ClaudeSession::carried_account`]); `None` when it
    /// inherited the ambient default.
    account: Option<crate::ai_provider::AccountChoice>,
    /// The dead session's posture: a restart never changes it (a prompted
    /// session restarted in bypass would silently stop asking).
    permission: crate::session::launch_spec::PermissionMode,
    /// The dead instance's state tracker — its identity. A restart replaces
    /// only THIS instance: if the `SessionManager` no longer holds it under
    /// `session_id` (closed, or already replaced), the restart is abandoned.
    dead_instance: SessionStateTracker,
}

impl crate::session::failure_recovery::StructuredRestart for StructuredLaneRestart {
    fn still_wanted(&self) -> Result<(), String> {
        use tauri::Manager;
        restart_allowed(self.refusal, || {
            let sm = self
                .app
                .try_state::<Arc<crate::claude_session::manager::SessionManager>>()
                .ok_or("SessionManager not available")?;
            ClaudeSession::restart_still_wanted(&sm, &self.session_id, &self.dead_instance)
        })
    }

    fn restart(&self, rotate_account: bool) -> Result<(), String> {
        ClaudeSession::restart_in_place(self, rotate_account)
    }
}

/// A deliberate close: force the state to Closed FIRST, then close the CLI's
/// stdin. Closing stdin makes the CLI exit, and the waiter reads this state the
/// moment it sees the exit to tell a deliberate close from a failure; the
/// other order let a fast exit read "not closed" and report the operator's own
/// close as a failure to recover from.
fn mark_closed_then_close_input(state: &SessionStateTracker, close_input: impl FnOnce()) {
    state.force_close();
    close_input();
}

/// What a session is told after a restart in place. It claims restored context
/// only when the new process has the conversation.
fn restart_notice(
    account_label: &str,
    conversation: &Conversation,
    delivery: &restored_conversation::Delivery,
) -> String {
    let restored = match (conversation, &delivery.history_for_later) {
        (_, Some(_)) => "Its earlier conversation goes in with your next message.",
        (Conversation::Empty, _) if !delivery.replays_history() => {
            "No earlier conversation was found to restore."
        }
        // Nothing of it was sent, so all of it waits.
        (Conversation::Replayed(_), _) if delivery.turn.is_none() => {
            "Its earlier conversation goes in with your next message."
        }
        _ => "Conversation context restored.",
    };
    let kept = if delivery.messages_for_later.is_empty() {
        ""
    } else {
        " Messages it had not finished also go in with your next one."
    };
    format!("Session restarted on account '{account_label}'. {restored}{kept}")
}

/// Send an interrupt and settle what it overtakes, in this order:
///
/// 1. No turn may start ([`TurnStarter::hold`]): a message queued
///    behind the interrupted turn would otherwise start the next one before the
///    interrupt is written, and the interrupt would stop that one.
/// 2. The broker stops parking requests and accepting answers.
/// 3. The state moves to `Interrupting`, BEFORE the write: the CLI can answer
///    before the write returns, and the state is what tells the stdout thread
///    that the turn's unsuccessful `result` was asked for. If the turn is
///    already over, nothing is sent.
/// 4. The interrupt is written, and turns may start again.
/// 5. The requests parked at step 2 are denied, whatever the state is by then:
///    a turn that ended during the write leaves them parked.
///
/// A turn that ends during the write was interrupted, so that is a success. A
/// failed write puts the state back and releases the broker, unless the turn
/// ended meanwhile: its end released the broker already, and a second release
/// could free a later interrupt. The request itself is remembered either way: a
/// write fails when the CLI has just died, and the turn must not be resumed.
fn send_interrupt(
    permissions: &super::permission::PermissionBroker,
    turns: &TurnStarter,
    state: &SessionStateTracker,
    write: impl FnOnce() -> Result<(), String>,
) -> Result<(), String> {
    // A dead CLI may be about to be restarted, which must then not continue the
    // turn the operator has just stopped.
    let refuse = |now: SessionState| {
        if now == SessionState::Closed {
            turns.note_interrupt();
        }
        Err(format!("Cannot interrupt in state: {now}"))
    };
    let current = state.get();
    if !current.can_interrupt() {
        return refuse(current);
    }
    let already = || "Cannot interrupt: this turn is already being interrupted".to_string();
    let hold = turns.hold().ok_or_else(already)?;
    let parked = permissions.begin_interrupt().ok_or_else(already)?;
    if state.transition(SessionState::Interrupting).is_err() {
        permissions.end_interrupt();
        return refuse(state.get());
    }
    turns.note_interrupt();
    if let Err(e) = write() {
        if state.revert_unsent_interrupt() {
            permissions.end_interrupt();
        }
        return Err(e);
    }
    drop(hold);
    permissions.deny_interrupted(&parked);
    Ok(())
}

/// Internal error type for `stored_conversation`.
///
/// Distinguishes "no history found" (`Ok(None)`) from "PG isn't available"
/// (`Err(NoPg)`) so that callers like `promote_to_worktree` can decide
/// whether to abort or proceed without replay context.
#[derive(Debug)]
enum BuildReplayErr {
    /// PG global isn't initialized — no way to read the output_log.
    NoPg,
}

/// Sender half of the AI-output persister channel, paired with the depth of
/// its own queue.
///
/// Plan `2026-08-19-runner-blocked-ui-thread-cannot-be-closed`, Phase 2 step 7.
///
/// [`ClaudeSession::flush_pending_output`] does not persist anything: it hands
/// a delta to a background persister thread over an `mpsc` channel that nothing
/// joins or awaits. The exit seam ends in `std::process::exit(0)`, which runs
/// no destructors and no `RunEvent::Exit` — so a queued delta at that instant
/// is simply lost, and the drain's `drained_sessions=N` was reporting *sent*,
/// not *persisted*. Moving the close handler off the UI thread SHORTENS the
/// flush-to-exit window, which makes the discrepancy more likely, not less.
///
/// Joining the persister thread itself is not available: its receiver loop ends
/// only when every sender is dropped, and the session holds one for its whole
/// life. A queue-depth counter gives the same guarantee without changing the
/// session's lifetime — `pending == 0` means every delta this session sent has
/// been through `append_task_output_ex`.
#[derive(Clone)]
pub struct TurnPersistSender {
    tx: mpsc::Sender<String>,
    pending: Arc<AtomicUsize>,
}

impl TurnPersistSender {
    /// Enqueue a delta for persistence, accounting for it in the queue depth.
    ///
    /// A closed channel (persister thread gone) is not an error the caller can
    /// act on — but it must not leave a phantom entry in the counter, or
    /// [`ClaudeSession::await_persisted`] would block for its whole budget on a
    /// delta that can never be drained.
    pub fn send(&self, delta: String) {
        self.pending.fetch_add(1, Ordering::SeqCst);
        if self.tx.send(delta).is_err() {
            self.pending.fetch_sub(1, Ordering::SeqCst);
        }
    }

    /// How many deltas have been sent but not yet written.
    pub fn pending(&self) -> usize {
        self.pending.load(Ordering::SeqCst)
    }
}

/// What [`ClaudeSession::respond_permission`] did.
#[derive(Debug, Clone, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PermissionResponseOutcome {
    pub resolved: super::permission::PermissionResolvedNotice,
    /// Set when a deny asked to interrupt and the interrupt could not be sent.
    pub interrupt_error: Option<String>,
}

/// An interactive Claude CLI session.
pub struct ClaudeSession {
    /// Session identifier (typically the task_run_id + phase suffix).
    session_id: String,
    /// Friendly display name for this session. Mirrors what the file-lock
    /// dispatcher (`claude_session/dispatcher.rs:398-404`) emits as
    /// `holder_name` on `file-lock-*` events:
    /// `session_ctx.session_name` when present (workflow path), else falls
    /// back to `session_id` (terminal path). Stored here so out-of-process
    /// consumers (e.g. `GET /sessions/idle-status`) can surface the same
    /// label without re-deriving it.
    holder_name: String,
    /// State machine for session lifecycle.
    state_tracker: SessionStateTracker,
    /// Thread-safe stdin writer.
    stdin_writer: Arc<StdinWriter>,
    /// Queue of user messages waiting to be sent (when session is Processing).
    pending_messages: Arc<Mutex<VecDeque<Outgoing>>>,
    /// Starts every turn of this session. Shared with the stdout reader.
    turns: Arc<TurnStarter>,
    /// Accumulated text output from the session.
    accumulated_output: Arc<Mutex<String>>,
    /// Whether a user has sent at least one message (for autonomous/interactive switching).
    user_has_interacted: Arc<AtomicBool>,
    /// Child process ID (for stop/kill).
    child_pid: u32,
    /// Last activity timestamp (for timeout monitoring).
    last_activity: Arc<AtomicU64>,
    /// Whether the session has produced output.
    has_output: Arc<AtomicBool>,
    /// Sender to signal the heartbeat thread to stop.
    stop_heartbeat: Option<mpsc::Sender<()>>,
    /// Handle to the stdout reader thread.
    stdout_join: Mutex<Option<thread::JoinHandle<String>>>,
    /// Handle to the stderr reader thread.
    stderr_join: Mutex<Option<thread::JoinHandle<String>>>,
    /// Handle to the heartbeat thread.
    heartbeat_join: Mutex<Option<thread::JoinHandle<()>>>,
    /// Handle to the finding processor thread.
    finding_join: Mutex<Option<thread::JoinHandle<Vec<Finding>>>>,
    /// Handle to the progress processor thread.
    progress_join: Mutex<Option<thread::JoinHandle<u32>>>,
    /// Shared output buffer (for timeout recovery).
    shared_output_buf: Arc<Mutex<String>>,
    /// Raw stdout pipe handle (for Windows pipe close workaround).
    #[cfg(target_os = "windows")]
    stdout_raw_handle: Option<std::os::windows::io::RawHandle>,
    /// PID tracker for external stop support.
    pid_tracker: Option<Arc<Mutex<Vec<u32>>>>,
    /// Sender to signal completion to wait_for_result().
    completion_tx: Mutex<Option<mpsc::Sender<(bool, String)>>>,
    /// Tracks how many bytes of accumulated_output have been persisted to DB.
    persisted_output_len: Arc<AtomicUsize>,
    /// Sender for AI output deltas to persist to DB after each turn, paired
    /// with the queue-depth counter that makes [`Self::await_persisted`]
    /// possible.
    turn_persist_tx: Option<TurnPersistSender>,
    /// Worktree metadata when this session has been promoted into an isolated
    /// git worktree. `None` means the session is running in the original
    /// working directory (the default for fresh sessions).
    worktree: Option<WorktreeInfo>,
    /// Observable-bridge federation context for this session, when
    /// identity could be resolved at spawn time. The waiter thread (see
    /// `wait_for_child` callsite) reads it on subprocess exit to fire
    /// the session-end reconcile. `None` means federation is
    /// unconfigured — the session runs purely locally.
    ///
    /// Plan: `2026-05-24-federation-verify-and-gitop.md`.
    federation_ctx: Option<qontinui_runner_lib::observable_bridge::SessionContext>,
    /// Worktree-isolation Phase 3 (restart-resilience): when a RESUMED chat
    /// session re-acquired its `kind=worktree` coord claim on startup, this
    /// carries the re-acquired `IsolatedEditContext`. The context's `Drop`
    /// impl stops the heartbeat task and fires a best-effort claim release,
    /// so the claim's lifetime tracks this session — `close()` clears the
    /// slot first so release fires before the rest of the teardown.
    /// Mirrors `TerminalSession::isolated_edit_ctx`. `None` for fresh
    /// sessions and sessions that resumed into the shared checkout.
    isolated_edit_ctx:
        Arc<Mutex<Option<crate::agent_worktree::isolated_edit::IsolatedEditContext>>>,
    /// Interactive-agent log emitter (Phase 1b/1c). When `Some`, the stdout
    /// reader streams each line to coord's `agent_logs` ingest and the waiter
    /// thread emits the terminal `session_closed` line + final flush. `None`
    /// when the `QONTINUI_AGENT_LOGS_FROM_SESSIONS` gate is disabled (the
    /// default is ON) or the coord session id / device id couldn't be
    /// resolved — a strict no-op.
    agent_log_emitter: Option<super::coord_register::AgentLogEmitter>,
    /// The account the child was spawned under, resolved once at spawn and
    /// kept in the form a respawn re-carries it ([`Self::carried_account`]):
    /// `Pinned` when the caller pinned it, `Picked` when it was the runner's
    /// own pick (`None`: it inherited the ambient default). A worktree
    /// promotion respawns on THIS account — never whatever the shared resolved
    /// dir holds by then.
    account: Option<crate::ai_provider::AccountChoice>,
    /// Answers the CLI's control requests by subtype and holds this session's
    /// parked permission requests (plan
    /// `2026-09-20-ai-session-handling-is-claude-shaped-provider-manifest-and-failure-taxonomy`,
    /// Phase 9). Shared with the stdout reader.
    permissions: Arc<super::permission::PermissionBroker>,
    /// Set by [`Self::mark_recovery_owned_by_caller`]; the waiter reads it.
    recovery_owned_by_caller: Arc<AtomicBool>,
}

// SAFETY: ClaudeSession contains a raw Windows handle (RawHandle = *mut c_void) for the stdout
// pipe close workaround. This handle is only used in close() to call CloseHandle(), which is
// thread-safe. All other fields are already Send+Sync (Arc<Mutex<...>>, atomics, mpsc senders).
unsafe impl Send for ClaudeSession {}
unsafe impl Sync for ClaudeSession {}

/// The typed spawn failure for `message`, on the side of the CLI process the
/// body reached ([`ClaudeSession::spawn`]).
fn spawn_failure(
    child_started: bool,
    message: String,
) -> crate::terminal::spawn_refusal::SpawnFailure {
    if child_started {
        crate::terminal::spawn_refusal::SpawnFailure::after_child(message)
    } else {
        crate::terminal::spawn_refusal::SpawnFailure::before_child(message)
    }
}

impl ClaudeSession {
    /// Spawn a new interactive Claude CLI session.
    ///
    /// Performs the initialization handshake (sends `initialize` control request,
    /// waits for control response) before returning.
    ///
    /// When `worktree` is `Some`, `working_dir` MUST already be the worktree's
    /// path — the CLI inherits its cwd from there and the metadata is stored on
    /// the resulting session for downstream consumers (e.g. file registry).
    ///
    /// The failure is typed ([`crate::terminal::spawn_refusal::SpawnFailure`]):
    /// `child_started` is `false` for every refusal before the CLI process was
    /// spawned (the gateway refusals, the tool-policy settings write, the
    /// process spawn itself) and `true` from the moment the process exists
    /// (stdin, the state machine, the init handshake) — so a door that
    /// allocated a worktree for this session may remove it only on `false`.
    #[allow(clippy::too_many_arguments)]
    pub fn spawn(
        working_dir: &str,
        session_id: &str,
        app_handle: &tauri::AppHandle,
        session_ctx: Option<AiSessionContext>,
        finding_ctx: Option<FindingContext>,
        progress_ctx: Option<ProgressContext>,
        pid_tracker: Option<Arc<Mutex<Vec<u32>>>>,
        model_override: Option<&str>,
        worktree: Option<WorktreeInfo>,
        tool_policy: Option<&crate::workflow::dag_schema::ToolPolicy>,
        cli_session_ctx: Option<&crate::claude_session::runner::CliSessionContext>,
        agent_log_emitter: Option<super::coord_register::AgentLogEmitter>,
        // Caller-authoritative permission posture. Every autonomous site
        // passes `PermissionMode::BypassPermissions`; only an operator's
        // structured launch from an interactive surface passes `Prompt`
        // (pinned by `permission::tests::every_spawn_site_*`).
        permission: crate::session::launch_spec::PermissionMode,
    ) -> Result<Self, crate::terminal::spawn_refusal::SpawnFailure> {
        let child_started = std::cell::Cell::new(false);
        let account_ctx = session_ctx.clone();
        Self::spawn_body(
            working_dir,
            session_id,
            app_handle,
            session_ctx,
            finding_ctx,
            progress_ctx,
            pid_tracker,
            model_override,
            worktree,
            tool_policy,
            cli_session_ctx,
            agent_log_emitter,
            account_ctx.as_ref(),
            &child_started,
            permission,
        )
        .map_err(|message| spawn_failure(child_started.get(), message))
    }

    /// [`Self::spawn`]'s body: sets `child_started` the moment the CLI
    /// process exists, so the typed failure can say which side of it an error
    /// came from.
    #[allow(clippy::too_many_arguments)]
    fn spawn_body(
        working_dir: &str,
        session_id: &str,
        app_handle: &tauri::AppHandle,
        session_ctx: Option<AiSessionContext>,
        finding_ctx: Option<FindingContext>,
        progress_ctx: Option<ProgressContext>,
        pid_tracker: Option<Arc<Mutex<Vec<u32>>>>,
        model_override: Option<&str>,
        worktree: Option<WorktreeInfo>,
        tool_policy: Option<&crate::workflow::dag_schema::ToolPolicy>,
        cli_session_ctx: Option<&crate::claude_session::runner::CliSessionContext>,
        agent_log_emitter: Option<super::coord_register::AgentLogEmitter>,
        // The ctx the account is read from: the session's own, except where a
        // session with no ctx is resumed and its account must still be named
        // without tagging its output.
        account_ctx: Option<&AiSessionContext>,
        child_started: &std::cell::Cell<bool>,
        // Caller-authoritative permission posture. Every autonomous site
        // passes `PermissionMode::BypassPermissions`; only an operator's
        // structured launch from an interactive surface passes `Prompt`
        // (pinned by `permission::tests::every_spawn_site_*`).
        permission: crate::session::launch_spec::PermissionMode,
    ) -> Result<Self, String> {
        info!(
            "Spawning interactive Claude session: {} in {} (permission: {:?})",
            session_id, working_dir, permission
        );
        if let Some(refusal) = crate::model_gateway::spawn_refusal() {
            return Err(refusal);
        }

        // Spawn CLI with stream-json input AND output. The Command itself is
        // built further down, once `render_program_and_argv` has resolved the
        // program — on non-Windows there is no `cmd.exe` to create it from.

        // Resolve the account config dir up front: it feeds BOTH the shared
        // launch-command builder (the per-account operator template) and the
        // child's CLAUDE_CONFIG_DIR env set below.
        //
        // The session ctx's `account` is the caller's choice — a per-request
        // PIN (already validated by the spawn handler via
        // `resolve_requested_account`), or the caller's own pick for this unit
        // of work. With neither, this spawn takes a fresh pick of its OWN. It
        // never reads the shared `RESOLVED_CONFIG_DIR`, which a concurrent
        // sibling's pick may have rewritten (plan
        // `2026-11-05-a-spawn-takes-its-own-account-pick-not-the-shared-resolved-dir`).
        // `spawn` is blocking already, so the pick runs inline.
        let ai_settings = crate::settings::get_ai_settings();
        let resolved_account = Self::resolve_account(
            &ai_settings.claude_cli,
            account_ctx,
            crate::ai_provider::pick_best_account,
        );
        let carried_account = Self::carried_account(&resolved_account);
        let effective_config_dir = resolved_account.dir;

        // Required trailing flags for the interactive stream-json chat. The
        // shared launch seam (below) layers the operator template + the
        // caller-authoritative permission/session/model on top of these; this
        // vector is the non-negotiable, verbatim tail.
        let mut extra_required = vec![
            "--output-format".to_string(),
            "stream-json".to_string(),
            "--input-format".to_string(),
            "stream-json".to_string(),
            "--verbose".to_string(),
        ];

        // ── Claude CLI session id (restart survival) ──────────────────────
        // `--session-id <uuid>` pins the CLI session id on a NEW launch so the
        // on-disk transcript lands at `<config_dir>/projects/<encoded(cwd)>/
        // <id>.jsonl`; `--resume <uuid>` resumes a previously-pinned session
        // losslessly from that transcript. The chat path passes the runner's
        // own `session_id` (== task_run_id) as the CLI id so resume is
        // deterministic without persisting a separate Claude-internal id.
        // `None` mints a fresh id here instead of letting the CLI pick one, so
        // the id is in argv where the session census reads it (see
        // `runner::CliPin`).
        let cli_pin = cli_session_pin(cli_session_ctx);
        let cli_session_id = match &cli_pin {
            CliPin::Resume(id) | CliPin::New(id) => id.clone(),
        };
        match &cli_pin {
            CliPin::Resume(id) => info!(
                "Resuming Claude CLI session {} for interactive session {}",
                id, session_id
            ),
            CliPin::New(id) => info!(
                "Pinning Claude CLI session id {} for interactive session {}",
                id, session_id
            ),
        }

        // Model override (e.g., from per-stage config) is fed to the seam below
        // as `spec.model` so it wins over any template `--model`.
        if let Some(model) = model_override {
            info!(
                "Using model override for interactive session {}: {}",
                session_id, model
            );
        }

        // ── Blueprint tool policy (Phase 3) ───────────────────────────────
        // Same carrier as the inline runner: allow/deny flags plus, for
        // argument-scoped denies, an ephemeral --settings <file> JSON block.
        // None ⇒ no-op (no extra args, no settings file), preserving today's
        // interactive spawn. These are non-negotiable required flags, so they
        // ride `extra_required` (verbatim tail, never reordered/deduped).
        let tool_policy_settings_path: Option<std::path::PathBuf>;
        if let Some(policy) = tool_policy {
            let (extra_args, settings_json) =
                crate::claude_session::tool_policy_args::build_tool_policy_cli(policy);
            extra_required.extend(extra_args);
            tool_policy_settings_path = if let Some(json) = settings_json {
                let settings_file = std::env::temp_dir()
                    .join(format!("claude_session_settings_{}.json", session_id));
                std::fs::write(&settings_file, &json)
                    .map_err(|e| format!("Failed to write tool-policy settings file: {}", e))?;
                extra_required.push("--settings".to_string());
                extra_required.push(settings_file.to_string_lossy().to_string());
                info!(
                    "Applied tool-policy settings for interactive session {} at {}",
                    session_id,
                    settings_file.display()
                );
                Some(settings_file)
            } else {
                None
            };
        } else {
            tool_policy_settings_path = None;
        }
        // The settings file is consumed by the spawned CLI at startup; it is a
        // best-effort temp artifact left in temp_dir (mirrors the inline runner
        // when the path can't be tracked to session end). Bind to silence the
        // unused warning when no policy is present.
        let _ = &tool_policy_settings_path;

        // Compose the flag vector through the shared launch seam, then let
        // `render_program_and_argv` pick the program: `cmd /c claude …` on
        // Windows (for npm's `claude.cmd` shim), a directly-executed resolved
        // `claude` everywhere else.
        // The operator's global template + per-account command layer in here;
        // with no operator config the composed tail is byte-identical to the
        // historical hand-built argv.
        // The pins ride the shared helper; the permission posture is this
        // session's own (bypass, or prompted through the broker).
        let mut spec = stream_json_launch_spec(cli_pin, model_override, extra_required);
        spec.permission = permission.clone();
        let launch_cfg = crate::session::launch_spec::LaunchConfig::from_settings(
            effective_config_dir.as_deref(),
        );
        let (program, cli_args) =
            crate::session::launch_spec::render_program_and_argv(&spec, &launch_cfg);
        // The mode the CLI actually runs under: the operator's posture may
        // replace the site default (an allow-list), and the permission broker
        // must answer for THAT mode, not the one the caller asked for.
        let permission = launch_cfg.session_permission.apply(permission);

        let mut cmd = crate::process_helpers::no_window(&program);
        let cli_arg_refs: Vec<&str> = cli_args.iter().map(|s| s.as_str()).collect();
        cmd.args(&cli_arg_refs)
            .current_dir(working_dir)
            // Remove CLAUDECODE env var to prevent "nested session" detection.
            // The runner spawns Claude CLI as an automation tool, not as a nested session.
            .env_remove("CLAUDECODE")
            // Same rule, sibling marker — see `session::transport::claude_cli` docs.
            .env_remove(qontinui_runner_lib::claude_env::CLAUDE_CHILD_SESSION_ENV)
            .env("QONTINUI_TRACE_ID", uuid::Uuid::new_v4().to_string())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());

        // Silently refresh OAuth credentials if expired before spawning the subprocess.
        crate::ai_provider::oauth_refresh::try_ensure_valid_credentials(
            effective_config_dir.as_deref(),
        );
        // Same posture, different gate: DERIVE the workspace-trust pre-accept
        // for `working_dir`. Untrusted here does not prompt (this child is
        // non-interactive) — it silently DROPS the workspace's hooks and MCP
        // servers, which is the harder failure to notice.
        //
        // Phases 2 + 4 of
        // `2026-08-20-worktree-spawn-autonomy-and-trust-preconditions`: the
        // write is now derived from the three conjuncts rather than minted, and
        // a target whose trust cannot be derived refuses the spawn at a
        // conservative dial setting instead of silently getting an ambient
        // grant. Sync door — this builder is blocking, so conjunct 1 falls to
        // its locally observable arm and says so.
        {
            let gate = crate::claude_session::trust_gate::pre_accept_for_account_sync(
                working_dir,
                effective_config_dir.as_deref(),
                crate::claude_session::trust_gate::SpawnSurface::NonInteractive,
            );
            if let Some(refusal) = gate.decision.refusal() {
                return Err(refusal);
            }
        }

        // The LAST env mutations before the spawn — account pin, then the
        // credential scrub. Extracted so the production call site is
        // unit-testable; see the function's doc comment.
        Self::finalize_child_env(&mut cmd, effective_config_dir.as_deref(), session_id);

        // ── Observable-bridge federation: spawn-time pull + watcher ───
        //
        // Plan 2026-05-24-federation-verify-and-gitop.md. The watcher
        // starts immediately after pull so in-session activity gets
        // pushed to coord without waiting for session-end. All identity
        // short-circuits return `None` so federation never blocks the
        // spawn.
        let federation_ctx = match super::federation::build_federation_ctx(
            session_id,
            working_dir,
            // The account the child runs under, so federation's
            // `account_name` cannot name a different one.
            effective_config_dir.as_deref(),
            // Phase 8b (B2): thread the session's RECORDED tenant so the
            // federated pool agrees with the coord record + JWT slot: the
            // tenant `AiCoordRegistrar` stamped them with, looked up by this
            // spawn's own id, then by the owning task run's id (a workflow
            // phase session's id is suffixed; the run is what registered).
            // Neither registered yet, or no tenant recorded: resolve it as
            // a registration would, from the workspace and the repo in this
            // spawn's working directory (plan 2026-09-20 Phase 5). A REFUSED
            // decision skips federation rather than federating the default.
            crate::claude_session::coord_register::federation_session_tenant(
                tauri::Manager::try_state::<
                    std::sync::Arc<crate::claude_session::coord_register::AiCoordRegistrar>,
                >(app_handle)
                .as_deref()
                .map(|r| &**r),
                &crate::claude_session::coord_register::federation_session_keys(
                    session_id,
                    None,
                    session_ctx.as_ref(),
                ),
                || {
                    Self::block_on_async(crate::session::resolve_new_session_tenant_in(Some(
                        std::path::Path::new(working_dir),
                    )))
                },
            ),
        ) {
            Ok(ctx) => Some(ctx),
            Err(reason) => {
                // warn! already logged inside build_federation_ctx;
                // proceed locally.
                debug!(
                    "federation skipped for session {} ({}); proceeding locally",
                    session_id, reason
                );
                None
            }
        };
        let federation_ctx = if let Some(mut ctx) = federation_ctx {
            // Iterate every registered observable bridge: a per-bridge
            // pull failure skips that bridge's watcher but never kills the
            // session or the other bridges.
            //
            // BOUNDED (Phase 6, B7). This is a `block_on_async` nested inside
            // the caller's `spawn_blocking`, so however long the bridges take is
            // added verbatim to AI-session open latency — with no ceiling. There
            // is exactly ONE bridge registered today (`GitOpBridge`), so
            // parallelising the loop would buy nothing; a WHOLE-LOOP timeout
            // budget is what actually caps the stall. On expiry the session
            // opens un-federated, which is the same outcome the `Err` arms
            // already produce and which the reconcile pass repairs.
            let federation_budget = std::time::Duration::from_secs(10);
            let federated = Self::block_on_async(async {
                tokio::time::timeout(federation_budget, async {
                    for b in qontinui_runner_lib::observable_bridge::global_registry() {
                        match b.pull(&mut ctx).await {
                            Ok(()) => {
                                if let Err(e) = std::sync::Arc::clone(b).start_watching(&ctx).await {
                                    warn!(
                                        "federation[{}]: start_watching failed for session {} ({}); \
                                         continuing without watcher — reconcile will still run",
                                        b.category(),
                                        session_id,
                                        e
                                    );
                                }
                            }
                            Err(e) => {
                                warn!(
                                    "federation[{}]: pull failed for session {} ({}); \
                                     skipping watcher for this bridge",
                                    b.category(),
                                    session_id,
                                    e
                                );
                            }
                        }
                    }
                })
                .await
                .is_ok()
            });
            if !federated {
                warn!(
                    session_id,
                    budget_ms = federation_budget.as_millis() as u64,
                    "federation: spawn-time pull exceeded its budget — opening the session \
                     un-federated; reconcile will still run"
                );
            }
            Some(ctx)
        } else {
            None
        };

        let mut child = match cmd.spawn() {
            Ok(c) => {
                // From here a CLI process exists: every later failure may have
                // left it running in `working_dir`.
                child_started.set(true);
                c
            }
            Err(e) => {
                // Clean up every federation watcher we just started so a
                // spawn failure doesn't leave an orphaned `notify` hook
                // running for the lifetime of the runner process.
                if let Some(ctx) = federation_ctx.as_ref() {
                    Self::block_on_async(async {
                        for b in qontinui_runner_lib::observable_bridge::global_registry() {
                            b.stop_watching(ctx.session_id).await;
                        }
                    });
                }
                return Err(format!("Failed to spawn Claude CLI: {}", e));
            }
        };

        // Assign to Windows Job Object for crash safety (auto-kill on runner exit)
        #[cfg(target_os = "windows")]
        // SAFETY: `child` is the live Claude CLI process spawned just above.
        unsafe {
            qontinui_runner_win32::assign_process_to_job(
                child.as_raw_handle() as windows_sys::Win32::Foundation::HANDLE
            )
        };

        let child_pid = child.id();
        info!("Claude CLI spawned with PID {}", child_pid);

        // Register PID for external stop support
        if let Some(ref tracker) = pid_tracker {
            if let Ok(mut pids) = tracker.lock() {
                pids.push(child_pid);
                info!("Registered AI process PID {}", child_pid);
            }
        }

        // Take stdin, stdout, stderr
        let stdin = child
            .stdin
            .take()
            .ok_or("Failed to take stdin from Claude CLI")?;
        let stdout = child.stdout.take();
        let stderr = child.stderr.take();

        // Save raw stdout handle for Windows pipe close workaround
        #[cfg(target_os = "windows")]
        let stdout_raw_handle = stdout.as_ref().map(|s| s.as_raw_handle());

        // Create shared state
        let state_tracker = SessionStateTracker::new();
        let stdin_writer = Arc::new(StdinWriter::new(stdin));
        let permissions = super::permission::PermissionBroker::new(
            session_id,
            permission.clone(),
            super::permission::decision_timeout(None),
            stdin_writer.clone(),
            Arc::new(super::permission::TauriPermissionSink::new(
                app_handle.clone(),
                session_ctx.clone(),
            )),
        );
        let pending_messages: Arc<Mutex<VecDeque<Outgoing>>> =
            Arc::new(Mutex::new(VecDeque::new()));
        let accumulated_output = Arc::new(Mutex::new(String::new()));
        let user_has_interacted = Arc::new(AtomicBool::new(false));
        let shared_output_buf = Arc::new(Mutex::new(String::new()));
        let writer_for_turns = stdin_writer.clone();
        let app_handle_for_turns = app_handle.clone();
        let session_ctx_for_turns = session_ctx.clone();
        let turns = Arc::new(TurnStarter::new(
            state_tracker.clone(),
            pending_messages.clone(),
            user_has_interacted.clone(),
            move |text: &str| {
                writer_for_turns.write_message(&UserInputMessage::new(text, "default"))
            },
            move || {
                dispatcher::emit_state_if_possible(
                    &app_handle_for_turns,
                    session_ctx_for_turns.as_ref(),
                    SessionState::Processing,
                );
            },
        ));

        let now_secs = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs();
        let last_activity = Arc::new(AtomicU64::new(now_secs));
        let has_output = Arc::new(AtomicBool::new(false));

        // Transition to Initializing
        state_tracker
            .transition(SessionState::Initializing)
            .map_err(|e| format!("State transition failed: {}", e))?;

        // Send initialize control request
        let init_request_id = next_request_id();
        let init_msg = OutgoingControlRequest::initialize(&init_request_id);
        stdin_writer
            .write_message(&init_msg)
            .map_err(|e| format!("Failed to send init request: {}", e))?;
        info!("Sent initialize request (id: {})", init_request_id);

        // AI output persistence tracking
        let persisted_output_len = Arc::new(AtomicUsize::new(0));

        // Create a channel for persisting AI output to DB after each turn.
        // The persister thread receives output deltas and writes them with
        // [AI_RESPONSE] markers via append_task_output_ex.
        let (turn_persist_tx, turn_persist_rx) = mpsc::channel::<String>();
        let turn_persist_pending = Arc::new(AtomicUsize::new(0));
        let turn_persist_tx_option = if session_ctx.is_some() {
            let persist_task_run_id = session_ctx
                .as_ref()
                .map(|c| c.task_run_id().to_string())
                .unwrap_or_default();
            let pending_for_thread = turn_persist_pending.clone();

            thread::spawn(move || {
                let pg = crate::database::pg::PgDb::try_global();

                let pg = match pg {
                    Some(pg) => pg,
                    None => {
                        warn!("Failed to get PG connection for AI output persistence");
                        // Drain the channel so senders don't block. Each
                        // drained delta still decrements the pending counter —
                        // otherwise a drain would wait out its whole budget for
                        // deltas that can never be persisted on this box.
                        while turn_persist_rx.recv().is_ok() {
                            pending_for_thread.fetch_sub(1, Ordering::SeqCst);
                        }
                        return;
                    }
                };

                while let Ok(delta) = turn_persist_rx.recv() {
                    if delta.is_empty() {
                        pending_for_thread.fetch_sub(1, Ordering::SeqCst);
                        continue;
                    }
                    let formatted = format!("\n[AI_RESPONSE]\n{}\n[/AI_RESPONSE]\n", delta);
                    if let Err(e) = tauri::async_runtime::block_on(pg.append_task_output_ex(
                        &persist_task_run_id,
                        &formatted,
                        false,
                        false,
                    )) {
                        warn!("Failed to persist AI response to output_log: {}", e);
                    } else {
                        debug!(
                            "Persisted AI response ({} chars) for task_run_id={}",
                            delta.len(),
                            persist_task_run_id
                        );
                    }
                    // Decrement AFTER the write attempt (success or failure):
                    // the delta has left the queue either way, and a drain must
                    // not wait forever on a row PG keeps rejecting.
                    pending_for_thread.fetch_sub(1, Ordering::SeqCst);
                }
                debug!("AI output persister thread exiting");
            });

            Some(TurnPersistSender {
                tx: turn_persist_tx,
                pending: turn_persist_pending,
            })
        } else {
            // No session context — drop the receiver so channel is closed
            drop(turn_persist_rx);
            None
        };

        // Channels for findings and progress
        let (finding_tx, finding_rx) = mpsc::channel::<ParsedFinding>();
        let (progress_tx, progress_rx) = mpsc::channel::<ParsedProgress>();

        // Heartbeat thread
        let (stop_tx, stop_rx) = mpsc::channel::<()>();
        let app_handle_heartbeat = app_handle.clone();
        let session_ctx_heartbeat = session_ctx.clone();
        let has_output_heartbeat = has_output.clone();
        let state_for_heartbeat = state_tracker.clone();
        let start_time = Instant::now();

        let heartbeat_handle = thread::spawn(move || {
            let mut last_update = 0u64;
            loop {
                if super::heartbeat::heartbeat_should_stop(&stop_rx) {
                    break;
                }
                thread::sleep(Duration::from_millis(100));

                // Nothing to say once there is output, nor while the session is
                // idle: text after `ready` reads as an answer in progress.
                if has_output_heartbeat.load(Ordering::Relaxed)
                    || !state_for_heartbeat.get().is_working()
                {
                    continue;
                }

                let elapsed_secs = start_time.elapsed().as_secs();
                if elapsed_secs > 0
                    && elapsed_secs.is_multiple_of(30)
                    && elapsed_secs != last_update
                {
                    last_update = elapsed_secs;
                    let mins = elapsed_secs / 60;
                    let secs = elapsed_secs % 60;
                    let msg = if mins > 0 {
                        format!("⏳ AI is working... ({}m {}s)", mins, secs)
                    } else {
                        format!("⏳ AI is working... ({}s)", secs)
                    };
                    let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                        emit_ai_output(
                            &app_handle_heartbeat,
                            &msg,
                            "status",
                            None,
                            session_ctx_heartbeat.as_ref(),
                        );
                    }));
                }
            }
        });

        // Stdout reader thread
        let state_for_stdout = state_tracker.clone();
        let turns_for_stdout = turns.clone();
        let accumulated_for_stdout = accumulated_output.clone();
        let app_handle_stdout = app_handle.clone();
        let session_ctx_stdout = session_ctx.clone();
        let has_output_stdout = has_output.clone();
        let last_activity_stdout = last_activity.clone();
        let shared_output_for_thread = shared_output_buf.clone();
        let finding_ctx_for_stdout = finding_ctx.clone();
        let progress_ctx_for_stdout = progress_ctx.clone();
        let persist_tx_for_stdout = turn_persist_tx_option.clone();
        let persisted_len_for_stdout = persisted_output_len.clone();
        // Worktree ID for file-registry scoping (None for unpromoted sessions).
        // Cloned here so the stdout reader thread can move its own copy.
        let worktree_id_for_stdout: Option<String> = worktree.as_ref().map(|w| w.id.clone());
        // Fallback session ID for file locking when session_ctx is None (terminal sessions)
        let fallback_id_for_stdout = if session_ctx.is_none() {
            Some(session_id.to_string())
        } else {
            None
        };
        // Interactive-agent log emitter (Phase 1b) — clone the handle into the
        // stdout reader so each line streams to coord. `None` when the gate is
        // OFF (the common case); the reader then never touches it.
        let agent_log_emitter_for_stdout = agent_log_emitter.clone();
        // The dispatcher's per-process frame ledger is keyed by the session id
        // the waiter's exit report uses, so an errored turn and the exit that
        // follows it are one failure (plan 2026-09-20-ai-session-handling-is-
        // claude-shaped, Phase 8).
        let frame_ledger_key = session_id.to_string();
        let permissions_for_stdout = permissions.clone();

        let stdout_handle = thread::spawn(move || {
            let mut all_text = String::new();
            let mut line_buffer = String::new();
            let mut frame_ledger = dispatcher::FrameLedger::new(frame_ledger_key);

            let mut finding_parser = if finding_ctx_for_stdout.is_some() {
                Some(FindingParser::new())
            } else {
                None
            };
            let mut progress_parser = if progress_ctx_for_stdout.is_some() {
                Some(ProgressParser::new())
            } else {
                None
            };

            if let Some(stdout) = stdout {
                info!("[STDOUT_READER] Thread started, reading lines from Claude CLI stdout");
                let reader = BufReader::new(stdout);
                let mut line_count = 0u64;
                for result in reader.lines() {
                    match result {
                        Ok(line) => {
                            line_count += 1;
                            // Never the raw control/system frames: the
                            // init response carries account identity.
                            let preview = dispatcher::stdout_log_preview(&line);
                            info!("[STDOUT_READER] Line #{}: {}", line_count, preview);

                            // Update activity
                            let now = std::time::SystemTime::now()
                                .duration_since(std::time::UNIX_EPOCH)
                                .unwrap_or_default()
                                .as_secs();
                            last_activity_stdout.store(now, Ordering::Relaxed);

                            // Phase 1b — stream the raw stdout line to coord's
                            // agent_logs (batched/throttled inside the emitter).
                            // No-op unless the gate is ON and the emitter built.
                            if let Some(emitter) = agent_log_emitter_for_stdout.as_ref() {
                                emitter.stream_line(&line);
                            }

                            if let Some(text) = dispatcher::dispatch_line(
                                &line,
                                &app_handle_stdout,
                                session_ctx_stdout.as_ref(),
                                finding_parser.as_mut(),
                                progress_parser.as_mut(),
                                &finding_tx,
                                &progress_tx,
                                &mut line_buffer,
                                &state_for_stdout,
                                &turns_for_stdout,
                                &accumulated_for_stdout,
                                &persist_tx_for_stdout,
                                &persisted_len_for_stdout,
                                fallback_id_for_stdout.as_deref(),
                                worktree_id_for_stdout.as_deref(),
                                &mut frame_ledger,
                                &permissions_for_stdout,
                            ) {
                                has_output_stdout.store(true, Ordering::Relaxed);
                                all_text.push_str(&text);

                                // Sync to shared buffer periodically
                                if let Ok(mut buf) = shared_output_for_thread.lock() {
                                    *buf = all_text.clone();
                                }
                                // When DB persistence is active, clear local buffer after
                                // sync to prevent unbounded memory growth. The shared_output_buf
                                // has the latest snapshot, and the full history is persisted
                                // to DB via turn_persist_tx.
                                if persist_tx_for_stdout.is_some() {
                                    all_text.clear();
                                }
                            }
                        }
                        Err(e) => {
                            warn!(
                                "[STDOUT_READER] Error reading line after {} lines: {}",
                                line_count, e
                            );
                            break;
                        }
                    }
                }
                info!(
                    "[STDOUT_READER] Loop ended after {} lines (EOF or error)",
                    line_count
                );
            } else {
                warn!("[STDOUT_READER] No stdout handle available!");
            }

            // The CLI's stdout is closed: no parked permission request can be
            // answered any more, so none may keep offering buttons.
            permissions_for_stdout.end_session("the session's CLI stopped");

            // Flush remaining line buffer
            dispatcher::flush_line_buffer(
                &line_buffer,
                finding_parser.as_mut(),
                progress_parser.as_mut(),
                &finding_tx,
                &progress_tx,
            );

            // Final sync — only overwrite shared_output_buf if all_text still
            // has content. When DB persistence is active, all_text is cleared
            // after each sync (to prevent OOM), so the shared buffer already
            // holds the last valid snapshot and must not be overwritten with empty.
            if !all_text.is_empty() {
                if let Ok(mut buf) = shared_output_for_thread.lock() {
                    *buf = all_text.clone();
                }
            }

            // Release file locks held by this terminal session
            if let Some(ref fallback_id) = fallback_id_for_stdout {
                use crate::commands::AppState;
                use tauri::Manager;
                if let Some(app_state) = app_handle_stdout.try_state::<std::sync::Arc<AppState>>() {
                    let released_paths = app_state.file_lock_manager.release_all_sync(fallback_id);
                    // Emit file-lock-released for each path so frontends
                    // can clear blocked-on indicators without waiting for
                    // the next /file-locks/info poll. Mirrors the
                    // file-lock-acquired emit in
                    // claude_session/dispatcher.rs.
                    for released_path in &released_paths {
                        let payload = serde_json::json!({
                            "type": "file-lock-released",
                            "file_path": released_path,
                            "task_run_id": fallback_id,
                            "holder_name": fallback_id,
                        });
                        let _ = app_handle_stdout.emit("file-lock-released", &payload);
                    }
                    app_state
                        .file_registry_manager
                        .release_all_sync(fallback_id);
                    info!(
                        "[STDOUT_READER] Released file locks for terminal session {}",
                        fallback_id
                    );
                }
            }

            all_text
        });

        // Finding processor thread (same pattern as existing code)
        let app_handle_findings = app_handle.clone();
        let finding_ctx_for_processor = finding_ctx.clone();
        let session_ctx_for_findings = session_ctx.clone();

        // Capture the tokio runtime handle here — `thread::spawn` creates a
        // bare OS thread with no runtime context, so `Handle::current()`
        // inside the closure would panic with "there is no reactor running"
        // (observed 2026-04-23 under load). Cloning an existing Handle is
        // cheap and lets us call `handle.block_on(..)` from the sync thread.
        let finding_rt_handle = tokio::runtime::Handle::try_current().ok();

        let finding_handle = thread::spawn(move || {
            let mut detected_findings: Vec<Finding> = Vec::new();

            if let Some(ctx) = finding_ctx_for_processor {
                let pg_available = crate::database::pg::PgDb::try_global().is_some()
                    && finding_rt_handle.is_some();

                while let Ok(parsed_finding) = finding_rx.recv() {
                    info!(
                        "Detected finding: {} ({}:{})",
                        parsed_finding.title,
                        parsed_finding.category.as_str(),
                        parsed_finding.severity.as_str()
                    );

                    if pg_available {
                        let is_resolved = parsed_finding.is_resolved;

                        // Use the captured handle's `block_on` — `block_in_place`
                        // cannot be used here because it itself requires being
                        // inside a multi-threaded runtime, which this std::thread
                        // is not.
                        let pg = crate::database::pg::PgDb::global();
                        let rt = finding_rt_handle
                            .as_ref()
                            .expect("pg_available gated on finding_rt_handle.is_some()");
                        let insert_result = rt.block_on(async {
                            pg.insert_parsed_finding(
                                &ctx.task_run_id,
                                ctx.session_num,
                                &parsed_finding,
                            )
                            .await
                        });
                        match insert_result {
                            Ok(finding) => {
                                let event_name = if is_resolved {
                                    "finding_resolved"
                                } else {
                                    "finding_detected"
                                };

                                let _ =
                                    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                                        if let Err(e) =
                                            app_handle_findings.emit(event_name, &finding)
                                        {
                                            warn!("Failed to emit {} event: {}", event_name, e);
                                        }
                                        // Also broadcast to WebSocket clients
                                        if let Ok(json) = serde_json::to_value(&finding) {
                                            crate::event_system::broadcast_ws_notification(
                                                &app_handle_findings,
                                                event_name,
                                                &json,
                                            );
                                        }
                                    }));

                                let finding_msg = if is_resolved {
                                    format!(
                                        "Finding resolved: [{}:{}] {}",
                                        finding.category.as_str(),
                                        finding.severity.as_str(),
                                        finding.title
                                    )
                                } else {
                                    format!(
                                        "Finding detected: [{}:{}] {}",
                                        finding.category.as_str(),
                                        finding.severity.as_str(),
                                        finding.title
                                    )
                                };
                                let _ =
                                    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                                        emit_ai_output(
                                            &app_handle_findings,
                                            &finding_msg,
                                            "finding",
                                            None,
                                            session_ctx_for_findings.as_ref(),
                                        );
                                    }));

                                // Async-enrich security findings with vulnerability intelligence.
                                // Must use the captured runtime handle — bare `tokio::spawn`
                                // calls `Handle::current()` internally and would panic on this
                                // sync std::thread (same reactor-missing class as 46a426c1f).
                                if parsed_finding.category
                                    == crate::findings::FindingCategory::Security
                                {
                                    let description = finding.description.clone();
                                    let task_run_id = ctx.task_run_id.clone();
                                    let finding_title = finding.title.clone();
                                    rt.spawn(async move {
                                        let ka =
                                            crate::knowledge_acquisition::KnowledgeAcquisition::new(
                                            );
                                        if let Some(data) = crate::knowledge_acquisition::vuln_enrichment::enrich_from_description(&description, &ka).await {
                                            tracing::info!(
                                                "[knowledge_acquisition] Enriched security finding '{}': {} CVEs, exploit_available={}",
                                                finding_title,
                                                data.cve_ids.len(),
                                                data.exploit_available
                                            );
                                            // Store enrichment as task_knowledge via PG
                                            if let Some(pg) = crate::database::pg::PgDb::try_global() {
                                                let content = format!(
                                                    "## Vulnerability Enrichment: {}\n\n{}",
                                                    finding_title,
                                                    data.to_markdown()
                                                );
                                                let knowledge_id = uuid::Uuid::new_v4().to_string();
                                                if let Err(e) = pg.create_task_knowledge(
                                                    &knowledge_id,
                                                    &task_run_id,
                                                    "vulnerability_enrichment",
                                                    "system",
                                                    0,
                                                    &content,
                                                    None,
                                                    "high",
                                                    "[]",
                                                ).await {
                                                    tracing::warn!("[knowledge_acquisition] Failed to store enrichment: {}", e);
                                                } else {
                                                    // Best-effort embed so the row is searchable via Tier 0.
                                                    let _ = pg
                                                        .embed_knowledge_content(&knowledge_id, &content)
                                                        .await;
                                                }
                                            }
                                        }
                                    });
                                }

                                detected_findings.push(finding);
                            }
                            Err(e) => {
                                warn!("Failed to store finding: {}", e);
                            }
                        }
                    }
                }
            } else {
                while finding_rx.recv().is_ok() {}
            }

            detected_findings
        });

        // Progress processor thread (same pattern as existing code)
        let app_handle_progress = app_handle.clone();
        let progress_ctx_for_processor = progress_ctx.clone();
        let session_ctx_for_progress = session_ctx.clone();

        let progress_handle = thread::spawn(move || {
            let mut progress_count: u32 = 0;

            if let Some(ctx) = progress_ctx_for_processor {
                // Use PgDb for progress storage (async via tauri's runtime)
                let pg = crate::database::pg::PgDb::try_global();

                while let Ok(parsed_progress) = progress_rx.recv() {
                    debug!(
                        "Detected progress: {} - {}/{}",
                        parsed_progress.marker_type,
                        parsed_progress.current,
                        parsed_progress
                            .total
                            .map(|t| t.to_string())
                            .unwrap_or_else(|| "?".to_string())
                    );

                    if let Some(ref pg) = pg {
                        let is_step_complete = parsed_progress.marker_type
                            == crate::workflow_state::progress_markers::STEP_COMPLETE;
                        let data_json = if is_step_complete {
                            parsed_progress
                                .sub_step_id
                                .as_ref()
                                .map(|id| serde_json::json!({ "sub_step_id": id }).to_string())
                        } else {
                            None
                        };

                        match tauri::async_runtime::block_on(pg.save_step_progress_marker(
                            &ctx.checkpoint_id,
                            &parsed_progress.marker_type,
                            parsed_progress.current,
                            parsed_progress.total,
                            parsed_progress.description.as_deref(),
                            data_json.as_deref(),
                        )) {
                            Ok(_) => {
                                progress_count += 1;

                                let progress_event = serde_json::json!({
                                    "checkpoint_id": ctx.checkpoint_id,
                                    "task_run_id": ctx.task_run_id,
                                    "marker_type": parsed_progress.marker_type,
                                    "current": parsed_progress.current,
                                    "total": parsed_progress.total,
                                    "percentage": parsed_progress.percentage(),
                                    "description": parsed_progress.description,
                                });

                                let _ =
                                    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                                        if let Err(e) = app_handle_progress
                                            .emit("step_progress", &progress_event)
                                        {
                                            warn!("Failed to emit step_progress event: {}", e);
                                        }
                                        // Also broadcast to WebSocket clients (channel: "step-progress")
                                        crate::event_system::broadcast_ws_notification(
                                            &app_handle_progress,
                                            "step-progress",
                                            &progress_event,
                                        );
                                    }));

                                let progress_msg = if let Some(total) = parsed_progress.total {
                                    let pct = if total > 0 {
                                        (parsed_progress.current as f64 / total as f64 * 100.0)
                                            as u32
                                    } else {
                                        0
                                    };
                                    format!(
                                        "Progress: {}/{} ({}%) - {}",
                                        parsed_progress.current,
                                        total,
                                        pct,
                                        parsed_progress.marker_type
                                    )
                                } else {
                                    format!(
                                        "Progress: {} - {}",
                                        parsed_progress.current, parsed_progress.marker_type
                                    )
                                };

                                let _ =
                                    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                                        emit_ai_output(
                                            &app_handle_progress,
                                            &progress_msg,
                                            "progress",
                                            None,
                                            session_ctx_for_progress.as_ref(),
                                        );
                                    }));
                            }
                            Err(e) => {
                                warn!("Failed to store progress marker: {}", e);
                            }
                        }
                    }
                }
            } else {
                while progress_rx.recv().is_ok() {}
            }

            progress_count
        });

        // Shared stderr buffer — stderr thread writes, waiter thread reads after exit
        let shared_stderr = Arc::new(Mutex::new(String::new()));
        let shared_stderr_for_reader = shared_stderr.clone();

        // Stderr reader thread
        let stderr_handle = thread::spawn(move || {
            let mut output = String::new();
            if let Some(mut stderr) = stderr {
                let _ = stderr.read_to_string(&mut output);
            }
            // Write to shared buffer for waiter thread access
            if let Ok(mut buf) = shared_stderr_for_reader.lock() {
                *buf = output.clone();
            }
            output
        });

        // Spawn a background thread to wait for child process exit
        // and manage final cleanup / state transitions.
        let state_for_waiter = state_tracker.clone();
        let writer_for_waiter = stdin_writer.clone();
        let session_id_for_waiter = session_id.to_string();
        let working_dir_for_waiter = working_dir.to_string();
        let pid_tracker_for_waiter = pid_tracker.clone();
        let child_pid_for_waiter = child_pid;
        let app_handle_for_waiter = app_handle.clone();
        let session_ctx_for_waiter = session_ctx.clone();
        let shared_stderr_for_waiter = shared_stderr;
        // Observable-bridge federation: clone the federation context into
        // the waiter so reconcile fires when the subprocess actually exits
        // (NOT when `spawn()` returns, which is just after init).
        let federation_ctx_for_waiter = federation_ctx.clone();
        // The account a restart leaves (or keeps): the one this child runs under.
        let account_for_waiter = carried_account.clone();
        // Interactive-agent log emitter (Phase 1b) — the waiter emits the
        // terminal `session_closed` line + final flush when the CLI exits.
        let agent_log_emitter_for_waiter = agent_log_emitter.clone();
        let turns_for_waiter = turns.clone();
        let recovery_owned_by_caller = Arc::new(AtomicBool::new(false));
        let recovery_owned_for_waiter = recovery_owned_by_caller.clone();

        thread::spawn(move || {
            // Wait for the child process to exit
            let child_exit = Self::wait_for_child(child, &session_id_for_waiter);
            // What `structured_exit::decide` needs, in this order: each of the
            // steps below changes what the next one would have read.
            let state_at_exit = state_for_waiter.get();
            let stdin_open = writer_for_waiter.is_open();
            let pid_tracking =
                untrack_exited_pid(pid_tracker_for_waiter.as_deref(), child_pid_for_waiter);
            info!("AI process PID {child_pid_for_waiter} exited (tracker: {pid_tracking:?})");

            // Close stdin
            writer_for_waiter.close();

            // Brief pause to let the stderr reader thread finish
            thread::sleep(Duration::from_millis(200));

            // ── Observable-bridge federation: session-end reconcile ──
            //
            // Fires AFTER the subprocess exits (not after `spawn()`
            // returns — `spawn` returns once init handshakes, the
            // session continues until the CLI itself exits). Stops
            // the watcher (idempotent), pushes any deltas the watcher
            // missed, and logs the per-bridge report.
            if let Some(ctx) = federation_ctx_for_waiter.as_ref() {
                for b in qontinui_runner_lib::observable_bridge::global_registry() {
                    let category = b.category();
                    let report = Self::block_on_async(async {
                        b.stop_watching(ctx.session_id).await;
                        b.reconcile(ctx).await
                    });
                    super::federation::log_bridge_report(category, ctx, report);
                }
            }

            let stderr_output = shared_stderr_for_waiter
                .lock()
                .ok()
                .map(|s| s.clone())
                .unwrap_or_default();

            // The stdout thread has had time to handle the child's last frames,
            // so this read says whether a turn was still running.
            let state_before_close = state_for_waiter.get();
            // Transition to Closed
            state_for_waiter.force_close();
            info!(
                "Session {} process exited, state {} -> Closed",
                session_id_for_waiter, state_before_close
            );

            // Run ledger (plan 2026-10-23-session-duration-by-work-type-and-
            // per-device-session-load, Phase 4): the process exit is the
            // agentic run's observed end, unless ANOTHER live session holds
            // this id. The run is keyed by the id, so ending it here would
            // leave that session running with no run. That holder is the
            // session a refused duplicate resume lost the id to
            // (`SessionManager::register` refused the attempt, and its CLI
            // exited here). A restart in place registers its successor after
            // this exit, so the run ends here and the successor opens the next
            // one (`agentic_successor_registered`). A promotion to a worktree
            // does not wait for this exit: its successor may register between
            // the read and the end below, find the run still open and open
            // none, so the holder is read again after the end. This session's
            // own state is
            // Closed by now, so it never counts as its own holder.
            let holder_live = || {
                use tauri::Manager;
                app_handle_for_waiter
                    .try_state::<Arc<crate::claude_session::SessionManager>>()
                    .is_some_and(|sm| sm.holds_live_session(&session_id_for_waiter))
            };
            if holder_live() {
                info!(
                    "Session {} process exited; another live session holds its task run id, \
                     so the run stays open",
                    session_id_for_waiter
                );
            } else {
                crate::session::run_record_emitter::agentic_process_exited(&session_id_for_waiter);
                if holder_live() {
                    crate::session::run_record_emitter::agentic_successor_registered(
                        &session_id_for_waiter,
                        holder_live,
                    );
                }
            }

            // Review notes sent into this worker are never confirmed from a
            // transcript (worker transcripts are not tailed); with the process
            // gone they can no longer arrive, so settle them `unknown` — unless
            // a live session already holds the id (see above: the session
            // a refused duplicate resume found). A restart in place registers
            // its successor only later, so its notes settle here too.
            // Fire-and-forget.
            crate::mcp::session_review::settle_on_task_run_end(
                app_handle_for_waiter.clone(),
                session_id_for_waiter.clone(),
            );

            // Phase 1b — terminal coord agent_logs milestone + final flush.
            // No-op unless the emitter was built (gate ON). Done before any
            // recovery so the `session_closed` row reflects the real
            // process-exit moment.
            if let Some(emitter) = agent_log_emitter_for_waiter.as_ref() {
                emitter.close();
            }

            // The exit is a failure SIGNAL, not a recovery: `decide` says what
            // it reports, the classifier names the kind and the one recovery
            // table acts on it (plan
            // 2026-09-20-ai-session-handling-is-claude-shaped, Phase 7).
            // A quota or budget exhaustion migrates the account through
            // `restart_in_place(rotate = true)` — this lane's arm of the
            // `migrate_account` policy; a rate limit or an overload restarts
            // on the SAME account after a bounded backoff; a crash resumes the
            // same session. Runs on this dedicated waiter thread, which is
            // free to wait out that backoff.
            let provider = qontinui_runner_lib::cli_profile::claude::ID;
            let recovery_owned_by_caller = recovery_owned_for_waiter.load(Ordering::SeqCst);
            let last_stderr = last_stderr_line(&stderr_output);
            let lifecycle = tauri::Manager::try_state::<
                Arc<crate::session::session_lifecycle_store::SessionLifecycleStore>,
            >(&app_handle_for_waiter);
            let decision = decide(&ExitObservation {
                child: child_exit,
                state_at_exit,
                state_before_close,
                stdin_open,
                had_finished: crate::session::structured_exit::had_finished(
                    lifecycle.as_deref().map(|store| &**store),
                    &session_id_for_waiter,
                ),
                pid_tracking,
                recovery_owned_by_caller,
                interrupt_requested: turns_for_waiter.take_interrupt_request(),
                failure_is_named: crate::session::failure_recovery::structured_exit_is_named(
                    &session_id_for_waiter,
                    provider,
                    &stderr_output,
                ),
                stderr: stderr_output,
            });
            if child_exit == ChildExit::WaitFailed {
                warn!(
                    "Session {session_id_for_waiter}: its process could not be waited for and may \
                     still be running; it will not be restarted"
                );
            }
            let report = match decision {
                ExitDecision::Report(report) => Some(report),
                ExitDecision::Nothing(why) => {
                    info!(
                        session_id = %session_id_for_waiter,
                        exit = ?child_exit,
                        last_stderr,
                        why,
                        "stream-json session exit is not a failure"
                    );
                    None
                }
            };
            if let Some(report) = report {
                let restart = Arc::new(StructuredLaneRestart {
                    cause: report.cause,
                    refusal: report.refusal,
                    cli_session_id,
                    turns: turns_for_waiter.clone(),
                    recovery_owned_by_caller,
                    app: app_handle_for_waiter.clone(),
                    session_id: session_id_for_waiter.clone(),
                    session_ctx: session_ctx_for_waiter.clone(),
                    working_dir: working_dir_for_waiter.clone(),
                    account: account_for_waiter.clone(),
                    permission,
                    dead_instance: state_for_waiter.clone(),
                });
                // Say what is happening in the session's own output, as the
                // pre-taxonomy path did, before any recovery runs — from the
                // failure `report_then` recorded and decided, so the line
                // states exactly what the runner then does.
                let announce = |f: &qontinui_types::cli_session::SessionFailure| {
                    if let Some(ref ctx) = session_ctx_for_waiter {
                        let text = match &f.details {
                            Some(d) => format!("{}. {}", f.title, d),
                            None => f.title.clone(),
                        };
                        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                            emit_ai_output(
                                &app_handle_for_waiter,
                                &text,
                                "status",
                                None,
                                Some(ctx),
                            );
                        }));
                    }
                };
                crate::session::failure_recovery::report_then(
                    crate::session::failure_recovery::RecoveryTarget::Structured {
                        session_id: session_id_for_waiter.clone(),
                        restart,
                    },
                    provider,
                    None,
                    report.signal,
                    |failure| {
                        warn!(
                            session_id = %session_id_for_waiter,
                            exit = ?child_exit,
                            last_stderr,
                            kind = ?failure.kind,
                            policy = ?failure.recovery_policy,
                            "stream-json session exited with a classified failure"
                        );
                        announce(failure);
                    },
                );
            }
            // A restart took these. Without one they go nowhere, so say so.
            let lost = turns_for_waiter.take_undelivered().messages.len();
            if lost > 0 {
                warn!(
                    "Session {session_id_for_waiter} ended with {lost} message(s) its CLI never \
                     processed"
                );
            }
        });

        // Wait briefly for the init handshake to complete
        // The dispatcher handles the ControlResponse and transitions to Ready
        let init_deadline = Instant::now() + Duration::from_secs(60);
        let mut stderr_handle = Some(stderr_handle);
        loop {
            let current_state = state_tracker.get();
            if current_state == SessionState::Ready {
                info!("Session {} initialization complete", session_id);
                break;
            }
            if current_state == SessionState::Closed {
                // Try to capture stderr for diagnostics
                let stderr_output = stderr_handle
                    .take()
                    .and_then(|h| h.join().ok())
                    .unwrap_or_default();
                let stderr_trimmed = stderr_output.trim();
                if stderr_trimmed.is_empty() {
                    return Err("Claude CLI exited during initialization".to_string());
                } else {
                    warn!("Claude CLI stderr: {}", stderr_trimmed);
                    return Err(format!(
                        "Claude CLI exited during initialization: {}",
                        stderr_trimmed
                    ));
                }
            }
            if Instant::now() > init_deadline {
                return Err("Initialization timeout (60s) - Claude CLI did not respond".to_string());
            }
            thread::sleep(Duration::from_millis(50));
        }
        // stderr_handle is only consumed in the early-exit error branch above;
        // reaching this point means initialization succeeded and the handle is still present.
        let stderr_handle = stderr_handle
            .ok_or_else(|| "Internal error: stderr handle consumed unexpectedly".to_string())?;

        // Compute holder_name (matches dispatcher.rs:398-404's derivation
        // for file-lock event emits). For workflow sessions this is the
        // human-readable `session_name`; for terminal-launched sessions
        // (no session_ctx) it falls back to the session_id, which equals
        // the task_run_id in that path.
        let holder_name = session_ctx
            .as_ref()
            .map(|c| c.session_name.clone())
            .unwrap_or_else(|| session_id.to_string());

        // Phase 1b — `session_started` milestone (no-op unless gate ON). Emit
        // once the init handshake has completed so the line reflects a live,
        // ready session rather than one that may still fail to initialize.
        if let Some(emitter) = agent_log_emitter.as_ref() {
            emitter.started(&holder_name);
        }

        Ok(Self {
            session_id: session_id.to_string(),
            holder_name,
            state_tracker,
            stdin_writer,
            pending_messages,
            turns,
            accumulated_output,
            user_has_interacted,
            child_pid,
            last_activity,
            has_output,
            stop_heartbeat: Some(stop_tx),
            stdout_join: Mutex::new(Some(stdout_handle)),
            stderr_join: Mutex::new(Some(stderr_handle)),
            heartbeat_join: Mutex::new(Some(heartbeat_handle)),
            finding_join: Mutex::new(Some(finding_handle)),
            progress_join: Mutex::new(Some(progress_handle)),
            shared_output_buf,
            #[cfg(target_os = "windows")]
            stdout_raw_handle,
            pid_tracker,
            completion_tx: Mutex::new(None),
            persisted_output_len,
            turn_persist_tx: turn_persist_tx_option,
            worktree,
            federation_ctx,
            isolated_edit_ctx: Arc::new(Mutex::new(None)),
            agent_log_emitter,
            permissions,
            account: carried_account,
            recovery_owned_by_caller,
        })
    }

    /// This spawn's account, resolved ONCE through the one resolver: the
    /// session ctx's [`AccountChoice`](crate::ai_provider::AccountChoice) when
    /// it carries one, else a fresh `pick()` of this spawn's own — unless the
    /// ctx asks to inherit the ambient account (`inherit_ambient_account`, an
    /// ambient `--resume`), which takes no pick and resolves the no-choice
    /// arm. `pick` is `pick_best_account` in production; a parameter so a test
    /// can race a sibling's draw against it.
    pub(crate) fn resolve_account(
        cli_settings: &crate::settings::ClaudeCliSettings,
        session_ctx: Option<&AiSessionContext>,
        pick: impl FnOnce() -> Option<String>,
    ) -> crate::ai_provider::ResolvedSpawnAccount {
        let account = session_ctx.and_then(|c| c.account.clone());
        let inherit_ambient =
            account.is_none() && session_ctx.is_some_and(|c| c.inherit_ambient_account);
        crate::ai_provider::resolve_spawn_account_choice(cli_settings, account, || {
            if inherit_ambient {
                None
            } else {
                pick()
            }
        })
    }

    /// How a respawn of this session re-carries the account it resolved: a
    /// caller PIN stays `Pinned` (the caller's decision, still reported as a
    /// pin), and anything else — the runner's own pick or fallback — becomes
    /// `Picked`, so the respawn re-checks its credentials and `.pin()` does not
    /// report the runner's choice as a caller's. `None` when the child
    /// inherited the ambient default.
    pub(crate) fn carried_account(
        resolved: &crate::ai_provider::ResolvedSpawnAccount,
    ) -> Option<crate::ai_provider::AccountChoice> {
        use crate::ai_provider::AccountChoice;
        let dir = resolved.dir.clone()?;
        Some(match resolved.choice {
            Some(AccountChoice::Pinned(_)) => AccountChoice::Pinned(dir),
            _ => AccountChoice::Picked(dir),
        })
    }

    /// Bridge sync → async for the observable-bridge calls made from
    /// the spawn site (pull / start_watcher) and the wait-for-child
    /// thread (stop_watcher / reconcile). Prefers the caller's tokio
    /// runtime when one exists (we're typically inside Tauri's), falls
    /// back to Tauri's process-wide runtime for std-thread callers.
    pub(super) fn block_on_async<F: std::future::Future>(fut: F) -> F::Output {
        match tokio::runtime::Handle::try_current() {
            Ok(rt) => tokio::task::block_in_place(|| rt.block_on(fut)),
            Err(_) => tauri::async_runtime::block_on(fut),
        }
    }

    /// Get the current session state.
    pub fn state(&self) -> SessionState {
        self.state_tracker.get()
    }

    /// Get the session ID.
    pub fn session_id(&self) -> &str {
        &self.session_id
    }

    /// Get the child process PID.
    pub fn pid(&self) -> u32 {
        self.child_pid
    }

    /// Get the last-activity tracker Arc (for Doctor health monitoring).
    pub fn last_activity_tracker(&self) -> Arc<AtomicU64> {
        self.last_activity.clone()
    }

    /// Friendly display name for this session.
    ///
    /// This is the same string the file-lock dispatcher emits as
    /// `holder_name` on `file-lock-*` events (see
    /// `claude_session/dispatcher.rs:398-404`): for workflow-spawned
    /// sessions it is `AiSessionContext::session_name` (e.g.
    /// `"My Workflow - Iteration 3"`); for terminal-launched sessions
    /// it falls back to `session_id`.
    pub fn holder_name(&self) -> &str {
        &self.holder_name
    }

    /// The caller recovers this session itself (the conductor fails the
    /// subtask, a workflow phase retries), so a crash is recorded but the
    /// runner does not restart it: that would leave a live agent on work its
    /// caller has already written off. Call it right after [`Self::spawn`].
    pub fn mark_recovery_owned_by_caller(&self) {
        self.recovery_owned_by_caller.store(true, Ordering::SeqCst);
    }

    /// Whether a user has interacted with this session.
    pub fn has_user_interacted(&self) -> bool {
        self.user_has_interacted.load(Ordering::Relaxed)
    }

    /// Get a reference to this session's worktree metadata, if any.
    ///
    /// Returns `None` for sessions running in the original working directory.
    /// Returns `Some(&info)` after `promote_to_worktree()` has succeeded — the
    /// CLI process for this session has its `cwd` set to `info.path`.
    ///
    /// Phase 3 callers in dispatcher.rs use this to scope file-registry
    /// entries: `session.worktree().map(|w| w.id.clone())`.
    pub fn worktree(&self) -> Option<&WorktreeInfo> {
        self.worktree.as_ref()
    }

    /// The worktree paths of the `IsolatedEditContext` parked on this session
    /// by [`Self::set_isolated_edit_ctx`], or empty when none is parked.
    ///
    /// Distinct from [`Self::worktree`]: an orchestration worker
    /// (`dispatch_subtask`) and a resumed chat session are SPAWNED in their
    /// allocated worktree rather than promoted into it, so the path lives only
    /// on the parked context. A `shared_branch` row also names the canonical
    /// checkout here, so a caller that needs "this session's own allocation"
    /// must filter — see `SessionManager::task_run_id_for_workdir`.
    pub fn isolated_worktree_paths(&self) -> Vec<PathBuf> {
        self.isolated_edit_ctx
            .lock()
            .ok()
            .and_then(|slot| slot.as_ref().map(parked_worktree_paths))
            .unwrap_or_default()
    }

    /// Send the initial prompt to start the first turn.
    /// Transitions from Ready to Processing.
    pub fn send_initial_prompt(&self, prompt: Outgoing) -> Result<(), String> {
        let chars = prompt.text().len();
        self.turns.start_first(prompt)?;
        info!(
            "Sent initial prompt ({chars} chars), session {} -> Processing",
            self.session_id
        );

        Ok(())
    }

    /// Send a user message. If Ready, sends immediately. If Processing, queues it.
    /// Returns true if sent immediately, false if queued. Callers go through
    /// [`super::SessionManager::send_user_message`], which adds the context
    /// waiting for this session's next message.
    pub(super) fn send_user_message(&self, message: Outgoing) -> Result<bool, String> {
        let chars = message.text().len();
        let sent = self.turns.send_or_queue(message)?;
        if sent {
            info!(
                "Sent user message immediately ({chars} chars), session {} -> Processing",
                self.session_id
            );
        }
        Ok(sent)
    }

    /// This session's permission posture.
    pub fn permission_mode(&self) -> crate::session::launch_spec::PermissionMode {
        self.permissions.mode()
    }

    /// The permission requests waiting on the operator, oldest first. Empty
    /// for a bypass session, which never parks one.
    pub fn pending_permissions(&self) -> Vec<super::permission::PermissionRequestNotice> {
        self.permissions.pending()
    }

    /// Answer parked permission request `request_id`. A deny that asks for it
    /// is followed by the session's ordinary interrupt; the answer stands even
    /// when that interrupt cannot be sent (the turn may already be ending), and
    /// the returned notice says whether it was.
    pub fn respond_permission(
        &self,
        request_id: &str,
        decision: super::permission::PermissionDecision,
    ) -> Result<PermissionResponseOutcome, String> {
        let resolved = self.permissions.respond(request_id, decision)?;
        let interrupt_error = if resolved.interrupt {
            self.interrupt().err()
        } else {
            None
        };
        if let Some(e) = &interrupt_error {
            warn!(
                "Permission deny on session {} asked to interrupt, and the interrupt was not sent: {}",
                self.session_id, e
            );
        }
        Ok(PermissionResponseOutcome {
            resolved,
            interrupt_error,
        })
    }

    /// Send an interrupt request.
    pub fn interrupt(&self) -> Result<(), String> {
        let request_id = next_request_id();
        let interrupt_msg = OutgoingControlRequest::interrupt(&request_id);
        send_interrupt(&self.permissions, &self.turns, &self.state_tracker, || {
            self.stdin_writer.write_message(&interrupt_msg)
        })?;

        info!(
            "Sent interrupt request (id: {}) to session {}",
            request_id, self.session_id
        );
        Ok(())
    }

    /// Get the accumulated output text.
    pub fn get_output(&self) -> String {
        self.accumulated_output
            .lock()
            .map(|buf| buf.clone())
            .unwrap_or_default()
    }

    /// Wait for the session to reach a terminal state.
    /// Returns (success, accumulated_output).
    pub fn wait_for_completion(&self, timeout: Option<Duration>) -> Result<(bool, String), String> {
        let deadline = timeout.map(|t| Instant::now() + t);
        let mut was_processing = self.state_tracker.get() == SessionState::Processing;

        loop {
            let state = self.state_tracker.get();
            if state == SessionState::Closed {
                // Use shared_output_buf rather than accumulated_output, which is
                // drained after each turn for memory efficiency. The shared buffer
                // contains the last synced snapshot from the stdout reader thread.
                let output = self
                    .shared_output_buf
                    .lock()
                    .map(|s| s.clone())
                    .unwrap_or_default();
                // Consider it successful if we got output
                let success = !output.is_empty();
                return Ok((success, output));
            }

            // In interactive mode, Claude CLI stays alive after sending a result
            // (state goes Processing -> Ready). If we were processing and now we're
            // Ready with no pending messages and no user interaction, close stdin to
            // signal Claude to exit. The child waiter thread will then set Closed.
            if was_processing && state == SessionState::Ready {
                let has_pending = self
                    .pending_messages
                    .lock()
                    .map(|q| !q.is_empty())
                    .unwrap_or(false);
                let user_interacted = self.user_has_interacted.load(Ordering::Relaxed);

                if !has_pending && !user_interacted {
                    info!(
                        "Session {} turn completed (Processing -> Ready), closing stdin to exit CLI",
                        self.session_id
                    );
                    self.stdin_writer.close();
                    // Reset flag and continue waiting for Closed state
                    was_processing = false;
                }
            }

            if state == SessionState::Processing {
                was_processing = true;
            }

            if let Some(deadline) = deadline {
                if Instant::now() > deadline {
                    warn!(
                        "Session {} wait timeout, current state: {}",
                        self.session_id, state
                    );
                    // Return what we have
                    let output = self
                        .shared_output_buf
                        .lock()
                        .map(|s| s.clone())
                        .unwrap_or_default();
                    return Ok((false, output));
                }
            }

            thread::sleep(Duration::from_millis(100));
        }
    }

    /// Flush any unpersisted accumulated output to `output_log` WITHOUT
    /// closing the session.
    ///
    /// Used by the graceful-drain sequence (`crate::drain`) to ensure an
    /// in-flight turn's text reaches the DB before a planned restart, so the
    /// resume replay sees it. Idempotent vs. the dispatcher's own per-turn
    /// flush (both guard on `persisted_output_len`): a turn that already
    /// checkpointed Processing → Ready flushes nothing extra here.
    ///
    /// Mirrors the flush block in [`Self::close`], but leaves stdin, the state
    /// machine, and the persister thread alive — the session keeps running
    /// until the seam's `close_all_sessions` tears it down.
    #[expect(
        clippy::string_slice,
        reason = "legacy str byte slice — migrate to str::get / char_indices / str_utils::truncate_str; plan 2026-09-14-runner-str-byte-slice-class-has-no-lint-gate"
    )]
    pub fn flush_pending_output(&self) {
        if let Some(ref tx) = self.turn_persist_tx {
            if let Ok(buf) = self.accumulated_output.lock() {
                // Reserve the persisted region atomically so a concurrent
                // dispatcher flush for the same content can't double-send.
                let persisted = self.persisted_output_len.swap(usize::MAX, Ordering::SeqCst);
                if buf.len() > persisted && persisted != usize::MAX {
                    let delta = buf[persisted..].to_string();
                    if !delta.trim().is_empty() {
                        tx.send(delta);
                    }
                }
                // Do NOT clear the buffer — the session stays alive and may
                // produce more output before the seam closes it (close() will
                // flush the remainder and clear).
            }
        }
    }

    /// How many output deltas this session has handed to the persister thread
    /// but which have not yet been written to `output_log`.
    ///
    /// Always `0` for a session with no `session_ctx` (nothing is persisted for
    /// those at all).
    pub fn pending_persist_count(&self) -> usize {
        self.turn_persist_tx
            .as_ref()
            .map(|tx| tx.pending())
            .unwrap_or(0)
    }

    /// Block until every delta this session has flushed has actually reached
    /// `output_log`, or `deadline` passes.
    ///
    /// Returns `true` if the queue drained, `false` on timeout. This is the
    /// bounded stand-in for joining the never-joined persister thread (see
    /// [`TurnPersistSender`]): without it, `drain` reports a session as drained
    /// the moment it *enqueues* the delta, and `std::process::exit(0)` then
    /// throws the queue away. Callers must treat `false` as "this session's
    /// tail output was NOT persisted".
    pub fn await_persisted(&self, deadline: Instant) -> bool {
        const POLL: Duration = Duration::from_millis(20);
        loop {
            if self.pending_persist_count() == 0 {
                return true;
            }
            if Instant::now() >= deadline {
                return false;
            }
            thread::sleep(POLL);
        }
    }

    /// Gracefully close the session.
    /// Worktree-isolation Phase 3 — park the `IsolatedEditContext` returned
    /// by `agent_worktree::isolated_edit::acquire` (during resume re-acquire)
    /// so its heartbeat task + coord claim live exactly as long as this
    /// session. The slot is cleared in `close()` (and on `Drop`), which drops
    /// the context and fires the best-effort claim release. Mirrors
    /// `TerminalSession::set_isolated_edit_ctx`.
    pub fn set_isolated_edit_ctx(
        &self,
        ctx: crate::agent_worktree::isolated_edit::IsolatedEditContext,
    ) {
        if let Ok(mut slot) = self.isolated_edit_ctx.lock() {
            *slot = Some(ctx);
        }
    }

    /// Take the parked `IsolatedEditContext` back off this session, leaving
    /// the slot empty, so a later `close()` / `Drop` does not release it.
    /// Mirrors `TerminalSession::take_isolated_edit_ctx`. Used by a door whose
    /// spawn failed after parking it, to hand the allocation to
    /// `IsolatedEditContext::remove_unspawned` (which reports it) instead of
    /// letting the close drop it unreported.
    pub fn take_isolated_edit_ctx(
        &self,
    ) -> Option<crate::agent_worktree::isolated_edit::IsolatedEditContext> {
        self.isolated_edit_ctx
            .lock()
            .ok()
            .and_then(|mut slot| slot.take())
    }

    /// `(worktree_path, parent_sha)` of every coord-allocated worktree the
    /// parked `IsolatedEditContext` holds; empty for a fresh or
    /// shared-checkout session. Mirrors `TerminalSession::allocation_bases`.
    pub fn allocation_bases(&self) -> Vec<(std::path::PathBuf, String)> {
        self.isolated_edit_ctx
            .lock()
            .ok()
            .and_then(|slot| slot.as_ref().map(|ctx| ctx.allocation_bases()))
            .unwrap_or_default()
    }

    #[expect(
        clippy::string_slice,
        reason = "legacy str byte slice — migrate to str::get / char_indices / str_utils::truncate_str; plan 2026-09-14-runner-str-byte-slice-class-has-no-lint-gate"
    )]
    pub fn close(&self) -> Result<(), String> {
        info!("Closing session {}", self.session_id);

        // Nothing parked can be answered once the CLI is gone.
        self.permissions.end_session("the session was closed");

        // Worktree-isolation Phase 3 — drop the re-acquired isolated edit
        // context first so the claim-release fire-and-forget posts ahead of
        // the rest of teardown (release uses tokio::spawn; running it before
        // we tear down stdin/threads makes ordering observable in coord audit
        // logs). No-op for fresh / shared-checkout sessions (slot is None).
        if let Ok(mut slot) = self.isolated_edit_ctx.lock() {
            slot.take();
        }

        // Stop heartbeat
        if let Some(ref tx) = self.stop_heartbeat {
            let _ = tx.send(());
        }

        // Flush any remaining unpersisted output before closing.
        // Set persisted_output_len to MAX first to prevent the dispatcher from
        // also sending a delta for the same content (race with stdout thread).
        if let Some(ref tx) = self.turn_persist_tx {
            if let Ok(mut buf) = self.accumulated_output.lock() {
                let persisted = self.persisted_output_len.swap(usize::MAX, Ordering::SeqCst);
                if buf.len() > persisted {
                    let delta = buf[persisted..].to_string();
                    if !delta.trim().is_empty() {
                        tx.send(delta);
                    }
                }
                buf.clear(); // Free memory on close
            }
            // Note: the sender is dropped when the ClaudeSession struct is dropped,
            // which terminates the persister thread after it processes pending messages.
        }

        // Closed, then EOF to the CLI — see `mark_closed_then_close_input`.
        mark_closed_then_close_input(&self.state_tracker, || self.stdin_writer.close());

        // Close stdout pipe on Windows to unblock reader thread
        #[cfg(target_os = "windows")]
        if let Some(raw_handle) = self.stdout_raw_handle {
            unsafe {
                windows_sys::Win32::Foundation::CloseHandle(
                    raw_handle as windows_sys::Win32::Foundation::HANDLE,
                );
            }
        }

        info!("Session {} closed", self.session_id);
        Ok(())
    }

    /// Read this session's conversation from its task output log in PG.
    ///
    /// Shared by `restart_in_place` (failure recovery) and
    /// `promote_to_worktree` (worktree promotion) — both kill-and-respawn the
    /// CLI process and need to give the new instance the prior conversation.
    ///
    /// Returns:
    /// - `Ok(Some(turns))` — there is history, to replay as the first prompt.
    /// - `Ok(None)` — no `session_ctx`, empty output_log, or no parseable turns.
    /// - `Err(BuildReplayErr::NoPg)` — PG global isn't initialized; caller
    ///   typically aborts the respawn since persistence won't work either way.
    fn stored_conversation(
        session_id: &str,
        session_ctx: Option<&AiSessionContext>,
    ) -> Result<Option<Vec<super::resume::ConversationTurn>>, BuildReplayErr> {
        use crate::claude_session::resume::parse_conversation;

        let ctx = match session_ctx {
            Some(c) => c,
            None => return Ok(None),
        };

        let task_run_id = ctx.task_run_id();
        let pg = match crate::database::pg::PgDb::try_global() {
            Some(pg) => pg,
            None => return Err(BuildReplayErr::NoPg),
        };

        let output_log =
            tauri::async_runtime::block_on(pg.get_task_output(task_run_id)).unwrap_or_default();

        if output_log.is_empty() {
            info!(
                "No conversation history to replay for session {}",
                session_id
            );
            return Ok(None);
        }

        let turns = parse_conversation(&output_log);
        if turns.is_empty() {
            return Ok(None);
        }

        info!(
            "Read the stored conversation of session {} ({} turns)",
            session_id,
            turns.len()
        );
        Ok(Some(turns))
    }

    /// Promote a running session into an isolated git worktree.
    ///
    /// Sequence:
    /// 1. Guard against double-promotion (early return if `worktree.is_some()`).
    /// 2. Transition state Ready -> Promoting.
    /// 3. Create the worktree on disk via `crate::worktree::create_worktree`.
    /// 4. Persist a `worktrees` row (id = session_id + "-wt") via PG.
    /// 5. Read the conversation history (shared helper).
    /// 6. Close the existing CLI process (cwd is immutable — kill + respawn).
    /// 7. Spawn a fresh CLI with `cwd = worktree.path` and `worktree = Some(...)`.
    /// 8. Replay it so the user does not lose context, without the messages that
    ///    still wait in `session_manager` for the next one.
    /// 9. Swap the new session into `*self` (state ends in Ready via spawn handshake).
    ///
    /// Phase 4 will expose this via an MCP command. Phase 3's dispatcher reads
    /// `self.worktree()` so file-registry entries are scoped to the worktree.
    pub async fn promote_to_worktree(
        &mut self,
        repo_path: &Path,
        app_handle: &tauri::AppHandle,
        session_ctx: Option<AiSessionContext>,
        session_manager: &super::SessionManager,
    ) -> Result<WorktreeInfo, String> {
        // 1. Already promoted? Return existing metadata unchanged.
        if let Some(existing) = &self.worktree {
            info!(
                "Session {} already promoted to worktree {} (branch={}); skipping",
                self.session_id, existing.id, existing.branch
            );
            return Ok(existing.clone());
        }

        // 2. Transition Ready -> Promoting (other states are user errors).
        self.state_tracker
            .transition(SessionState::Promoting)
            .map_err(|e| format!("promote_to_worktree: {}", e))?;

        // 3. Create the worktree on disk. Branch name is derived from session_id.
        let create_result =
            crate::worktree::create_worktree(repo_path, &self.session_id, &self.session_id)
                .map_err(|e| {
                    // Try to roll the state back so the session can keep working.
                    let _ = self.state_tracker.transition(SessionState::Ready);
                    format!("worktree creation failed: {}", e)
                })?;

        let worktree_id = format!("{}-wt", self.session_id);
        let worktree_path = create_result.worktree_path.clone();
        let worktree_path_str = worktree_path.to_string_lossy().to_string();
        let branch_name = create_result.branch_name.clone();

        // 4. Persist the worktree row. Best-effort: if PG fails we still proceed,
        //    but log loudly — without a row Phase 3's file-registry scoping is
        //    a no-op for this session.
        let task_run_id = session_ctx.as_ref().map(|c| c.task_run_id().to_string());
        let now = chrono::Utc::now().to_rfc3339();
        let record = crate::worktree::WorktreeRecord {
            id: worktree_id.clone(),
            worktree_path: worktree_path_str.clone(),
            branch_name: branch_name.clone(),
            source_branch: create_result.source_branch.clone(),
            source_commit: create_result.source_commit.clone(),
            repo_path: repo_path.to_string_lossy().to_string(),
            task_run_id,
            workflow_name: Some(self.session_id.clone()),
            status: crate::worktree::WorktreeStatus::Active,
            created_at: now.clone(),
            updated_at: now,
        };
        if let Some(pg) = crate::database::pg::PgDb::try_global() {
            if let Err(e) = pg.insert_worktree(&record).await {
                warn!(
                    "promote_to_worktree: failed to persist worktrees row {}: {}",
                    worktree_id, e
                );
            }
        } else {
            warn!(
                "promote_to_worktree: no PG global; worktrees row {} not persisted",
                worktree_id
            );
        }

        let info = WorktreeInfo {
            id: worktree_id,
            path: worktree_path,
            branch: branch_name,
        };

        // 5. Read prior conversation so the new CLI can replay it.
        let history = match Self::stored_conversation(&self.session_id, session_ctx.as_ref()) {
            Ok(turns) => turns,
            Err(BuildReplayErr::NoPg) => {
                warn!(
                    "promote_to_worktree: no PG; respawning without replay context for {}",
                    self.session_id
                );
                None
            }
        };

        // 6. Kill the existing CLI. cwd is immutable; this is the only way to
        //    move the process into the worktree.
        if let Err(e) = self.close() {
            warn!(
                "promote_to_worktree: close() returned {} (continuing anyway)",
                e
            );
        }

        // 7. Spawn a fresh CLI with cwd = worktree.path and worktree metadata,
        //    on the SAME account this session ran under: promotion moves the
        //    process, not the conversation, so it must not take a fresh draw.
        //    See `promotion_session_ctx`.
        let session_ctx = Self::promotion_session_ctx(self.account.clone(), session_ctx);
        let session_id = self.session_id.clone();
        let new_session = Self::spawn(
            &worktree_path_str,
            &session_id,
            app_handle,
            session_ctx,
            None, // finding_ctx — re-attached by caller if needed
            None, // progress_ctx
            self.pid_tracker.clone(),
            None, // model_override
            Some(info.clone()),
            None, // tool_policy — worktree promotion preserves the original spawn's policy state
            None, // cli_session_ctx — promotion changes cwd + does its own replay; no --resume
            // Carry the agent_logs emitter (same coord agent_id) across the
            // respawn so promotion is continuous on the dashboard. The handle is
            // a cheap clone over the same emitter service; `None` stays a no-op.
            self.agent_log_emitter.clone(),
            // Promotion moves the process, never its permission posture.
            self.permissions.mode(),
        )
        .map_err(|e| format!("promote_to_worktree: respawn failed: {}", e))?;
        if self.recovery_owned_by_caller.load(Ordering::SeqCst) {
            new_session.mark_recovery_owned_by_caller();
        }

        // 8. Replay history, if any, BEFORE swapping into self. This way if the
        //    initial prompt fails we know the in-place swap hasn't happened yet
        //    and the caller gets a clean error.
        if let Some(turns) = &history {
            if let Err(e) = restored_conversation::replay_after_promotion(
                session_manager,
                &self.session_id,
                turns,
                |replay| new_session.send_initial_prompt(replay),
            ) {
                warn!(
                    "promote_to_worktree: failed to send replay prompt: {} (proceeding)",
                    e
                );
            }
        }

        // 9. Swap into self. The old struct's Drop runs, but state is already
        //    Closed (force_close in close()), so it's a no-op.
        *self = new_session;

        info!(
            "Session {} promoted to worktree {} (branch={}, path={})",
            self.session_id, info.id, info.branch, worktree_path_str
        );

        Ok(info)
    }

    /// The session ctx a worktree promotion respawns with, so it runs on the
    /// SAME account the session ran under rather than a fresh draw. A caller
    /// pin stays a pin; the runner's own pick is re-carried as `Picked`, so
    /// its credentials are re-checked; and a session whose child inherited the
    /// ambient default (`carried` is `None`) asks to inherit it again
    /// (`inherit_ambient_account`), so the respawn takes no pick. With no ctx
    /// at all there is nothing to carry the flag, and the respawn resolves as
    /// any ctx-less spawn does. PURE.
    pub(crate) fn promotion_session_ctx(
        carried: Option<crate::ai_provider::AccountChoice>,
        session_ctx: Option<AiSessionContext>,
    ) -> Option<AiSessionContext> {
        session_ctx.map(|mut ctx| {
            match carried {
                Some(account) => {
                    ctx.account = Some(account);
                    ctx.inherit_ambient_account = false;
                }
                None => {
                    ctx.account = None;
                    ctx.inherit_ambient_account = true;
                }
            }
            ctx
        })
    }

    /// Which account a rate-limit restart rotates away from, and to.
    ///
    /// The limited account is the dir the child RAN UNDER: `limited_config_dir`
    /// when the spawn set one, else (`None` — e.g. a session resumed via
    /// `ResumeAccount::Ambient`) the ambient default it inherited, so that dir
    /// is cooled when it is a roster account instead of the restart giving up.
    /// `rotate` is `rotate_account_on_rate_limit` in production. Returns
    /// `(limited, rotated_to)`, or `None` when no dir is nameable or no
    /// alternative account exists.
    pub(crate) fn rate_limit_rotation(
        limited_config_dir: Option<&str>,
        ambient: Option<std::path::PathBuf>,
        rotate: impl FnOnce(Option<&str>) -> Option<String>,
    ) -> Option<(String, String)> {
        let limited =
            crate::terminal::transcript::child_config_dir_with(limited_config_dir, ambient)?;
        let rotated = rotate(Some(&limited))?;
        Some((limited, rotated))
    }

    /// Restart an exited session in place, under the same id, with its
    /// conversation — the structured lane's recovery mechanism, driven by
    /// `session::failure_recovery`'s table.
    ///
    /// With `rotate_account` it first moves off the account THIS session ran
    /// under ([`Self::rate_limit_rotation`]: `account`, else the ambient
    /// default it inherited): that is the `migrate_account` policy's
    /// structured-lane arm (quota or budget exhausted), and the respawn carries
    /// the rotated-to account as `Picked`. Without it the session stays on its
    /// own account: the `backoff_then_retry` and `resume_same_id` arms, because
    /// no account switch fixes a rate limit, an overload or a lost process.
    ///
    /// On its own account the restart resumes the dead child's CLI session, so
    /// the CLI id stays the same and chat boot recovery later finds every turn.
    /// Otherwise it replays the history in the DB output_log
    /// ([`restored_conversation`]). It re-registers the new ClaudeSession in
    /// the SessionManager.
    fn restart_in_place(dead: &StructuredLaneRestart, rotate_account: bool) -> Result<(), String> {
        use crate::ai_provider::{rotate_account_on_rate_limit, AccountChoice};
        use tauri::Manager;

        let app_handle = &dead.app;
        let session_id = dead.session_id.as_str();
        let session_ctx = dead.session_ctx.as_ref();
        let sm = app_handle
            .try_state::<Arc<crate::claude_session::manager::SessionManager>>()
            .ok_or("SessionManager not available for restart")?
            .inner()
            .clone();

        // 1. Rotate away from the account this session ran under, when the
        //    failure is the account's — for a child that inherited the ambient
        //    default, that default dir. Never for a restart nobody wants any
        //    more: rotation cools an account and moves the runner's own, so an
        //    abandoned restart must not do it.
        let ran_under = dead.account.as_ref().map(AccountChoice::dir);
        let rotated = rotate_if_still_wanted(
            rotate_account,
            || Self::restart_still_wanted(&sm, session_id, &dead.dead_instance),
            || {
                Self::rate_limit_rotation(
                    ran_under,
                    crate::terminal::transcript::ambient_claude_config_dir(),
                    rotate_account_on_rate_limit,
                )
            },
        )?;
        if let (None, Some((limited, _))) = (ran_under, &rotated) {
            info!(
                "Session {}: ran under the ambient default {} (no CLAUDE_CONFIG_DIR); rotated away from it",
                session_id, limited
            );
        }

        // 2. Where the conversation comes from.
        let conversation = restored_conversation::choose(
            rotate_account,
            dead.cause,
            || {
                crate::terminal::transcript::resume_account_on_this_machine(
                    crate::terminal::transcript::child_config_dir(ran_under).as_deref(),
                    &dead.working_dir,
                    &dead.cli_session_id,
                    &crate::settings::get_ai_settings().claude_cli,
                )
                .into_session_account()
                .map(|(account, _inherit_ambient)| account)
            },
            || {
                Self::stored_conversation(session_id, session_ctx).map_err(
                    |BuildReplayErr::NoPg| {
                        "no PG connection for reading conversation history".to_string()
                    },
                )
            },
        )?;

        // The account the respawn carries — never re-read from the shared
        // resolved dir, which a sibling's pick may already have rewritten. A
        // resume must run where its transcript is; a rotation is the runner's
        // own choice, so it rides as `Picked` (credentials re-checked, not
        // reported as a caller pin).
        let cli_session_ctx = conversation.cli_session(&dead.cli_session_id);
        let resumes = cli_session_ctx.is_some();
        let carried = match (&conversation, rotated) {
            (Conversation::Resumed(account), _) => account.clone(),
            (_, Some((_, new_config_dir))) => Some(AccountChoice::Picked(new_config_dir)),
            (_, None) => dead.account.clone(),
        };
        let config_dir = carried
            .as_ref()
            .map_or("the ambient default", AccountChoice::dir)
            .to_string();
        let label = std::path::Path::new(&config_dir)
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or(&config_dir)
            .to_string();
        info!(
            "Session {}: restarting in place on account '{}' (rotated={}, resumes CLI session={})",
            session_id, label, rotate_account, resumes
        );

        // 3. Spawn new session
        //    With no session ctx there is no carrier for the account; a replay
        //    then takes its own fresh pick, which cannot land on a just-cooled
        //    account unless every account is. A resume cannot: it finds its
        //    conversation on one account only, so that one is named here.
        let account_ctx = match session_ctx {
            Some(ctx) => Some(ctx.clone()),
            None if resumes => Some(AiSessionContext::for_session(session_id, session_id)),
            None => None,
        };
        let account_ctx = Self::promotion_session_ctx(carried, account_ctx);
        let new_session_ctx = session_ctx.and(account_ctx.clone());
        let new_session = match Self::spawn_body(
            &dead.working_dir,
            session_id,
            app_handle,
            new_session_ctx,
            None, // finding_ctx
            None, // progress_ctx
            None, // pid_tracker
            None, // model_override
            None, // worktree (an in-place restart preserves the original cwd)
            None, // tool_policy (an in-place restart preserves the original policy-less spawn)
            cli_session_ctx.as_ref(),
            // agent_log_emitter — this associated fn has no `self` handle to the
            // emitter; a restart is a fresh process and the prior waiter
            // already emitted `session_closed`. No-op here.
            None,
            account_ctx.as_ref(),
            &std::cell::Cell::new(false), // nothing here was allocated for the child
            // The restarted process keeps the dead one's posture.
            dead.permission.clone(),
        ) {
            Ok(s) => Arc::new(s),
            Err(e) => {
                if let Some(ctx) = session_ctx {
                    let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                        emit_ai_output(
                            app_handle,
                            &format!("Failed to restart session: {}", e),
                            "error",
                            None,
                            Some(ctx),
                        );
                    }));
                }
                return Err(format!("restart spawn failed: {e}"));
            }
        };
        if dead.recovery_owned_by_caller {
            new_session.mark_recovery_owned_by_caller();
        }

        // Swap the dead instance for the new one under the same id — only if
        // the dead instance is STILL what is registered — and only THEN send
        // anything. The spawn above waits up to a minute for `initialize`;
        // an operator who closed the session in that time must neither find
        // it resurrected nor have it run one more turn.
        //
        // The new session is reachable as soon as it is swapped in, so its
        // turns are held until it has been given what the dead one was owed.
        let hold = new_session
            .turns
            .hold()
            .ok_or("the replacement's turns are already held")?;
        let undelivered = dead.turns.take_undelivered();
        let message_count = undelivered.messages.len();
        let delivery = restored_conversation::delivery(
            &conversation,
            dead.cause,
            undelivered,
            &sm.waiting_stored_texts(session_id),
        );
        commit_restart(
            || Self::restart_still_wanted(&sm, session_id, &dead.dead_instance),
            || {
                let replaced = sm.replace_if(session_id, new_session.clone(), |current| {
                    let swap = current.is_instance(&dead.dead_instance);
                    if swap {
                        // Here nobody can reach the new session yet, so the first
                        // message to it takes all of this along.
                        delivery.park(&conversation, &sm, session_id);
                    }
                    swap
                })?;
                // Still the same worktree, so the claim on it must live on.
                move_parked(&replaced.isolated_edit_ctx, &new_session.isolated_edit_ctx);
                Ok(())
            },
            || {
                if let Some(prompt) = &delivery.turn {
                    if let Err(e) = hold.start(prompt, delivery.if_unread.clone()) {
                        warn!("Failed to send the restarted session its prompt: {}", e);
                    }
                }
            },
            || {
                if message_count > 0 {
                    warn!(
                        "Session {session_id} was not restarted; {message_count} message(s) its \
                         CLI never processed are lost"
                    );
                }
                let _ = new_session.close();
            },
        )?;
        drop(hold);

        // The dead process's exit ended the session's run; this one is the next.
        crate::session::run_record_emitter::agentic_successor_registered(session_id, || {
            sm.holds_live_session(session_id)
        });

        // The notice first, the state last: a client that takes output as an
        // answer in progress stays busy on any text that follows `ready`.
        if let Some(ctx) = session_ctx {
            let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                emit_ai_output(
                    app_handle,
                    &restart_notice(&label, &conversation, &delivery),
                    "status",
                    None,
                    Some(ctx),
                );
            }));
        }
        crate::commands::ai_session::emit_session_state_ex(
            app_handle,
            session_id,
            session_id,
            new_session.state(),
            true, // resumed flag
        );

        info!(
            "Session {} successfully restarted on account '{}'",
            session_id, label
        );
        Ok(())
    }

    /// Whether a restart of `session_id` is still wanted: the runner is neither
    /// draining nor quitting (a quit is announced first and drains later, and a
    /// service stop ends the children in between), and `sm` still holds the
    /// instance whose state tracker is
    /// `dead_instance` (the one that failed) under that id. `Err(why)` when the
    /// operator closed the session or something already replaced it.
    fn restart_still_wanted(
        sm: &crate::claude_session::manager::SessionManager,
        session_id: &str,
        dead_instance: &SessionStateTracker,
    ) -> Result<(), String> {
        let registered = sm.get(session_id);
        restart_verdict(
            crate::drain::is_draining() || crate::commands::terminal_windows::is_app_quitting(),
            registered.as_ref().map(|s| &s.state_tracker),
            dead_instance,
        )
    }

    /// Whether this session is the instance `tracker` belongs to.
    pub(crate) fn is_instance(&self, tracker: &SessionStateTracker) -> bool {
        self.state_tracker.same_instance(tracker)
    }

    /// The final env mutations applied to the bidirectional stream-json child
    /// before it is spawned: the resolved-account pin, then the credential
    /// scrub.
    ///
    /// **Highest-consequence seam in the crate.** This session runs with
    /// `--permission-mode bypassPermissions` and writes an on-disk transcript,
    /// so a credential that reaches its env can land in a persisted artifact as
    /// well as in a model context — the habitual
    /// `JWT|KEY|TOKEN|SECRET` redaction filter does not match `PASSWORD`. Name
    /// list and rationale: `crate::terminal::CREDENTIAL_VALUE_ENV_VARS`.
    ///
    /// The scrub is LAST: `CLAUDE_CONFIG_DIR` is the only env set after the
    /// argv/marker block in [`Self::spawn`], and the federation block that runs
    /// between this call and `cmd.spawn()` does I/O only. So the strip is
    /// last-write-wins by construction.
    ///
    /// Extracted from [`Self::spawn`] because that function spawns a real
    /// `claude` and cannot run in a unit test — with the scrub inlined there,
    /// deleting it reddened nothing.
    pub(crate) fn finalize_child_env(
        cmd: &mut std::process::Command,
        effective_config_dir: Option<&str>,
        session_id: &str,
    ) {
        // Set CLAUDE_CONFIG_DIR to the resolved account (for multi-account support).
        if let Some(config_dir) = effective_config_dir {
            info!(
                "Setting CLAUDE_CONFIG_DIR={} for session {}",
                config_dir, session_id
            );
            cmd.env("CLAUDE_CONFIG_DIR", config_dir);
        }

        // Ask the CLI to report its own turn state. Without this env var
        // Claude Code (2.1.285, Phase 2 probe Q2) sends no
        // `system:session_state_changed` frame, and the dispatcher falls back
        // to ending the turn on `result`; with it, `idle` (sent after
        // `result`) ends the turn and `requires_action` marks a pending
        // decision.
        cmd.env(crate::claude_protocol::SESSION_STATE_EVENTS_ENV, "1");

        // Full non-interactive git credential posture — this seam spawns a
        // `claude` that can run `git push`, so without it a credential prompt
        // is an infinite silent hang. One shared list, eight seams; see
        // `credential_helper::non_interactive_git_env`.
        crate::credential_helper::apply_non_interactive_git_env_std(cmd);
        crate::terminal::apply_python_utf8_default_std(cmd);
        crate::terminal::scrub_credential_env_std(cmd);
    }

    /// Internal: wait for child process to exit, and say how it ended.
    fn wait_for_child(mut child: Child, session_id: &str) -> ChildExit {
        loop {
            match child.try_wait() {
                Ok(Some(status)) => {
                    info!("Session {} child process exited: {:?}", session_id, status);
                    return status.into();
                }
                Ok(None) => {
                    thread::sleep(Duration::from_millis(100));
                }
                Err(e) => {
                    error!("Session {} error waiting for child: {}", session_id, e);
                    return ChildExit::WaitFailed;
                }
            }
        }
    }
}

impl Drop for ClaudeSession {
    fn drop(&mut self) {
        // Ensure cleanup on drop
        if self.state_tracker.get() != SessionState::Closed {
            debug!(
                "ClaudeSession::drop - forcing close for {}",
                self.session_id
            );
            let _ = self.close();
        }

        // Remove PID from tracker
        if let Some(ref tracker) = self.pid_tracker {
            if let Ok(mut pids) = tracker.lock() {
                pids.retain(|&p| p != self.child_pid);
            }
        }
    }
}

impl std::fmt::Debug for ClaudeSession {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ClaudeSession")
            .field("session_id", &self.session_id)
            .field("state", &self.state_tracker.get())
            .field("pid", &self.child_pid)
            .field("user_interacted", &self.has_user_interacted())
            .finish()
    }
}

/// The projection [`ClaudeSession::isolated_worktree_paths`] applies to a parked
/// context: every materialized worktree path, in order. A free function so the
/// snapshot loop in `SessionManager::task_run_id_for_workdir` can be tested
/// against real contexts without a live `ClaudeSession`.
pub(crate) fn parked_worktree_paths(
    ctx: &crate::agent_worktree::isolated_edit::IsolatedEditContext,
) -> Vec<PathBuf> {
    ctx.worktrees
        .iter()
        .map(|w| w.worktree_path.clone())
        .collect()
}

/// The decision inside [`ClaudeSession::restart_still_wanted`]: `registered`
/// is the state tracker of whatever `SessionManager` holds under the id now.
fn restart_verdict(
    stopping: bool,
    registered: Option<&SessionStateTracker>,
    dead_instance: &SessionStateTracker,
) -> Result<(), String> {
    if stopping {
        return Err("the runner is shutting down".into());
    }
    match registered {
        None => Err("the session was closed".into()),
        Some(current) if !current.same_instance(dead_instance) => {
            Err("the session was already replaced".into())
        }
        Some(_) => Ok(()),
    }
}

/// Rotate the account (when asked) only while the restart is still wanted.
fn rotate_if_still_wanted<T>(
    rotate_account: bool,
    still_wanted: impl FnOnce() -> Result<(), String>,
    rotate: impl FnOnce() -> Option<T>,
) -> Result<Option<T>, String> {
    if !rotate_account {
        return Ok(None);
    }
    still_wanted()?;
    match rotate() {
        Some(rotated) => Ok(Some(rotated)),
        None => Err("no alternative account available for restart".to_string()),
    }
}

/// Hand what is parked in `from` over to `to` without dropping it.
fn move_parked<T>(from: &Mutex<Option<T>>, to: &Mutex<Option<T>>) {
    let parked = from.lock().unwrap_or_else(|e| e.into_inner()).take();
    if parked.is_some() {
        *to.lock().unwrap_or_else(|e| e.into_inner()) = parked;
    }
}

/// The ordering of a restart's commit: `still_wanted` is asked again, because
/// the spawn before it can take a minute; then `register` (the CAS); `replay`
/// runs only when both succeeded, `abandon` (close the replacement) when either
/// did not. Replaying before the CAS let a session closed during the restart
/// spawn run one more turn (review round 2, M2-residual).
fn commit_restart(
    still_wanted: impl FnOnce() -> Result<(), String>,
    register: impl FnOnce() -> Result<(), String>,
    replay: impl FnOnce(),
    abandon: impl FnOnce(),
) -> Result<(), String> {
    match still_wanted().and_then(|()| register()) {
        Ok(()) => {
            replay();
            Ok(())
        }
        Err(why) => {
            abandon();
            Err(why)
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, Mutex};

    use crate::claude_session::turn_start::test_support::{harness, typed};

    #[test]
    fn a_restart_claims_restored_context_only_when_it_replayed_one() {
        use crate::claude_session::outgoing::{LogCopy, Outgoing};
        use crate::claude_session::restored_conversation::{delivery, Conversation};
        use crate::claude_session::resume::{ConversationTurn, TurnRole};
        use crate::claude_session::turn_start::{CliHistory, Undelivered};
        use crate::session::structured_exit::RestartCause;
        let notice = |conversation: Conversation, cause| {
            let delivery = delivery(&conversation, cause, Undelivered::default(), &[]);
            super::restart_notice("a", &conversation, &delivery)
        };
        let history = || {
            Conversation::Replayed(vec![ConversationTurn {
                role: TurnRole::User,
                content: "history".into(),
            }])
        };
        let named = RestartCause::NamedFailure {
            turn_interrupted: false,
        };

        assert!(notice(history(), named).contains("context restored"));
        assert!(notice(Conversation::Resumed(None), named).contains("context restored"));
        let bare = notice(Conversation::Empty, named);
        assert!(bare.contains("account 'a'"), "{bare}");
        assert!(!bare.contains("context restored"), "{bare}");
        // No turn was running: the history waits for the operator's next message.
        let idle = RestartCause::Crash {
            turn_in_progress: false,
        };
        let waiting = notice(history(), idle);
        assert!(waiting.contains("with your next message"), "{waiting}");
        assert!(!waiting.contains("context restored"), "{waiting}");
        assert!(!waiting.contains("with your next one"), "{waiting}");
        // The CLI never read the only stored message, and the operator pressed
        // stop: the message waits, and the new process was given nothing.
        let told = |cause, undelivered, parked: &[String]| {
            let conversation = history();
            let delivery = delivery(&conversation, cause, undelivered, parked);
            super::restart_notice("a", &conversation, &delivery)
        };
        let unread = |interrupted| Undelivered {
            messages: vec![Outgoing::message("history", LogCopy::Stored)],
            interrupted,
            ..Undelivered::default()
        };
        let stopped = told(named, unread(true), &[]);
        assert!(stopped.contains("with your next message"), "{stopped}");
        assert!(stopped.contains("with your next one"), "{stopped}");
        assert!(!stopped.contains("context restored"), "{stopped}");
        // It still waits when the new process dies idle.
        let again = told(idle, Undelivered::default(), &["history".to_string()]);
        assert!(again.contains("with your next message"), "{again}");
        assert!(!again.contains("context restored"), "{again}");
        // Without the stop it was sent again.
        assert!(told(named, unread(false), &[]).contains("context restored"));
        // No stored conversation can be found, but the old process died before it
        // read the replay it was given: that one is still owed.
        let owed = |interrupted| {
            let replay = Undelivered {
                cli_history: CliHistory::Unread(vec![ConversationTurn {
                    role: TurnRole::User,
                    content: "history".into(),
                }]),
                interrupted,
                ..Undelivered::default()
            };
            let delivery = delivery(&Conversation::Empty, named, replay, &[]);
            super::restart_notice("a", &Conversation::Empty, &delivery)
        };
        assert!(owed(false).contains("context restored"));
        assert!(owed(true).contains("with your next message"));
    }

    /// The restart's `ready` must be the last thing a client hears of it.
    #[test]
    fn a_restart_announces_its_state_after_its_notice() {
        let src = include_str!("session.rs");
        let body = src.split_once("\n    fn restart_in_place(").unwrap().1;
        let notice = body.find("restart_notice(&label").unwrap();
        let state = body.find("emit_session_state_ex(").unwrap();
        assert!(notice < state);
    }

    /// A deliberate close is Closed BEFORE the CLI's stdin closes, so a CLI
    /// that exits on the EOF finds the waiter reading a deliberate close —
    /// never a failure to recover from.
    #[test]
    fn close_marks_the_state_closed_before_the_cli_sees_eof() {
        use super::super::state::{SessionState, SessionStateTracker};
        let state = SessionStateTracker::new();
        let seen = Mutex::new(None);
        super::mark_closed_then_close_input(&state, || {
            *seen.lock().unwrap() = Some(state.get());
        });
        assert_eq!(*seen.lock().unwrap(), Some(SessionState::Closed));
    }

    /// A tracker mid-turn.
    fn processing() -> super::super::state::SessionStateTracker {
        use super::super::state::{SessionState, SessionStateTracker};
        let state = SessionStateTracker::new();
        for s in [
            SessionState::Initializing,
            SessionState::Ready,
            SessionState::Processing,
        ] {
            state.transition(s).unwrap();
        }
        state
    }

    fn parked_broker() -> (
        Arc<crate::claude_session::permission::PermissionBroker>,
        Arc<crate::claude_session::permission::test_support::RecordingResponder>,
    ) {
        use crate::claude_session::permission::{test_support::broker, ControlHandling};
        let (b, out, _sink) = broker(
            crate::session::launch_spec::PermissionMode::Prompt,
            std::time::Duration::from_secs(60),
        );
        assert_eq!(
            b.handle_control_request(&write_request()),
            ControlHandling::Parked
        );
        (b, out)
    }

    fn write_request() -> crate::claude_protocol::types::CliControlRequest {
        write_request_named("req-1")
    }

    fn write_request_named(id: &str) -> crate::claude_protocol::types::CliControlRequest {
        let line = r#"{"type":"control_request","request_id":"ID","request":{"subtype":"can_use_tool","tool_name":"Write","input":{"file_path":"/w/a"},"tool_use_id":"t1"}}"#
            .replace("ID", id);
        crate::claude_protocol::codec::decode_message(&line)
            .unwrap()
            .as_control_request()
            .cloned()
            .unwrap()
    }

    /// The interrupted turn's `result` reaches the stdout thread, which handles
    /// it as `dispatch_line` does.
    fn the_interrupted_result_arrives(
        b: &crate::claude_session::permission::PermissionBroker,
        turns: &super::TurnStarter,
        state: &super::super::state::SessionStateTracker,
    ) -> super::dispatcher::FrameOutcome {
        use super::dispatcher::{observe_frame, release_interrupt_at_turn_end, FrameLedger};
        let line = r#"{"type":"result","subtype":"error_during_execution","is_error":true}"#;
        let frame = crate::claude_protocol::codec::decode_message(line).unwrap();
        let mut ledger = FrameLedger::new("session-test-interrupted-result");
        let outcome = observe_frame(&mut ledger, &frame, line.len(), state);
        if let Some(to) = outcome.transitioned_to {
            release_interrupt_at_turn_end(b, to);
        }
        if outcome.ready_for_next {
            turns.send_next();
        }
        outcome
    }

    /// The CLI can answer an interrupt before its write returns. That answer is
    /// the interrupt's, not a failure, and the interrupt worked.
    #[test]
    fn a_result_arriving_during_the_interrupt_write_is_not_a_failure() {
        use super::super::state::SessionState;
        let (b, _out) = parked_broker();
        let state = processing();
        let h = harness(&state);
        let mut result = None;
        let sent = super::send_interrupt(&b, &h.turns, &state, || {
            result = Some(the_interrupted_result_arrives(&b, &h.turns, &state));
            Ok(())
        });
        let result = result.expect("the interrupt was written");
        assert!(result.turn_ended);
        assert_eq!(result.failure, None, "the runner asked for this turn end");
        assert_eq!(sent, Ok(()), "an interrupt that worked is a success");
        assert_eq!(state.get(), SessionState::Ready);
    }

    /// A message queued behind the interrupted turn waits for the interrupt to
    /// be written, so the interrupt cannot stop the turn it starts.
    #[test]
    fn a_queued_message_is_sent_only_after_the_interrupt() {
        use super::super::state::SessionState;
        let (b, _out) = parked_broker();
        let state = processing();
        let h = harness(&state);
        assert_eq!(h.turns.send_or_queue(typed("next")), Ok(false));
        super::send_interrupt(&b, &h.turns, &state, || {
            let result = the_interrupted_result_arrives(&b, &h.turns, &state);
            assert_eq!(result.failure, None);
            h.wire.lock().unwrap().push("interrupt".to_string());
            Ok(())
        })
        .unwrap();
        assert_eq!(h.wire(), ["interrupt", "next"]);
        assert_eq!(state.get(), SessionState::Processing);
        assert_eq!(h.announced.load(Ordering::SeqCst), 1);
    }

    /// The turn ends during the write and the next one parks a request, under a
    /// new id or the old one: only what the interrupt found parked is denied.
    #[test]
    fn a_turn_ending_during_the_write_denies_only_its_own_requests() {
        for (next_id, denied) in [("req-2", 1), ("req-1", 0)] {
            let (b, out) = parked_broker();
            let state = processing();
            let h = harness(&state);
            super::send_interrupt(&b, &h.turns, &state, || {
                the_interrupted_result_arrives(&b, &h.turns, &state);
                b.handle_control_request(&write_request_named(next_id));
                Ok(())
            })
            .unwrap();
            let pending = b.pending();
            assert_eq!(pending.len(), 1, "{next_id} is the next turn's");
            assert_eq!(pending[0].request_id, next_id);
            assert_eq!(out.lines().len(), denied, "{next_id}");
        }
    }

    /// Stop pressed between the exit and the restart is refused, because there is
    /// no CLI to interrupt, but the restart then starts no turn. Pressed in an
    /// idle session it means nothing.
    #[test]
    fn an_interrupt_of_a_dead_session_reaches_its_restart() {
        for dead in [true, false] {
            let tracker = processing();
            if dead {
                tracker.force_close();
            } else {
                tracker
                    .transition(super::super::state::SessionState::Ready)
                    .unwrap();
            }
            let h = harness(&tracker);
            let (b, _out) = parked_broker();
            let sent = super::send_interrupt(&b, &h.turns, &tracker, || panic!("no CLI"));
            assert!(sent.is_err());
            assert_eq!(h.turns.take_undelivered().interrupted, dead);
        }
    }

    /// The write fails after the turn ended: the state stays `Ready`, and an
    /// interrupt begun since then keeps the broker.
    #[test]
    fn a_failed_write_after_the_turn_ended_undoes_nothing() {
        use super::super::state::SessionState;
        let (b, _out) = parked_broker();
        let state = processing();
        let h = harness(&state);
        let sent = super::send_interrupt(&b, &h.turns, &state, || {
            the_interrupted_result_arrives(&b, &h.turns, &state);
            assert!(b.begin_interrupt().is_some(), "a later interrupt");
            Err("broken pipe".into())
        });
        assert_eq!(sent, Err("broken pipe".to_string()));
        assert_eq!(state.get(), SessionState::Ready);
        assert!(b.begin_interrupt().is_none(), "still the later interrupt's");
    }

    /// However the write ends, turns can start again.
    #[test]
    fn every_way_out_of_an_interrupt_lets_turns_start_again() {
        let writes: [fn() -> Result<(), String>; 3] = [
            || Ok(()),
            || Err("broken pipe".into()),
            || panic!("the write panicked"),
        ];
        for write in writes {
            let (b, _out) = parked_broker();
            let state = processing();
            let h = harness(&state);
            let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                super::send_interrupt(&b, &h.turns, &state, write)
            }));
            assert!(h.turns.hold().is_some());
        }
    }

    /// Interrupting a turn denies what is parked, after the interrupt is on the
    /// wire and the state says so, and a request still arriving is not parked.
    #[test]
    fn an_interrupt_settles_parked_permission_requests() {
        use super::super::state::SessionState;
        let (b, out) = parked_broker();
        let state = processing();
        let h = harness(&state);
        super::send_interrupt(&b, &h.turns, &state, || {
            assert!(out.lines().is_empty(), "the interrupt goes out first");
            Ok(())
        })
        .unwrap();
        assert_eq!(state.get(), SessionState::Interrupting);
        assert!(b.pending().is_empty());
        assert_eq!(out.lines().len(), 1);
        b.handle_control_request(&write_request());
        assert!(b.pending().is_empty(), "a late request is not parked");
    }

    /// A second interrupt of the same turn sends nothing and does not release
    /// the broker the first one holds.
    #[test]
    fn a_second_interrupt_does_not_release_the_first() {
        let (b, out) = parked_broker();
        let state = processing();
        let h = harness(&state);
        let second =
            || super::send_interrupt(&b, &h.turns, &state, || panic!("sent twice")).is_err();
        super::send_interrupt(&b, &h.turns, &state, || {
            // A second caller that also saw `Processing`.
            assert!(second());
            Ok(())
        })
        .unwrap();
        assert!(second());
        b.handle_control_request(&write_request());
        assert!(b.pending().is_empty(), "still interrupting");
        assert_eq!(out.lines().len(), 2, "both requests were denied");
    }

    /// An interrupt that never reached the CLI leaves the request answerable.
    #[test]
    fn an_unsent_interrupt_leaves_permission_requests_parked() {
        use super::super::state::SessionState;
        let (b, out) = parked_broker();
        let state = processing();
        let h = harness(&state);
        let sent = super::send_interrupt(&b, &h.turns, &state, || Err("broken pipe".into()));
        assert!(sent.is_err());
        assert!(
            h.turns.take_interrupt_request(),
            "the operator did stop this turn"
        );
        assert_eq!(state.get(), SessionState::Processing);
        assert_eq!(b.pending().len(), 1);
        assert!(out.lines().is_empty());
        b.respond(
            "req-1",
            crate::claude_session::permission::PermissionDecision::Allow {
                updated_input: None,
            },
        )
        .expect("still answerable");
    }

    /// The turn ended on its own first: nothing is sent, and the next turn's
    /// requests park again.
    #[test]
    fn an_interrupt_that_finds_the_turn_over_releases_the_broker() {
        use super::super::state::SessionState;
        let (b, _out) = parked_broker();
        let state = processing();
        state.transition(SessionState::Ready).unwrap();
        let h = harness(&state);
        let sent = super::send_interrupt(&b, &h.turns, &state, || panic!("nothing to interrupt"));
        assert!(sent.is_err());
        b.handle_control_request(&write_request());
        assert_eq!(b.pending().len(), 1);
    }

    #[test]
    fn commit_restart_replays_only_after_the_cas_succeeds() {
        use std::cell::RefCell;
        let log = RefCell::new(Vec::new());
        let r = super::commit_restart(
            || Ok(()),
            || {
                log.borrow_mut().push("cas");
                Err("closed".into())
            },
            || log.borrow_mut().push("replay"),
            || log.borrow_mut().push("abandon"),
        );
        assert!(r.is_err());
        assert_eq!(
            *log.borrow(),
            vec!["cas", "abandon"],
            "no turn for a closed session"
        );

        // Not wanted any more once the replacement had started.
        log.borrow_mut().clear();
        let stopping = super::commit_restart(
            || Err("the runner is shutting down".into()),
            || panic!("must not be registered"),
            || panic!("must not be sent anything"),
            || log.borrow_mut().push("abandon"),
        );
        assert!(stopping.is_err());
        assert_eq!(*log.borrow(), vec!["abandon"]);

        log.borrow_mut().clear();
        super::commit_restart(
            || Ok(()),
            || {
                log.borrow_mut().push("cas");
                Ok(())
            },
            || log.borrow_mut().push("replay"),
            || log.borrow_mut().push("abandon"),
        )
        .unwrap();
        assert_eq!(*log.borrow(), vec!["cas", "replay"]);
    }

    #[test]
    fn restart_still_wanted_refuses_closed_replaced_and_draining() {
        use super::super::state::SessionStateTracker;
        let dead = SessionStateTracker::new();
        let other = SessionStateTracker::new();
        assert!(super::restart_verdict(false, None, &dead).is_err());
        assert!(super::restart_verdict(false, Some(&other), &dead).is_err());
        assert!(super::restart_verdict(true, Some(&dead.clone()), &dead).is_err());
        assert!(super::restart_verdict(false, Some(&dead.clone()), &dead).is_ok());
    }

    /// The text of `src` between `start` and the next `end`.
    fn between<'a>(src: &'a str, start: &str, end: &str) -> &'a str {
        let body = src.split_once(start).unwrap_or_else(|| panic!("{start}")).1;
        body.split_once(end).unwrap_or_else(|| panic!("{end}")).0
    }

    /// The restart needs a running app, so its wiring is read from the source:
    /// each guard the pieces are tested for is really asked, in this order.
    #[test]
    fn the_restart_asks_every_guard() {
        let src = include_str!("session.rs");
        let wanted = between(
            src,
            concat!("fn still_", "wanted(&self) -> Result<(), String> {"),
            "\n    }\n",
        );
        assert!(wanted.contains("restart_allowed(self.refusal, || {"));

        let verdict = between(
            src,
            concat!("    fn restart_still_", "wanted("),
            "\n    }\n",
        );
        assert!(verdict.contains("drain::is_draining()"));
        assert!(verdict.contains("is_app_quitting()"));

        let restart = between(src, concat!("fn restart_in_", "place("), "\n    }\n");
        let steps = [
            ".hold()",
            "take_undelivered()",
            "restored_conversation::delivery(",
            "&sm.waiting_stored_texts(session_id)",
            "commit_restart(",
            "Self::restart_still_wanted(",
            "sm.replace_if(",
            "delivery.park(",
            "move_parked(&replaced.isolated_edit_ctx, &new_session.isolated_edit_ctx)",
            "hold.start(",
            "drop(hold)",
        ];
        // What the restart reads is noted while the dead session ran.
        let waiter = between(src, concat!("decide(&Exit", "Observation {"), "});");
        assert!(waiter.contains("turns_for_waiter.take_interrupt_request()"));
        let dispatch = between(include_str!("dispatcher.rs"), "fn dispatch_line", "\n}\n");
        assert!(dispatch.contains("settle_frame(ledger, &msg, line.len(), state_tracker, turns,"));

        let mut rest = restart;
        for step in steps {
            rest = rest
                .split_once(step)
                .unwrap_or_else(|| panic!("{step} is missing or out of order"))
                .1;
        }
    }

    /// Both callers that recover a session themselves say so right after the
    /// spawn, before anything can see the session.
    #[test]
    fn callers_that_recover_a_session_say_so_before_it_is_used() {
        let phase = between(
            include_str!("runner.rs"),
            "fn run_claude_session_interactive(",
            "\n}\n",
        );
        let worker = include_str!("../orchestration_loop/ai_session_executor.rs");
        for (name, body, used) in [
            ("workflow phase", phase, "send_initial_prompt("),
            ("conductor worker", worker, ".register(&trid"),
        ] {
            let before_use = between(body, "ClaudeSession::spawn(", used);
            assert!(
                before_use.contains("session.mark_recovery_owned_by_caller();"),
                "{name}"
            );
        }
    }

    /// A restarted session keeps its worktree claim: what the dead session had
    /// parked is moved, never dropped.
    #[test]
    fn a_restart_moves_the_parked_worktree_claim() {
        let claim = Arc::new(());
        let (dead, new) = (Mutex::new(Some(claim.clone())), Mutex::new(None));
        super::move_parked(&dead, &new);
        assert_eq!(Arc::strong_count(&claim), 2, "still held");
        assert!(dead.lock().unwrap().is_none());
        assert!(new.lock().unwrap().is_some());
        // Nothing parked replaces nothing.
        super::move_parked(&dead, &new);
        assert!(new.lock().unwrap().is_some());
    }

    #[test]
    fn an_abandoned_restart_does_not_rotate_the_account() {
        let rotated = std::cell::Cell::new(false);
        let r = super::rotate_if_still_wanted(
            true,
            || Err("the session was closed".into()),
            || {
                rotated.set(true);
                Some(())
            },
        );
        assert!(r.is_err());
        assert!(!rotated.get(), "an abandoned restart must not rotate");
        assert!(super::rotate_if_still_wanted(true, || Ok(()), || Some(())).is_ok());
        assert!(super::rotate_if_still_wanted::<()>(true, || Ok(()), || None).is_err());
    }

    // =======================================================================
    // Bidirectional stream-json spawn seam — production call-site coverage for
    // the credential scrub (plan
    // 2026-08-07-runner-context-visibility-and-session-env-secret-hygiene).
    //
    // `ClaudeSession::finalize_child_env` IS the env tail of
    // `ClaudeSession::spawn` — deleting the `scrub_credential_env_std` call
    // from it reddens this test. Highest consequence of the eight seams: this
    // one runs bypassPermissions and persists a transcript.
    // =======================================================================

    #[test]
    fn stream_json_session_finalize_child_env_scrubs_credential_values() {
        let mut cmd = std::process::Command::new("dummy");
        // As the inherited process env would have supplied them.
        for name in crate::terminal::CREDENTIAL_VALUE_ENV_VARS {
            cmd.env(name, "hunter2");
        }

        super::ClaudeSession::finalize_child_env(
            &mut cmd,
            Some("/tmp/claude-config"),
            "session-under-test",
        );

        crate::terminal::assert_credentials_scrubbed_std(&cmd, "ClaudeSession::finalize_child_env");

        let envs: Vec<(String, Option<String>)> = cmd
            .get_envs()
            .map(|(k, v)| {
                (
                    k.to_string_lossy().to_string(),
                    v.map(|v| v.to_string_lossy().to_string()),
                )
            })
            .collect();
        assert!(
            envs.iter().any(
                |(k, v)| k == "CLAUDE_CONFIG_DIR" && v.as_deref() == Some("/tmp/claude-config")
            ),
            "the resolved account pin must still be applied"
        );
        // Plan 2026-09-20-ai-session-handling-is-claude-shaped, Phase 8: the
        // CLI reports its own turn state only when asked (probe Q2), and the
        // credential scrub that runs after must not strip the request.
        assert!(
            envs.iter().any(
                |(k, v)| k == crate::claude_protocol::SESSION_STATE_EVENTS_ENV
                    && v.as_deref() == Some("1")
            ),
            "the structured lane must ask the CLI for session_state_changed frames"
        );
    }

    /// The non-interactive git credential posture, asserted from the ONE shared
    /// list so this seam cannot drift from the other seven. Removing the
    /// `apply_non_interactive_git_env_*` call from the production function
    /// reddens this test.
    #[test]
    fn stream_json_session_finalize_child_env_applies_non_interactive_git_posture() {
        let mut cmd = std::process::Command::new("dummy");
        cmd.env("GIT_ASKPASS", "/some/gui/askpass");

        super::ClaudeSession::finalize_child_env(
            &mut cmd,
            Some("/tmp/claude-config"),
            "session-under-test",
        );

        crate::credential_helper::assert_non_interactive_git_posture_std(
            &cmd,
            "ClaudeSession::finalize_child_env",
        );
        crate::terminal::assert_python_utf8_default_std(&cmd, "ClaudeSession::finalize_child_env");
    }

    /// The `isolated_edit_ctx` slot on `ClaudeSession` is the worktree-isolation
    /// Phase 3 (restart-resilience) fix for the `mem::forget` claim leak: a
    /// resumed session OWNS its re-acquired `IsolatedEditContext` in this slot,
    /// and `close()` (and `Drop`, since the field lives on the struct) clears
    /// the slot so the context's own `Drop` runs — which stops the heartbeat
    /// and releases the coord claim. This test pins the load-bearing mechanism:
    /// taking the value out of the `Arc<Mutex<Option<_>>>` slot (exactly what
    /// `close()` does via `slot.take()`) DROPS the held value. A real
    /// `IsolatedEditContext` can't be exercised without a tokio runtime for its
    /// fire-and-forget Drop tasks, so we stand in a drop-flagging sentinel held
    /// in the same slot shape.
    #[test]
    fn clearing_isolated_edit_ctx_slot_drops_the_held_value() {
        struct DropFlag(Arc<AtomicBool>);
        impl Drop for DropFlag {
            fn drop(&mut self) {
                self.0.store(true, Ordering::SeqCst);
            }
        }

        let dropped = Arc::new(AtomicBool::new(false));
        // Same slot shape as `ClaudeSession::isolated_edit_ctx`.
        let slot: Arc<Mutex<Option<DropFlag>>> = Arc::new(Mutex::new(None));

        // Park the value (mirrors `set_isolated_edit_ctx` after resume).
        slot.lock().unwrap().replace(DropFlag(dropped.clone()));
        assert!(
            !dropped.load(Ordering::SeqCst),
            "held value must stay alive while parked on the session"
        );

        // Close path: `close()` does `slot.take()` to drop the context first
        // so the claim release fires ahead of the rest of teardown.
        let taken = slot.lock().unwrap().take();
        assert!(taken.is_some(), "slot held a value before close");
        drop(taken);
        assert!(
            dropped.load(Ordering::SeqCst),
            "clearing the slot must drop the held context (releasing the claim) — \
             NOT leak it the way mem::forget did"
        );
    }

    /// The typed spawn failure says which side of the CLI process an error
    /// came from (plan
    /// `2026-11-08-a-spawn-refused-after-its-worktree-allocation-leaves-the-tree-on-disk`):
    /// only a pre-child failure may let a door remove its fresh tree.
    #[test]
    fn a_spawn_failure_carries_which_side_of_the_child_it_came_from() {
        let before = super::spawn_failure(false, "model gateway refused".to_string());
        assert!(!before.child_started);
        assert_eq!(before.message, "model gateway refused");
        assert!(super::spawn_failure(true, "init timeout".to_string()).child_started);
    }

    /// What `structured_exit::decide` judges by is what the child really did.
    #[cfg(unix)]
    #[test]
    fn wait_for_child_says_how_the_child_ended() {
        use crate::session::structured_exit::ChildExit;
        let exited = |code, signal| ChildExit::Exited { code, signal };
        for (script, ended) in [
            ("exit 0", exited(Some(0), None)),
            ("exit 3", exited(Some(3), None)),
            ("kill -9 $$", exited(None, Some(9))),
        ] {
            let child = std::process::Command::new("sh")
                .args(["-c", script])
                .spawn()
                .expect("sh");
            assert_eq!(
                super::ClaudeSession::wait_for_child(child, "test"),
                ended,
                "{script}"
            );
        }
    }

    /// The waiter reads each observation before the step that would change it.
    #[test]
    fn the_waiter_observes_before_it_changes_anything() {
        let src = include_str!("session.rs");
        let waiter = src
            .split_once(concat!("let child_exit = Self::", "wait_for_child("))
            .expect("the waiter")
            .1;
        let steps = [
            "let state_at_exit",
            "let stdin_open",
            "untrack_exited_pid(",
            "writer_for_waiter.close()",
            "let state_before_close",
            "state_for_waiter.force_close()",
            "recovery_owned_for_waiter.load(",
            "decide(",
        ];
        let at: Vec<usize> = steps
            .iter()
            .map(|step| waiter.find(step).unwrap_or_else(|| panic!("{step}")))
            .collect();
        assert!(at.is_sorted(), "{steps:?} at {at:?}");
    }

    /// `child_started` flips exactly once, in the `Ok` arm of the CLI
    /// process spawn — never before it (a pre-child refusal would then keep
    /// its tree for no reason) and nowhere else.
    #[test]
    fn child_started_is_set_only_where_the_cli_process_comes_into_being() {
        let src = include_str!("session.rs");
        let body = src
            .split_once(concat!("fn spawn_", "body("))
            .expect("spawn_body")
            .1;
        let sets: Vec<usize> = body
            .match_indices(concat!("child_started.", "set(true)"))
            .map(|(i, _)| i)
            .collect();
        assert_eq!(sets.len(), 1, "set exactly once");
        let spawn_at = body
            .find(concat!("match cmd.", "spawn() {"))
            .expect("the CLI process spawn");
        assert!(sets[0] > spawn_at, "set only after the process spawn");
        let between = body.get(spawn_at..sets[0]).expect("a char boundary");
        assert!(
            between.contains("Ok(c) =>") && !between.contains("Err("),
            "set inside the spawn's Ok arm: {between}"
        );
    }
}

#[cfg(test)]
mod account_resolution_tests {
    use crate::ai_provider::config::test_support::dir_with_live_credentials;
    use crate::ai_provider::config::ResolvedConfigDirRestore;
    use crate::ai_provider::{set_resolved_config_dir, AccountChoice, ClaudeConfigDirSource};
    use crate::execution_context::AiSessionContext;
    use crate::settings::{AccountSelectionMode, ClaudeCliSettings};

    fn auto_mode_cli() -> ClaudeCliSettings {
        ClaudeCliSettings {
            account_selection_mode: AccountSelectionMode::WeightedRandom,
            account_selection_pinned: false,
            config_dir: None,
            ..Default::default()
        }
    }

    /// **`ClaudeSession::spawn` runs under its own account, not the global.**
    /// With no choice on the ctx it takes a fresh pick of its own and holds it
    /// even when a sibling's draw rewrites `RESOLVED_CONFIG_DIR` in between;
    /// with the caller's pick on the ctx (a subtask dispatch's) it takes that,
    /// takes no pick, and the global's sibling draw does not move it.
    #[test]
    fn claude_session_spawn_resolves_its_own_account_not_the_global() {
        let _fleet = crate::mcp::fleet_policy_poller::pin_account_selection_for_test(Some(
            AccountSelectionMode::WeightedRandom,
        ));
        let (_mine_guard, mine) = dir_with_live_credentials();
        let (_sibling_guard, sibling) = dir_with_live_credentials();
        let _restore = ResolvedConfigDirRestore::capture();

        let ctx = AiSessionContext::setup("task-session", "Session");
        let drawn = mine.clone();
        let raced = sibling.clone();
        let own = super::ClaudeSession::resolve_account(&auto_mode_cli(), Some(&ctx), move || {
            set_resolved_config_dir(Some(drawn.clone()));
            set_resolved_config_dir(Some(raced));
            Some(drawn)
        });
        assert_eq!(own.dir.as_deref(), Some(mine.as_str()));
        assert_eq!(own.source, ClaudeConfigDirSource::PickedForThisSpawn);

        let mut picked = ctx.clone();
        picked.account = Some(AccountChoice::Picked(mine.clone()));
        set_resolved_config_dir(Some(sibling));
        let carried =
            super::ClaudeSession::resolve_account(&auto_mode_cli(), Some(&picked), || {
                panic!("a ctx that carries a choice must not take another pick")
            });
        assert_eq!(carried.dir, Some(mine));
        assert_eq!(carried.source, ClaudeConfigDirSource::PickedForThisSpawn);
    }

    /// **An ambient resume takes no pick.** A ctx asking to inherit the ambient
    /// account (and carrying none) resolves the no-choice arm — here nothing,
    /// so the child sets no `CLAUDE_CONFIG_DIR` — instead of drawing an
    /// account whose dir does not hold the transcript. A ctx that carries an
    /// account ignores the flag.
    #[test]
    fn an_ambient_resume_takes_no_pick() {
        let _fleet = crate::mcp::fleet_policy_poller::pin_account_selection_for_test(Some(
            AccountSelectionMode::WeightedRandom,
        ));
        let (_mine_guard, mine) = dir_with_live_credentials();
        let mut ctx = AiSessionContext::setup("task-ambient", "Ambient");
        ctx.inherit_ambient_account = true;
        let ambient = super::ClaudeSession::resolve_account(&auto_mode_cli(), Some(&ctx), || {
            panic!("an ambient resume must not take a pick")
        });
        assert_eq!(ambient.choice, None);
        assert_eq!(ambient.dir, None);

        ctx.account = Some(AccountChoice::Pinned(mine.clone()));
        let pinned = super::ClaudeSession::resolve_account(&auto_mode_cli(), Some(&ctx), || {
            panic!("a ctx that carries a choice must not take another pick")
        });
        assert_eq!(pinned.dir, Some(mine));
    }

    /// **A worktree promotion respawns on the account the session ran under.**
    /// A carried pin or pick rides the ctx; a session whose child inherited
    /// the ambient default asks to inherit it again, so the respawn takes no
    /// fresh pick (`resolve_account` panics on a pick here if it does).
    #[test]
    fn a_worktree_promotion_keeps_the_account_including_the_ambient_default() {
        let _fleet = crate::mcp::fleet_policy_poller::pin_account_selection_for_test(Some(
            AccountSelectionMode::WeightedRandom,
        ));
        let (_mine_guard, mine) = dir_with_live_credentials();
        let ctx = AiSessionContext::setup("task-promote", "Promote");

        let ambient = super::ClaudeSession::promotion_session_ctx(None, Some(ctx.clone()))
            .expect("a ctx stays a ctx");
        assert!(ambient.inherit_ambient_account);
        assert_eq!(ambient.account, None);
        let resolved =
            super::ClaudeSession::resolve_account(&auto_mode_cli(), Some(&ambient), || {
                panic!("promoting an ambient session must not take a fresh pick")
            });
        assert_eq!(resolved.dir, None);

        let picked = super::ClaudeSession::promotion_session_ctx(
            Some(AccountChoice::Picked(mine.clone())),
            Some(ctx),
        )
        .expect("a ctx stays a ctx");
        assert!(!picked.inherit_ambient_account);
        assert_eq!(picked.account, Some(AccountChoice::Picked(mine)));
        assert!(super::ClaudeSession::promotion_session_ctx(None, None).is_none());
    }

    /// **A respawn re-carries a caller pin as a pin and the runner's own pick
    /// as a pick.** A worktree promotion of a caller-pinned session must stay
    /// `Pinned`; a session that ran on its own pick (or a fallback) must be
    /// re-carried as `Picked`, so the respawn re-checks its credentials and
    /// `.pin()` does not report the runner's choice as a caller's. An ambient
    /// child carries nothing.
    #[test]
    fn a_respawn_carries_a_pin_as_a_pin_and_a_pick_as_a_pick() {
        use crate::ai_provider::ResolvedSpawnAccount;
        let carry = |choice: Option<AccountChoice>, dir: Option<&str>, source| {
            super::ClaudeSession::carried_account(&ResolvedSpawnAccount {
                choice,
                dir: dir.map(str::to_string),
                source,
            })
        };
        assert_eq!(
            carry(
                Some(AccountChoice::Pinned("/acct/pinned".into())),
                Some("/acct/pinned"),
                ClaudeConfigDirSource::RequestOverride,
            ),
            Some(AccountChoice::Pinned("/acct/pinned".into()))
        );
        assert_eq!(
            carry(
                Some(AccountChoice::Picked("/acct/picked".into())),
                Some("/acct/picked"),
                ClaudeConfigDirSource::PickedForThisSpawn,
            ),
            Some(AccountChoice::Picked("/acct/picked".into()))
        );
        assert_eq!(
            carry(
                None,
                Some("/acct/configured"),
                ClaudeConfigDirSource::LeastUsageConfigDirFallback,
            ),
            Some(AccountChoice::Picked("/acct/configured".into()))
        );
        assert_eq!(
            carry(
                Some(AccountChoice::Picked("/acct/dead".into())),
                None,
                ClaudeConfigDirSource::RejectedNoCredentials,
            ),
            None
        );
    }

    /// **A rate-limited ambient child rotates away from the ambient dir**
    /// instead of giving up: with no resolved dir, the dir cooled and rotated
    /// away from is the ambient default; a resolved dir wins; no alternative
    /// (or nothing nameable) is no restart.
    #[test]
    fn a_rate_limited_ambient_child_rotates_away_from_the_ambient_dir() {
        use std::path::PathBuf;
        let ambient = PathBuf::from("/home/u/.claude");
        let rotation =
            super::ClaudeSession::rate_limit_rotation(None, Some(ambient.clone()), |limited| {
                assert_eq!(
                    limited,
                    Some("/home/u/.claude"),
                    "the ambient dir is cooled"
                );
                Some("/acct/next".to_string())
            });
        assert_eq!(
            rotation,
            Some(("/home/u/.claude".to_string(), "/acct/next".to_string()))
        );

        let resolved = super::ClaudeSession::rate_limit_rotation(
            Some("/acct/ran"),
            Some(ambient.clone()),
            |limited| {
                assert_eq!(limited, Some("/acct/ran"));
                Some("/acct/next".to_string())
            },
        );
        assert_eq!(
            resolved,
            Some(("/acct/ran".to_string(), "/acct/next".to_string()))
        );

        assert_eq!(
            super::ClaudeSession::rate_limit_rotation(None, Some(ambient), |_| None),
            None
        );
        assert_eq!(
            super::ClaudeSession::rate_limit_rotation(None, None, |_| {
                panic!("nothing nameable: no rotation is attempted")
            }),
            None
        );
    }
}
