//! Claude CLI session runner functions.
//!
//! Contains the core functions for running Claude CLI sessions:
//! - `run_claude_session_inline` — one-shot subprocess with stream-json parsing
//! - `run_claude_session_with_retry` — inline with exponential backoff retry
//! - `run_claude_session_interactive` — bidirectional session via `ClaudeSession`
//! - `run_claude_session_interactive_with_retry` — interactive with retry

use std::sync::Arc;
use tauri::Emitter;
use tracing::{debug, info, warn};

// `RunnerObservableBridge` is in scope so `bridge.pull`/`bridge.reconcile`
// resolve through the trait on the registry's `Arc<dyn …>` entries.
use qontinui_runner_lib::observable_bridge::RunnerObservableBridge;

use crate::doctor::DoctorHandle;
use crate::findings::{
    Finding, FindingCategoryExt, FindingParser, FindingSeverityExt, ParsedFinding,
};
use crate::mcp::shared::{
    emit_ai_output, AiSessionContext, FindingContext, ProgressContext, ReflectionFixContext,
};
use crate::orchestrator::status_events::StatusEventEmitter;
use crate::orchestrator::{RetryConfig, RetryService, RetryState};
use crate::reflection::causal_parser::{CausalChainParser, ParsedCausalLink};
use crate::reflection::parser::{ParsedReflectionFix, ReflectionFixParser};
use crate::reflection::types::CreateReflectionFixInput;
use crate::step_executor::ExecutionStepConfig;
use crate::step_injection::parser::InjectedStepParser;
use crate::step_injection::types::StepInjectionContext;
use crate::workflow_state::{ParsedProgress, ProgressParser};

/// Output from a CLI session including token usage data.
pub struct CliSessionOutput {
    pub success: bool,
    pub output: String,
    pub injected_steps: Vec<ExecutionStepConfig>,
    /// Input tokens consumed (extracted from stream-json result message).
    pub input_tokens: Option<u64>,
    /// Output tokens generated (extracted from stream-json result message).
    pub output_tokens: Option<u64>,
    /// Prompt-cache write tokens (stream-json `usage.cache_creation_input_tokens`).
    pub cache_creation_tokens: Option<u64>,
    /// Prompt-cache read tokens (stream-json `usage.cache_read_input_tokens`).
    pub cache_read_tokens: Option<u64>,
    /// Cost the CLI itself reported for the session (stream-json `result`
    /// event's `total_cost_usd`). `None` when the CLI did not report one —
    /// callers then fall back to a price-table estimate.
    pub total_cost_usd: Option<f64>,
    /// Blueprint telemetry (Phase 4): de-duplicated, order-preserving list of
    /// tool names the agentic session actually used.
    pub tools_used: Vec<String>,
    /// Blueprint telemetry (Phase 4): tool names rejected by a FailNode
    /// tool-policy (0 or 1 today; Vec keeps it future-proof).
    pub tools_rejected: Vec<String>,
}

/// Output from a CLI session with retry, including token usage data.
pub struct CliSessionRetryOutput {
    pub success: bool,
    pub output: String,
    pub retry_state: Option<RetryState>,
    pub injected_steps: Vec<ExecutionStepConfig>,
    /// Input tokens consumed (extracted from stream-json result message).
    pub input_tokens: Option<u64>,
    /// Output tokens generated (extracted from stream-json result message).
    pub output_tokens: Option<u64>,
    /// Prompt-cache write tokens (see [`CliSessionOutput::cache_creation_tokens`]).
    pub cache_creation_tokens: Option<u64>,
    /// Prompt-cache read tokens (see [`CliSessionOutput::cache_read_tokens`]).
    pub cache_read_tokens: Option<u64>,
    /// CLI-reported session cost (see [`CliSessionOutput::total_cost_usd`]).
    pub total_cost_usd: Option<f64>,
    /// Blueprint telemetry (Phase 4): de-duplicated tool names used.
    pub tools_used: Vec<String>,
    /// Blueprint telemetry (Phase 4): tool names rejected by a FailNode policy.
    pub tools_rejected: Vec<String>,
}

/// Context for periodic flushing of AI output to the database during a session.
/// When provided, the runner will flush accumulated output every ~30 seconds
/// so that output survives runner restarts.
#[derive(Clone)]
pub struct DbFlushContext {
    pub task_run_id: String,
    pub iteration: i32,
}

impl std::fmt::Debug for DbFlushContext {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DbFlushContext")
            .field("task_run_id", &self.task_run_id)
            .field("iteration", &self.iteration)
            .finish()
    }
}

/// Context for tracking the Claude CLI session ID.
/// When provided, the runner will pass `--session-id <uuid>` to the CLI
/// so the session can be resumed with `--resume <uuid>` after a restart.
#[derive(Clone, Debug)]
pub struct CliSessionContext {
    pub cli_session_id: String,
    /// If true, pass `--resume <cli_session_id>` instead of `--session-id`.
    /// Used when resuming a previously interrupted session.
    pub is_resume: bool,
}

/// The session a runner stream-json `claude` spawn is launched under: a NEW
/// session pinned with `--session-id <id>`, or an existing one resumed with
/// `--resume <id>`. There is no third case — every stream-json spawn
/// ([`crate::claude_session::ClaudeSession::spawn`] and the inline runner)
/// carries an id in argv, and so does every one-shot `--print` launch
/// (`ai_provider/claude_cli.rs`, `commands/command_interpreter.rs`) through
/// [`one_shot_session_id_args`]: every runner-spawned `claude` carries an id.
///
/// With a [`CliSessionContext`] the caller's id is used as given. Without one,
/// [`cli_session_pin`] mints a fresh v4 uuid ([`mint_cli_session_id`]) rather
/// than letting the CLI generate its own. The CLI would pick a random id either
/// way, so nothing about the session changes — except that the id is now in
/// the process's argv, where the fleet's session census (`session-census.sh`)
/// reads it. An id-less runner `claude` is identified only through Claude
/// Code's own `sessions/<pid>.json` record, and a live session can lose that
/// record mid-life (plan
/// `2026-11-21-a-live-claude-session-loses-its-sessions-pid-json-record`,
/// Phase 2; coord finding `69c07716-f7f2-41ec-8f25-3c5e4c47c607`). A row with
/// no id is attributed to EVERY repo, so one such row makes every primary
/// checkout look busy.
///
/// These spawns are not terminal panes, so no pane pin
/// (`QONTINUI_PINNED_SESSION_ID`) exists for them: the minted id is the only id
/// for the process, not a second one.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum CliPin {
    /// A new session: `--session-id <id>`.
    New(String),
    /// A resumed session: `--resume <id>`.
    Resume(String),
}

impl CliPin {
    /// The `(session_id, resume_id)` fields of a
    /// [`crate::session::launch_spec::LaunchSpec`] — exactly one is
    /// `Some`.
    pub(crate) fn into_spec_ids(self) -> (Option<String>, Option<String>) {
        match self {
            CliPin::New(id) => (Some(id), None),
            CliPin::Resume(id) => (None, Some(id)),
        }
    }
}

/// A fresh session id for a runner-spawned `claude` that has none of its own.
pub(crate) fn mint_cli_session_id() -> String {
    uuid::Uuid::new_v4().to_string()
}

/// The [`CliPin`] a stream-json spawn runs under: the caller's context when
/// there is one, else a freshly minted new session.
pub(crate) fn cli_session_pin(cli_session_ctx: Option<&CliSessionContext>) -> CliPin {
    match cli_session_ctx {
        Some(ctx) if ctx.is_resume => CliPin::Resume(ctx.cli_session_id.clone()),
        Some(ctx) => CliPin::New(ctx.cli_session_id.clone()),
        None => CliPin::New(mint_cli_session_id()),
    }
}

/// The argv pair a one-shot runner `claude --print` launch carries so its
/// process is identifiable from argv: `["--session-id", <fresh v4 uuid>]`.
/// Reuses [`cli_session_pin`] and [`CliPin::into_spec_ids`], so there is ONE
/// minting rule. A one-shot has no [`CliSessionContext`], so the pin is always
/// a new session (plan
/// `2026-11-22-runner-one-shot-claude-spawns-carry-a-session-id-and-the-identity-shims-share-one-token-list`,
/// Phase 3).
pub(crate) fn one_shot_session_id_args() -> [String; 2] {
    match cli_session_pin(None).into_spec_ids() {
        (Some(id), _) => ["--session-id".to_string(), id],
        // `cli_session_pin(None)` never resumes; if that ever changes this arm
        // keeps the pair well-formed (the caller still gets exactly one id).
        (None, Some(id)) => ["--resume".to_string(), id],
        (None, None) => unreachable!("a CliPin always carries exactly one id"),
    }
}

/// The launch spec every stream-json spawn renders through the shared seam:
/// bypass permissions, the pin's ONE session flag (`--session-id` or
/// `--resume`, from [`CliPin::into_spec_ids`]), the model override, and the
/// caller's verbatim tail. [`crate::claude_session::ClaudeSession::spawn`] and
/// the inline runner both build their spec here, and `compose_flags` appends
/// the spec's session flag unless a template session-naming flag it KEPT
/// already carries the same id — so neither can render a spawn whose argv
/// carries no id (pinned by
/// `a_placeholder_outside_a_kept_session_flag_still_gets_the_spec_session_id`).
pub(crate) fn stream_json_launch_spec(
    pin: CliPin,
    model_override: Option<&str>,
    extra_required: Vec<String>,
) -> crate::session::launch_spec::LaunchSpec {
    let (session_id, resume_id) = pin.into_spec_ids();
    crate::session::launch_spec::LaunchSpec {
        permission: crate::session::launch_spec::PermissionMode::BypassPermissions,
        session_id,
        resume_id,
        model: model_override.map(str::to_string),
        extra_required,
        ..Default::default()
    }
}

#[cfg(target_os = "windows")]
use std::os::windows::io::AsRawHandle;

/// Join a thread with a bounded timeout, returning `T::default()` if the thread doesn't finish.
///
/// This prevents indefinite hangs when threads are stuck (e.g., blocking on a channel
/// whose sender was never dropped because the stdout reader thread was abandoned).
fn join_with_timeout<T: Send + Default + 'static>(
    handle: std::thread::JoinHandle<T>,
    timeout: std::time::Duration,
    label: &str,
    session_id: &str,
) -> T {
    let (tx, rx) = std::sync::mpsc::channel();
    let _ = std::thread::spawn(move || {
        let result = handle.join().unwrap_or_default();
        let _ = tx.send(result);
    });
    match rx.recv_timeout(timeout) {
        Ok(value) => value,
        Err(_) => {
            warn!(
                "Session {}: {} thread didn't finish within {:?} after process exit",
                session_id, label, timeout
            );
            T::default()
        }
    }
}

/// Extract tool activity from an assistant message's tool_use content blocks.
/// Returns a human-readable description like "Reading src/pages/StateMachine.tsx".
fn extract_tool_activity_from_stream_json(json_line: &str) -> Option<String> {
    let parsed: serde_json::Value = serde_json::from_str(json_line).ok()?;
    if parsed.get("type")?.as_str()? != "assistant" {
        return None;
    }
    let content = parsed.get("message")?.get("content")?.as_array()?;
    for item in content {
        if item.get("type").and_then(|t| t.as_str()) == Some("tool_use") {
            let tool_name = item
                .get("name")
                .and_then(|n| n.as_str())
                .unwrap_or("unknown");
            let input = item.get("input").and_then(|i| i.as_object());
            let data = input.cloned().unwrap_or_default();
            return Some(crate::claude_session::dispatcher::format_tool_activity(
                tool_name, &data,
            ));
        }
    }
    None
}

/// Extract structured tool call data from a stream-json assistant message.
/// Returns all (tool_name, tool_id) pairs for tracing span emission.
fn extract_tool_call_data(json_line: &str) -> Vec<(String, String)> {
    let mut results = Vec::new();
    let parsed: serde_json::Value = match serde_json::from_str(json_line) {
        Ok(v) => v,
        Err(_) => return results,
    };
    if parsed.get("type").and_then(|t| t.as_str()) != Some("assistant") {
        return results;
    }
    let content = match parsed
        .get("message")
        .and_then(|m| m.get("content"))
        .and_then(|c| c.as_array())
    {
        Some(c) => c,
        None => return results,
    };
    for item in content {
        if item.get("type").and_then(|t| t.as_str()) == Some("tool_use") {
            let tool_name = item
                .get("name")
                .and_then(|n| n.as_str())
                .unwrap_or("unknown")
                .to_string();
            let tool_id = item
                .get("id")
                .and_then(|n| n.as_str())
                .unwrap_or("")
                .to_string();
            results.push((tool_name, tool_id));
        }
    }
    results
}

/// Push a tool name into an order-preserving, de-duplicated accumulator.
/// Used by the agentic telemetry rollup (Phase 4 §3.3): the first
/// occurrence of each tool name is kept in observation order; repeats are
/// dropped. Pure helper so it can be unit-tested without the stream loop.
fn push_tool_used(acc: &mut Vec<String>, tool_name: &str) {
    if !acc.iter().any(|t| t == tool_name) {
        acc.push(tool_name.to_string());
    }
}

/// Token usage and reported cost carried by a Claude CLI stream-json
/// `result` event — the end-of-session summary line.
///
/// The token counts are the `usage` object, read through the one stream-json
/// usage shape ([`crate::claude_protocol::types::UsageInfo`]); the cost is the
/// event's own `total_cost_usd`, which is what the CLI bills the session at.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct StreamJsonUsage {
    pub input: u64,
    pub output: u64,
    /// `usage.cache_creation_input_tokens` (0 when absent).
    pub cache_creation: u64,
    /// `usage.cache_read_input_tokens` (0 when absent).
    pub cache_read: u64,
    /// `total_cost_usd`, when the CLI reported a finite, non-negative value.
    /// `None` is "not reported", never "free".
    pub total_cost_usd: Option<f64>,
}

/// Extract token usage (all four counters) and the reported session cost from
/// a Claude CLI stream-json `result` message.
///
/// Returns `None` for any other line, and for a `result` line that carries no
/// `usage.input_tokens` / `usage.output_tokens` (the two counters every
/// result reports — without them there is nothing to record).
fn extract_usage_from_stream_json(json_line: &str) -> Option<StreamJsonUsage> {
    let parsed: serde_json::Value = serde_json::from_str(json_line).ok()?;
    if parsed.get("type")?.as_str()? != "result" {
        return None;
    }
    // Usage can be at result.usage (object result) or top-level usage
    let nested_result = parsed.get("result").filter(|r| r.is_object());
    let usage_value = nested_result
        .and_then(|r| r.get("usage"))
        .or_else(|| parsed.get("usage"))?;
    let usage: crate::claude_protocol::types::UsageInfo =
        serde_json::from_value(usage_value.clone()).ok()?;
    let total_cost_usd = parsed
        .get("total_cost_usd")
        .or_else(|| nested_result.and_then(|r| r.get("total_cost_usd")))
        .and_then(|v| v.as_f64())
        .filter(|c| c.is_finite() && *c >= 0.0);
    Some(StreamJsonUsage {
        input: usage.input_tokens?,
        output: usage.output_tokens?,
        cache_creation: usage.cache_creation_input_tokens.unwrap_or(0),
        cache_read: usage.cache_read_input_tokens.unwrap_or(0),
        total_cost_usd,
    })
}

/// Extract text from Claude CLI stream-json output line
fn extract_text_from_stream_json(json_line: &str) -> Option<String> {
    // Parse the JSON line
    let parsed: serde_json::Value = serde_json::from_str(json_line).ok()?;

    // Handle different message types
    match parsed.get("type")?.as_str()? {
        "assistant" => {
            // Extract text from assistant message content
            let content = parsed.get("message")?.get("content")?.as_array()?;
            let mut text_parts = Vec::new();
            for item in content {
                // Use and_then to gracefully skip items without a "type" field
                // instead of ? which would abort the entire function
                if item.get("type").and_then(|t| t.as_str()) == Some("text") {
                    if let Some(text) = item.get("text").and_then(|t| t.as_str()) {
                        text_parts.push(text.to_string());
                    }
                }
            }
            if text_parts.is_empty() {
                None
            } else {
                Some(text_parts.join(""))
            }
        }
        "content_block_delta" => {
            // Handle streaming deltas (partial text)
            parsed
                .get("delta")?
                .get("text")
                .and_then(|t| t.as_str())
                .map(|s| s.to_string())
        }
        "result" => {
            // Claude Code stream-json returns result as a plain string
            if let Some(text) = parsed.get("result").and_then(|r| r.as_str()) {
                if text.is_empty() {
                    None
                } else {
                    Some(text.to_string())
                }
            } else if let Some(content) = parsed
                .get("result")
                .and_then(|r| r.get("content"))
                .and_then(|c| c.as_array())
            {
                // Fallback: handle object format with content array
                let mut text_parts = Vec::new();
                for item in content {
                    if item.get("type").and_then(|t| t.as_str()) == Some("text") {
                        if let Some(text) = item.get("text").and_then(|t| t.as_str()) {
                            text_parts.push(text.to_string());
                        }
                    }
                }
                if text_parts.is_empty() {
                    None
                } else {
                    Some(text_parts.join(""))
                }
            } else {
                None
            }
        }
        _ => None,
    }
}

/// Run a Claude CLI session inline (as a child process) and wait for completion.
/// Bridge sync → async for observable-bridge pull / start_watcher /
/// reconcile calls from the inline session runner.
///
/// `run_claude_session_inline` is invoked from a sync worker thread that
/// is already inside Tauri's tokio runtime (via `tokio::task::spawn_blocking`
/// or equivalent). The federation bridge methods are `async`, so we
/// need to bridge them back to a blocking call. Mirrors the
/// `demo_workflows::seed_demo_workflows_if_needed` idiom — prefer the
/// caller's runtime via `Handle::try_current` + `block_in_place`, fall
/// back to Tauri's process-wide runtime when not inside one.
fn run_async_inline<F: std::future::Future>(fut: F) -> F::Output {
    match tokio::runtime::Handle::try_current() {
        Ok(rt) => tokio::task::block_in_place(|| rt.block_on(fut)),
        Err(_) => tauri::async_runtime::block_on(fut),
    }
}

/// The inline print-mode child's account config dir, resolved ONCE from the
/// session ctx through the one resolver.
///
/// The inline runner takes no pick of its own: its unit of work is the
/// workflow, whose pick (`loop_controller`) rides `session_ctx.account` as
/// `AccountChoice::Picked` — unless rate-limit rotation has since COOLED that
/// dir, when a fresh pick is taken for this spawn
/// ([`refresh_cooled_pick`](crate::ai_provider::config::refresh_cooled_pick);
/// a `Pinned` choice is never re-drawn). With no choice it is the resolver's no-choice arm
/// (the configured `config_dir`, else nothing) — never the shared
/// `RESOLVED_CONFIG_DIR`, which a sibling spawn's pick rewrites. The launch
/// template, the trust pre-accept, federation and the child's
/// `CLAUDE_CONFIG_DIR` all take this one value.
///
/// `Ok(None)` leaves `CLAUDE_CONFIG_DIR` unset, so the child inherits the
/// ambient default. That is only safe when the ambient default has live
/// credentials — the same check `agent_runtime::spawn_claude_child` makes —
/// so with none it is an `Err` naming why, instead of a child that 401s. A
/// choice whose credentials failed the re-check is logged with its source,
/// so a fall to the ambient account is never silent.
pub(crate) fn resolve_inline_config_dir(
    cli_settings: &crate::settings::ClaudeCliSettings,
    session_ctx: Option<&AiSessionContext>,
) -> Result<Option<String>, String> {
    // Blocking: this whole function runs on the inline runner's sync worker
    // thread, so the re-pick (settings + cooldown reads) may run here directly.
    resolve_inline_config_dir_with(
        cli_settings,
        session_ctx,
        crate::ai_provider::pick_best_account,
        crate::ai_provider::oauth_refresh::default_location_has_valid_credentials,
    )
}

/// [`resolve_inline_config_dir`] with the re-pick and the ambient-default
/// credential check injected, so a test can drive every arm without a real
/// login or roster.
fn resolve_inline_config_dir_with(
    cli_settings: &crate::settings::ClaudeCliSettings,
    session_ctx: Option<&AiSessionContext>,
    pick: impl FnOnce() -> Option<String>,
    default_location_has_valid_credentials: impl FnOnce() -> bool,
) -> Result<Option<String>, String> {
    // No caller choice is NOT re-drawn here (`Err(_)`): the inline runner's
    // no-choice arm is the configured dir, by design.
    let choice = crate::ai_provider::config::refresh_cooled_pick(
        session_ctx.and_then(|c| c.account.clone()),
        pick,
    )
    .unwrap_or(None);
    let choice = choice.as_ref();
    let (dir, source) = crate::ai_provider::get_effective_config_dir_for(cli_settings, choice);
    if dir.is_some() {
        return Ok(dir);
    }
    if source == crate::ai_provider::ClaudeConfigDirSource::RejectedNoCredentials {
        warn!(
            "inline claude session: account {} has no valid credentials \
             (config_dir_source={}); falling back to the ambient default account",
            choice.map_or_else(
                || format!("{:?} (configured config_dir)", cli_settings.config_dir),
                |c| format!("{c:?}"),
            ),
            source.as_str()
        );
    }
    if !default_location_has_valid_credentials() {
        let instance = crate::instance::instance_name().unwrap_or_else(|| "primary".to_string());
        // Marked non-retryable: no back-off makes a login appear, so the
        // retry wrapper must give up at once rather than re-spawn it.
        return Err(format!(
            "{} no authenticated Claude account on this runner — run /login (instance={instance}, config_dir_source={})",
            crate::orchestrator::retry::NON_RETRYABLE_MARKER,
            source.as_str()
        ));
    }
    Ok(None)
}

/// Build the inline runner's `claude` child command, fully env-prepared.
///
/// The env preamble is the crate-standard one for a Claude-CLI spawn seam: the
/// two inherited-session markers, a fresh trace id, the account pin
/// (`CLAUDE_CONFIG_DIR` = `config_dir`, when one resolved), then the
/// credential-value scrub. The pin precedes the scrub exactly as in
/// `ClaudeSession::finalize_child_env`, so a declared model gateway — applied
/// inside the scrub — still wins over it. The scrub is LAST because nothing between here and
/// [`run_claude_session_inline`]'s spawn touches the env — the
/// federation block in between does I/O only — so the strip is
/// last-write-wins by construction. See
/// `crate::terminal::CREDENTIAL_VALUE_ENV_VARS` for why the runner is the
/// chokepoint and why `JWT|KEY|TOKEN|SECRET` redaction misses these names.
///
/// Returned by value so the constructed environment is unit-testable without
/// spawning `claude`.
pub(crate) fn build_inline_child_command(
    program: &str,
    cli_args: &[String],
    working_dir: &str,
    config_dir: Option<&str>,
) -> std::process::Command {
    // `program` comes from `launch_spec::render_program_and_argv`, which is the
    // one place that decides `cmd.exe` (Windows, for npm's `claude.cmd` shim)
    // versus a directly-executed resolved `claude` (everywhere else). Do not
    // reintroduce `cmd_no_window()` here — it hardcodes `cmd.exe`, which does
    // not exist off Windows.
    let mut cmd = crate::process_helpers::no_window(program);
    cmd.args(cli_args)
        .current_dir(working_dir)
        // Remove CLAUDECODE env var to prevent "nested session" detection.
        // The runner spawns Claude CLI as an automation tool, not as a nested session.
        .env_remove("CLAUDECODE")
        // Same rule, sibling marker — see `session::transport::claude_cli` docs.
        .env_remove(qontinui_runner_lib::claude_env::CLAUDE_CHILD_SESSION_ENV)
        .env("QONTINUI_TRACE_ID", uuid::Uuid::new_v4().to_string())
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());

    // The account pin. Without it the child ran under the runner process's
    // ambient account whatever any mode picked.
    if let Some(dir) = config_dir {
        cmd.env("CLAUDE_CONFIG_DIR", dir);
    }

    // Full non-interactive git credential posture — this seam spawns a
    // `claude` that can run `git push`, so without it a credential prompt
    // is an infinite silent hang. One shared list, eight seams; see
    // `credential_helper::non_interactive_git_env`.
    crate::credential_helper::apply_non_interactive_git_env_std(&mut cmd);
    crate::terminal::apply_python_utf8_default_std(&mut cmd);
    crate::terminal::scrub_credential_env_std(&mut cmd);

    cmd
}

/// Returns the session output when complete.
///
/// This is the new "in-runner" execution model that replaces independent process spawning.
/// Claude runs as a child process, we wait for completion, then check checkpoint to continue.
///
/// If `finding_ctx` is provided, the function will parse AI output for [FINDING:...] markers
/// and store detected findings in the database, emitting events for each finding.
///
/// If `progress_ctx` is provided, the function will parse AI output for progress markers
/// and store them in the database, emitting events for each progress update.
///
/// If `pid_tracker` is provided, the child process PID will be stored there so it can be
/// killed by the stop_ai_analysis endpoint.
#[allow(clippy::too_many_arguments)]
#[expect(
    clippy::string_slice,
    reason = "legacy str byte slice — migrate to str::get / char_indices / str_utils::truncate_str; plan 2026-09-14-runner-str-byte-slice-class-has-no-lint-gate"
)]
fn run_claude_session_inline(
    working_dir: &str,
    prompt: &str,
    session_id: &str,
    app_handle: &tauri::AppHandle,
    session_ctx: Option<AiSessionContext>,
    finding_ctx: Option<FindingContext>,
    progress_ctx: Option<ProgressContext>,
    pid_tracker: Option<Arc<std::sync::Mutex<Vec<u32>>>>,
    doctor_handle: Option<&DoctorHandle>,
    reflection_fix_ctx: Option<ReflectionFixContext>,
    step_injection_ctx: Option<StepInjectionContext>,
    model_override: Option<&str>,
    session_manager: Option<&Arc<crate::claude_session::SessionManager>>,
    task_run_id: Option<&str>,
    cli_session_ctx: Option<&CliSessionContext>,
    db_flush_ctx: Option<&DbFlushContext>,
    tool_policy: Option<&crate::workflow::dag_schema::ToolPolicy>,
) -> Result<CliSessionOutput, String> {
    use std::io::{BufRead, BufReader, Read, Write};
    use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
    if let Some(refusal) = crate::model_gateway::spawn_refusal() {
        return Err(refusal);
    }
    use std::sync::{mpsc, Arc};
    use std::thread;
    use std::time::{Duration, Instant};

    info!("Running Claude session inline: {}", session_id);

    // Write prompt to temp file
    let temp_dir = std::env::temp_dir();
    let prompt_file = temp_dir.join(format!("claude_session_{}.txt", session_id));
    std::fs::write(&prompt_file, prompt)
        .map_err(|e| format!("Failed to write prompt file: {}", e))?;

    let prompt_content =
        std::fs::read(&prompt_file).map_err(|e| format!("Failed to read prompt file: {}", e))?;

    // Spawn Claude CLI with stream-json output
    //
    // SECURITY NOTE: bypassPermissions mode rationale
    // ------------------------------------------------
    // We use --permission-mode bypassPermissions because:
    // 1. The qontinui-runner is an AUTOMATION tool that programmatically invokes Claude
    // 2. Interactive permission prompts would block automation (no user to click "Allow")
    // 3. The user has already consented to automation by configuring and running workflows
    // 4. The runner itself provides the security boundary - it controls what prompts are sent
    //
    // Security implications:
    // - Claude can execute any action without per-action confirmation
    // - The runner's workflow configuration is the trust boundary
    // - Users should only run trusted workflow configurations
    //
    // Alternative considered: Using "acceptEdits" mode would still require user interaction
    // for bash commands, which breaks automation. Full bypass is necessary for autonomous operation.
    // Required trailing flags for the `--print`/stream-json workflow spawn. The
    // shared launch seam (below) layers the operator template + the caller-
    // authoritative permission/session/model on top; this vector is the
    // non-negotiable, verbatim tail.
    let mut extra_required = vec![
        "--output-format".to_string(),
        "stream-json".to_string(),
        "--verbose".to_string(),
    ];

    // Model override (e.g., from per-stage config) is fed to the seam as
    // `spec.model` so it wins over any template `--model`.
    if let Some(model) = model_override {
        info!("Using model override for session {}: {}", session_id, model);
    }

    // CLI session ID for restart survival, fed to the seam as session/resume.
    // --session-id pins a NEW session; --resume resumes a previous one. With
    // no caller context a fresh id is minted so argv always carries one
    // (see `CliPin`).
    let cli_pin = cli_session_pin(cli_session_ctx);
    match &cli_pin {
        CliPin::Resume(id) => info!(
            "Resuming Claude CLI session {} for runner session {}",
            id, session_id
        ),
        CliPin::New(id) => info!(
            "Using Claude CLI session ID {} for runner session {}",
            id, session_id
        ),
    }

    // ── Blueprint tool policy (Phase 3) ───────────────────────────────────
    // Translate the policy into CLI flags (--allowedTools/--disallowedTools)
    // plus, for argument-scoped denies, an ephemeral --settings <file> JSON
    // block (the carrier that works under bypassPermissions). When the policy
    // is None this is a complete no-op: zero extra args, no settings file.
    // These are non-negotiable required flags, so they ride `extra_required`
    // (the verbatim tail, never reordered or deduped).
    let tool_policy_settings_path: Option<std::path::PathBuf>;
    if let Some(policy) = tool_policy {
        let (extra_args, settings_json) =
            crate::claude_session::tool_policy_args::build_tool_policy_cli(policy);
        let extra_arg_count = extra_args.len();
        extra_required.extend(extra_args);
        tool_policy_settings_path = if let Some(json) = settings_json {
            let settings_file =
                temp_dir.join(format!("claude_session_settings_{}.json", session_id));
            match std::fs::write(&settings_file, &json) {
                Ok(()) => {
                    extra_required.push("--settings".to_string());
                    extra_required.push(settings_file.to_string_lossy().to_string());
                    info!(
                        "Wrote tool-policy settings for session {} to {}",
                        session_id,
                        settings_file.display()
                    );
                    Some(settings_file)
                }
                Err(e) => {
                    // A settings-write failure must not silently drop the
                    // argument-scoped deny — fail the spawn loudly.
                    return Err(format!("Failed to write tool-policy settings file: {}", e));
                }
            }
        } else {
            None
        };
        info!(
            "Applied tool policy for session {}: {} extra arg(s), settings={}",
            session_id,
            extra_arg_count,
            tool_policy_settings_path.is_some()
        );
    } else {
        tool_policy_settings_path = None;
    }
    let _ = &tool_policy_settings_path;

    // Compose the flag vector through the shared launch seam, then let
    // `render_program_and_argv` pick the program: `cmd /c claude …` on Windows
    // (for npm's `claude.cmd` shim), a directly-executed resolved `claude`
    // everywhere else. The operator's global template + per-account command
    // layer in here; with no operator config the composed tail is
    // byte-identical to the historical argv.
    let spec = stream_json_launch_spec(cli_pin, model_override, extra_required);
    // ONE account resolution, so the launch template, the trust pre-accept,
    // federation and the child's `CLAUDE_CONFIG_DIR` name the same account —
    // the session ctx's choice (the workflow's own pick), never the shared
    // resolved dir (`resolve_inline_config_dir`).
    let config_dir = {
        let ai = crate::settings::get_ai_settings();
        resolve_inline_config_dir(&ai.claude_cli, session_ctx.as_ref())?
    };
    let launch_cfg =
        crate::session::launch_spec::LaunchConfig::from_settings(config_dir.as_deref());
    let (program, cli_args) =
        crate::session::launch_spec::render_program_and_argv(&spec, &launch_cfg);

    // DERIVE the workspace-trust pre-accept for `working_dir` before the child
    // starts. Untrusted here does not prompt (non-interactive child) -- it
    // silently DROPS the workspace's hooks and MCP servers instead.
    //
    // Phases 2 + 4 of `2026-08-20-worktree-spawn-autonomy-and-trust-preconditions`.
    // This used to be an unconditional `ensure_workspace_trusted`, which WROTE
    // precisely when the flag was absent or `false` -- i.e. it minted trust for
    // whatever directory it was handed. The SYNC door is used because this whole
    // function is blocking: conjunct 1 therefore falls to its locally observable
    // arm and the dial is read from cache, both of which say so in the report
    // rather than pretending coord was asked.
    {
        let gate = crate::claude_session::trust_gate::pre_accept_for_account_sync(
            working_dir,
            config_dir.as_deref(),
            crate::claude_session::trust_gate::SpawnSurface::NonInteractive,
        );
        if let Some(refusal) = gate.decision.refusal() {
            return Err(refusal);
        }
    }

    let mut cmd =
        build_inline_child_command(&program, &cli_args, working_dir, config_dir.as_deref());

    // ── Observable-bridge federation: spawn-time pull + watcher ───────
    //
    // Plan 2026-05-24-federation-verify-and-gitop.md. Resolve the
    // federation context (`tenant_id` + `device_id` + `account_name` +
    // `session_id`), then run each registered bridge's pull + watcher.
    // All steps short-circuit silently on missing identity / no global
    // bridge — federation is best-effort and never blocks the spawn.
    let federation_ctx_opt = match crate::claude_session::federation::build_federation_ctx(
        session_id,
        working_dir,
        config_dir.as_deref(),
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
                task_run_id,
                session_ctx.as_ref(),
            ),
            || {
                run_async_inline(crate::session::resolve_new_session_tenant_in(Some(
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
    let federation_ctx_opt = if let Some(mut ctx) = federation_ctx_opt {
        // pull + start_watching must run in async context. Inline runner
        // is invoked from a sync worker thread that itself runs inside
        // Tauri's tokio runtime — match the `demo_workflows.rs` idiom.
        // Iterate every registered observable bridge: a per-bridge pull
        // failure skips that bridge's watcher but never kills the session
        // or the other bridges. Returns the ctx (with any post-pull
        // baselines recorded) so the exit path can reconcile.
        run_async_inline(async {
            for b in qontinui_runner_lib::observable_bridge::global_registry() {
                match b.pull(&mut ctx).await {
                    Ok(()) => {
                        if let Err(e) = std::sync::Arc::clone(b).start_watching(&ctx).await {
                            warn!(
                                "federation[{}]: start_watching failed for session {} ({}); \
                                 continuing without in-session watcher — reconcile will still run",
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
        });
        Some(ctx)
    } else {
        None
    };

    // In a systemd scope of its own, so the session is not charged to the
    // runner's group.
    let launch = crate::headless_scope::Launch::PIPED;
    let mut child = match crate::headless_scope::spawn(&mut cmd, launch) {
        Ok(c) => c,
        Err(e) => {
            // Stop every federation watcher we just installed so a
            // spawn failure does not leak an orphan `notify` hook.
            if let Some(ctx) = federation_ctx_opt.as_ref() {
                run_async_inline(async {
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

    // Store child PID for stop functionality
    let child_pid = child.id();
    if let Some(ref tracker) = pid_tracker {
        if let Ok(mut pids) = tracker.lock() {
            pids.push(child_pid);
            info!(
                "Registered AI process PID {} for session {}",
                child_pid, session_id
            );
        }
    }

    // Register inline PID with SessionManager for stale task sweep visibility
    if let (Some(sm), Some(trid)) = (session_manager, task_run_id) {
        sm.register_inline_pid(trid, child_pid);
    }

    // Track activity for timeout (created early so Doctor registration can use it)
    let now_secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    let last_activity = Arc::new(AtomicU64::new(now_secs));
    let last_activity_stdout = last_activity.clone();

    // Register with Doctor health monitoring
    if let Some(handle) = doctor_handle {
        let reg = crate::doctor::ProcessRegistration {
            pid: child_pid,
            process_type: crate::doctor::ProcessType::SessionStreaming,
            label: format!("Claude session: {}", session_id),
            last_activity: Some(last_activity.clone()),
        };
        if let Err(e) = handle.register_blocking(reg) {
            warn!("Failed to register session with Doctor: {}", e);
        }
    }

    // Helper to remove PID from tracker when we're done
    let remove_pid = |tracker: &Option<Arc<std::sync::Mutex<Vec<u32>>>>| {
        if let Some(ref t) = tracker {
            if let Ok(mut pids) = t.lock() {
                pids.retain(|&p| p != child_pid);
                info!("Unregistered AI process PID {}", child_pid);
            }
        }
        // Also unregister from Doctor
        if let Some(handle) = doctor_handle {
            let _ = handle.unregister_blocking(child_pid);
        }
        // Remove inline PID from SessionManager
        if let (Some(sm), Some(trid)) = (session_manager, task_run_id) {
            sm.remove_inline_pid(trid);
        }
    };

    // Write prompt to stdin
    if let Some(mut stdin) = child.stdin.take() {
        stdin
            .write_all(&prompt_content)
            .map_err(|e| format!("Failed to write to Claude stdin: {}", e))?;
    }

    let has_output = Arc::new(AtomicBool::new(false));
    let has_output_heartbeat = has_output.clone();

    // Flag to signal processor threads that the AI process has exited.
    // Without this, processor threads block forever on recv() if the stdout
    // thread is abandoned (timeout) and never drops the channel senders.
    let session_done = Arc::new(AtomicBool::new(false));
    let session_done_finding = session_done.clone();
    let session_done_progress = session_done.clone();
    let session_done_reflection = session_done.clone();

    // ── Blueprint FailNode detector (Phase 3 §3.2 point 2) ────────────────
    // Defense-in-depth for the tool-NAME layer: under bypass the CLI already
    // blocks denied/disallowed tools, so this is post-hoc and rarely fires.
    // Only armed when a policy is present AND on_violation == FailNode. The
    // first violating tool name is recorded; after the stream completes the
    // session result is marked failed. We do NOT kill the child mid-stream.
    let failnode_policy: Option<crate::workflow::dag_schema::ToolPolicy> = tool_policy
        .filter(|p| p.on_violation == crate::workflow::dag_schema::ViolationAction::FailNode)
        .cloned();
    let failnode_violation: Arc<std::sync::Mutex<Option<String>>> =
        Arc::new(std::sync::Mutex::new(None));
    let failnode_violation_stdout = failnode_violation.clone();

    // Blueprint telemetry (Phase 4 §3.3): de-duplicated, order-preserving
    // list of tool names observed during this session. Populated in the
    // stdout stream thread, read after join to build `tools_used`.
    let tools_used: Arc<std::sync::Mutex<Vec<String>>> =
        Arc::new(std::sync::Mutex::new(Vec::new()));
    let tools_used_stdout = tools_used.clone();

    // Heartbeat thread
    let app_handle_heartbeat = app_handle.clone();
    let session_ctx_heartbeat = session_ctx.clone();
    let (stop_tx, stop_rx) = mpsc::channel::<()>();
    let start_time = Instant::now();

    let heartbeat_handle = thread::spawn(move || {
        let mut last_update = 0u64;
        loop {
            if super::heartbeat::heartbeat_should_stop(&stop_rx) {
                break;
            }
            thread::sleep(Duration::from_millis(100));

            if has_output_heartbeat.load(Ordering::Relaxed) {
                continue;
            }

            let elapsed_secs = start_time.elapsed().as_secs();
            if elapsed_secs > 0 && elapsed_secs.is_multiple_of(30) && elapsed_secs != last_update {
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

    // Channel for parsed findings (sent from stdout thread to finding processor thread)
    let (finding_tx, finding_rx) = mpsc::channel::<ParsedFinding>();

    // Channel for parsed progress markers (sent from stdout thread to progress processor thread)
    let (progress_tx, progress_rx) = mpsc::channel::<ParsedProgress>();

    // Channel for parsed reflection fixes (sent from stdout thread to reflection fix processor thread)
    let (reflection_fix_tx, reflection_fix_rx) = mpsc::channel::<ParsedReflectionFix>();

    // Channel for parsed causal chain links (sent from stdout thread, stored post-session)
    let (causal_chain_tx, causal_chain_rx) = mpsc::channel::<ParsedCausalLink>();

    // Channel for injected steps (sent from stdout thread, collected in main)
    let (injected_step_tx, injected_step_rx) = mpsc::channel::<ExecutionStepConfig>();

    // Stdout reader thread
    let stdout = child.stdout.take();
    let app_handle_stdout = app_handle.clone();
    let has_output_stdout = has_output.clone();
    let session_ctx_stdout = session_ctx.clone();
    let finding_ctx_for_stdout = finding_ctx.clone();
    let progress_ctx_for_stdout = progress_ctx.clone();
    let step_injection_ctx_for_stdout = step_injection_ctx.clone();

    // On Windows, save the raw pipe handle before moving stdout into the reader thread.
    // After the Claude process exits, child processes may still hold inherited copies of
    // the pipe's write end, preventing EOF. Closing the read end from the main thread
    // unblocks the reader thread's BufReader::lines() immediately.
    #[cfg(target_os = "windows")]
    let stdout_raw_handle = stdout.as_ref().map(|s| s.as_raw_handle());

    // Shared buffer for accumulated text, so we can read it even if the stdout
    // thread hangs (e.g., on Windows when child processes hold pipe handles open).
    let shared_output_buf = Arc::new(std::sync::Mutex::new(String::new()));
    let shared_output_for_thread = shared_output_buf.clone();

    // DB flush thread — periodically writes accumulated AI output to the database
    // so that output survives runner restarts. Only active when db_flush_ctx is provided.
    let shared_output_for_flush = shared_output_buf.clone();
    let session_done_flush = session_done.clone();
    let (flush_stop_tx, flush_stop_rx) = mpsc::channel::<()>();
    let db_flush_handle = if let Some(flush_ctx) = db_flush_ctx {
        let task_run_id = flush_ctx.task_run_id.clone();
        let iteration = flush_ctx.iteration;
        let flush_buf = shared_output_for_flush;
        Some(thread::spawn(move || {
            let mut last_flushed_len = 0usize;
            loop {
                // Wait 30 seconds or until stopped
                match flush_stop_rx.recv_timeout(Duration::from_secs(30)) {
                    Ok(()) => break, // Stop signal
                    Err(mpsc::RecvTimeoutError::Disconnected) => break,
                    Err(mpsc::RecvTimeoutError::Timeout) => {} // Time to flush
                }
                if session_done_flush.load(Ordering::Relaxed) {
                    break;
                }
                // Partial-AI-output flush is pending a PG port; see Bug 4 in
                // plans/sqlite-vestige-followup.md. The scaffolding (thread,
                // stop channel, snapshot buffer) is kept in place so the
                // eventual flush implementation can plug in without rewiring.
                let current_len = flush_buf.lock().map(|buf| buf.len()).unwrap_or(0);
                let _ = last_flushed_len;
                let _ = current_len;
                let _ = iteration;
            }
        }))
    } else {
        None
    };

    // Shared token usage buffer — survives stdout thread join timeout
    let shared_usage: Arc<std::sync::Mutex<Option<StreamJsonUsage>>> =
        Arc::new(std::sync::Mutex::new(None));
    let shared_usage_for_thread = shared_usage.clone();

    let stdout_handle = thread::spawn(move || {
        let mut all_text = String::new();
        // Create finding parser if we have a finding context
        let mut finding_parser = if finding_ctx_for_stdout.is_some() {
            Some(FindingParser::new())
        } else {
            None
        };

        // Create progress parser if we have a progress context
        let mut progress_parser = if progress_ctx_for_stdout.is_some() {
            Some(ProgressParser::new())
        } else {
            None
        };

        // Always create reflection fix and causal chain parsers.
        // These are lightweight state machines with zero cost when no markers appear.
        // Previously gated on reflection_fix_ctx.is_some(), but this caused fixes to
        // be silently dropped if the context was missing due to an upstream wiring issue.
        // The processor thread handles missing context by inferring it from session data.
        let mut reflection_fix_parser = Some(ReflectionFixParser::new());
        let mut causal_chain_parser = Some(CausalChainParser::new());

        // Create step injection parser if we have a step injection context
        let mut step_injection_parser = if step_injection_ctx_for_stdout.is_some() {
            Some(InjectedStepParser::new())
        } else {
            None
        };

        // Track token usage from the CLI result message
        let mut session_usage: Option<StreamJsonUsage> = None;

        // Buffer to accumulate text until we have complete lines for finding/progress parsing.
        // Stream-json sends partial text chunks (content_block_delta), so markers like
        // [FINDING:code_bug:high] or [PROGRESS: 50/100] can be split across multiple events.
        // We need to buffer and only parse complete lines (ending with \n).
        let mut line_buffer = String::new();

        if let Some(stdout) = stdout {
            let reader = BufReader::new(stdout);
            for line in reader.lines().map_while(Result::ok) {
                // Extract token usage from result message (comes at end of session)
                if session_usage.is_none() {
                    if let Some(usage) = extract_usage_from_stream_json(&line) {
                        session_usage = Some(usage);
                        // Sync to shared buffer so usage survives thread join timeout
                        if let Ok(mut shared) = shared_usage_for_thread.lock() {
                            *shared = Some(usage);
                        }
                    }
                }

                // Update activity time
                let now = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap_or_default()
                    .as_secs();
                last_activity_stdout.store(now, Ordering::Relaxed);

                // Extract tool activity from assistant messages with tool_use blocks
                // (needed because bypassPermissions mode doesn't send can_use_tool control requests)
                if let Some(activity) = extract_tool_activity_from_stream_json(&line) {
                    // Emit a tracing span for each tool call for observability
                    for (tool_name, _tool_id) in extract_tool_call_data(&line) {
                        // Blueprint telemetry: accumulate de-duped tool names.
                        if let Ok(mut used) = tools_used_stdout.lock() {
                            push_tool_used(&mut used, &tool_name);
                        }
                        let _tool_span = tracing::info_span!("qontinui.ai.tool_call",
                            ai.tool_name = %tool_name,
                        )
                        .entered();
                        // Span closes immediately — tool calls are point-in-time events
                        // since we can't track when the tool finishes from the stream

                        // Blueprint FailNode detector: record the FIRST tool that
                        // violates the policy (defense-in-depth; the CLI already
                        // blocks it natively under bypass).
                        if let Some(ref policy) = failnode_policy {
                            if crate::claude_session::tool_policy_args::tool_violates_policy(
                                policy, &tool_name,
                            ) {
                                if let Ok(mut slot) = failnode_violation_stdout.lock() {
                                    if slot.is_none() {
                                        warn!(
                                            "Tool-policy FailNode violation: observed tool '{}'",
                                            tool_name
                                        );
                                        *slot = Some(tool_name.clone());
                                    }
                                }
                            }
                        }
                    }
                    let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                        emit_ai_output(
                            &app_handle_stdout,
                            &activity,
                            "tool_activity",
                            None,
                            session_ctx_stdout.as_ref(),
                        );
                    }));
                }

                // Extract text from JSON
                if let Some(text) = extract_text_from_stream_json(&line) {
                    has_output_stdout.store(true, Ordering::Relaxed);
                    if !text.is_empty() {
                        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                            emit_ai_output(
                                &app_handle_stdout,
                                &text,
                                "claude",
                                None,
                                session_ctx_stdout.as_ref(),
                            );
                        }));

                        // Buffer text and parse complete lines for findings and progress
                        line_buffer.push_str(&text);

                        // Process complete lines from the buffer
                        while let Some(newline_pos) = line_buffer.find('\n') {
                            let complete_line = line_buffer[..newline_pos].to_string();
                            line_buffer = line_buffer[newline_pos + 1..].to_string();

                            // Parse for findings
                            if let Some(ref mut parser) = finding_parser {
                                if let Some(parsed_finding) = parser.process_line(&complete_line) {
                                    // Send the parsed finding to the processor thread
                                    let _ = finding_tx.send(parsed_finding);
                                }
                            }

                            // Parse for progress markers
                            if let Some(ref mut parser) = progress_parser {
                                if let Some(parsed_progress) = parser.parse_line(&complete_line) {
                                    // Send the parsed progress to the processor thread
                                    let _ = progress_tx.send(parsed_progress);
                                }
                            }

                            // Parse for reflection fix markers
                            if let Some(ref mut parser) = reflection_fix_parser {
                                if let Some(parsed_fix) = parser.process_line(&complete_line) {
                                    let _ = reflection_fix_tx.send(parsed_fix);
                                }
                            }

                            // Parse for causal chain markers
                            if let Some(ref mut parser) = causal_chain_parser {
                                if let Some(parsed_link) = parser.process_line(&complete_line) {
                                    let _ = causal_chain_tx.send(parsed_link);
                                }
                            }

                            // Parse for step injection markers
                            if let Some(ref mut parser) = step_injection_parser {
                                if let Some(injected_step) =
                                    parser.process_line::<ExecutionStepConfig>(&complete_line)
                                {
                                    let _ = injected_step_tx.send(injected_step);
                                }
                            }
                        }

                        all_text.push_str(&text);

                        // Sync accumulated text to shared buffer periodically
                        // so it's available even if this thread hangs on pipe read
                        if let Ok(mut buf) = shared_output_for_thread.lock() {
                            *buf = all_text.clone();
                        }
                    }
                }
            }
        }

        // Process any remaining text in the buffer (final line without trailing newline)
        if !line_buffer.is_empty() {
            if let Some(ref mut parser) = finding_parser {
                if let Some(parsed_finding) = parser.process_line(&line_buffer) {
                    let _ = finding_tx.send(parsed_finding);
                }
            }
            if let Some(ref mut parser) = progress_parser {
                if let Some(parsed_progress) = parser.parse_line(&line_buffer) {
                    let _ = progress_tx.send(parsed_progress);
                }
            }
            if let Some(ref mut parser) = reflection_fix_parser {
                if let Some(parsed_fix) = parser.process_line(&line_buffer) {
                    let _ = reflection_fix_tx.send(parsed_fix);
                }
            }
            if let Some(ref mut parser) = causal_chain_parser {
                if let Some(parsed_link) = parser.process_line(&line_buffer) {
                    let _ = causal_chain_tx.send(parsed_link);
                }
            }
            if let Some(ref mut parser) = step_injection_parser {
                if let Some(injected_step) =
                    parser.process_line::<ExecutionStepConfig>(&line_buffer)
                {
                    let _ = injected_step_tx.send(injected_step);
                }
            }
        }

        // Final sync
        if let Ok(mut buf) = shared_output_for_thread.lock() {
            *buf = all_text.clone();
        }

        (all_text, session_usage)
    });

    // Finding processor thread - stores findings in DB and emits events
    let app_handle_findings = app_handle.clone();
    let finding_ctx_for_processor = finding_ctx.clone();
    let session_ctx_for_findings = session_ctx.clone();

    let finding_processor_handle = thread::spawn(move || {
        let mut detected_findings: Vec<Finding> = Vec::new();

        // Only process if we have a finding context
        if let Some(ctx) = finding_ctx_for_processor {
            // PG is the primary DB; check availability once.
            let pg_available = crate::database::pg::PgDb::try_global().is_some();

            // Process incoming findings from the channel.
            // Use recv_timeout + session_done check so we don't block forever
            // if the stdout thread is abandoned and never drops the sender.
            loop {
                let parsed_finding = match finding_rx.recv_timeout(Duration::from_secs(2)) {
                    Ok(f) => f,
                    Err(mpsc::RecvTimeoutError::Timeout) => {
                        if session_done_finding.load(Ordering::Relaxed) {
                            break;
                        }
                        continue;
                    }
                    Err(mpsc::RecvTimeoutError::Disconnected) => break,
                };
                // Log the detection
                info!(
                    "Detected finding: {} ({}:{})",
                    parsed_finding.title,
                    parsed_finding.category.as_str(),
                    parsed_finding.severity.as_str()
                );

                // Store in database if PG is available
                if pg_available {
                    // Check if this is a resolved finding (marked via :resolved modifier)
                    let is_resolved = parsed_finding.is_resolved;

                    let insert_result = {
                        let pg = crate::database::pg::PgDb::global();
                        tauri::async_runtime::block_on(pg.insert_parsed_finding(
                            &ctx.task_run_id,
                            ctx.session_num,
                            &parsed_finding,
                        ))
                    };
                    match insert_result {
                        Ok(finding) => {
                            // Emit appropriate event to frontend based on status
                            let event_name = if is_resolved {
                                "finding_resolved"
                            } else {
                                "finding_detected"
                            };

                            let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                                if let Err(e) = app_handle_findings.emit(event_name, &finding) {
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

                            // Also emit as AI output for visibility in the session log
                            let finding_msg = if is_resolved {
                                format!(
                                    "✅ Finding resolved: [{}:{}] {}",
                                    finding.category.as_str(),
                                    finding.severity.as_str(),
                                    finding.title
                                )
                            } else {
                                format!(
                                    "📋 Finding detected: [{}:{}] {}",
                                    finding.category.as_str(),
                                    finding.severity.as_str(),
                                    finding.title
                                )
                            };
                            let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                                emit_ai_output(
                                    &app_handle_findings,
                                    &finding_msg,
                                    "finding",
                                    None,
                                    session_ctx_for_findings.as_ref(),
                                );
                            }));

                            // Async-enrich security findings with vulnerability intelligence
                            if parsed_finding.category == crate::findings::FindingCategory::Security
                            {
                                let description = finding.description.clone();
                                let task_run_id = ctx.task_run_id.clone();
                                let finding_title = finding.title.clone();
                                tauri::async_runtime::spawn(async move {
                                    let ka =
                                        crate::knowledge_acquisition::KnowledgeAcquisition::new();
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
                            warn!("Failed to store finding '{}': {}", parsed_finding.title, e);
                        }
                    }
                }
            }
        } else {
            // No finding context - just drain the channel to avoid blocking
            loop {
                match finding_rx.recv_timeout(Duration::from_secs(2)) {
                    Ok(_) => {}
                    Err(mpsc::RecvTimeoutError::Timeout) => {
                        if session_done_finding.load(Ordering::Relaxed) {
                            break;
                        }
                    }
                    Err(mpsc::RecvTimeoutError::Disconnected) => break,
                }
            }
        }

        detected_findings
    });

    // Progress processor thread - stores progress markers in DB and emits events
    let app_handle_progress = app_handle.clone();
    let progress_ctx_for_processor = progress_ctx.clone();
    let session_ctx_for_progress = session_ctx.clone();

    let progress_processor_handle = thread::spawn(move || {
        let mut progress_count: u32 = 0;

        // Only process if we have a progress context
        if let Some(ctx) = progress_ctx_for_processor {
            // Use PgDb for progress storage (async via tauri's runtime)
            let pg = crate::database::pg::PgDb::try_global();

            // Process incoming progress markers from the channel.
            // Use recv_timeout + session_done check so we don't block forever
            // if the stdout thread is abandoned and never drops the sender.
            loop {
                let parsed_progress = match progress_rx.recv_timeout(Duration::from_secs(2)) {
                    Ok(p) => p,
                    Err(mpsc::RecvTimeoutError::Timeout) => {
                        if session_done_progress.load(Ordering::Relaxed) {
                            break;
                        }
                        continue;
                    }
                    Err(mpsc::RecvTimeoutError::Disconnected) => break,
                };
                // Log the detection
                debug!(
                    "Detected progress: {} - {}/{}",
                    parsed_progress.marker_type,
                    parsed_progress.current,
                    parsed_progress
                        .total
                        .map(|t| t.to_string())
                        .unwrap_or_else(|| "?".to_string())
                );

                // Handle STEP_COMPLETE markers specially for granular checkpointing
                let is_step_complete = parsed_progress.marker_type
                    == crate::workflow_state::progress_markers::STEP_COMPLETE;

                // Build extra JSON data for step_complete markers (includes sub_step_id)
                let data_json = if is_step_complete {
                    parsed_progress
                        .sub_step_id
                        .as_ref()
                        .map(|id| serde_json::json!({ "sub_step_id": id }).to_string())
                } else {
                    None
                };

                // Store in database via PG
                if let Some(ref pg) = pg {
                    match tauri::async_runtime::block_on(pg.save_step_progress_marker(
                        &ctx.checkpoint_id,
                        &parsed_progress.marker_type,
                        parsed_progress.current,
                        parsed_progress.total,
                        parsed_progress.description.as_deref(),
                        data_json.as_deref(),
                    )) {
                        Ok(_marker_id) => {
                            progress_count += 1;

                            // Emit progress event to frontend
                            let progress_event = serde_json::json!({
                                "checkpoint_id": ctx.checkpoint_id,
                                "task_run_id": ctx.task_run_id,
                                "marker_type": parsed_progress.marker_type,
                                "current": parsed_progress.current,
                                "total": parsed_progress.total,
                                "percentage": parsed_progress.percentage(),
                                "description": parsed_progress.description,
                            });

                            let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                                if let Err(e) =
                                    app_handle_progress.emit("step_progress", &progress_event)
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

                            // Emit special event for STEP_COMPLETE markers (sub-step granular checkpointing)
                            if is_step_complete {
                                if let Some(ref sub_step_id) = parsed_progress.sub_step_id {
                                    let sub_step_event = serde_json::json!({
                                        "checkpoint_id": ctx.checkpoint_id,
                                        "task_run_id": ctx.task_run_id,
                                        "sub_step_id": sub_step_id,
                                        "description": parsed_progress.description,
                                    });
                                    let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(
                                        || {
                                            if let Err(e) = app_handle_progress
                                                .emit("sub_step_complete", &sub_step_event)
                                            {
                                                warn!(
                                                    "Failed to emit sub_step_complete event: {}",
                                                    e
                                                );
                                            }
                                        },
                                    ));
                                    info!(
                                        "Sub-step completed: {} (checkpoint: {})",
                                        sub_step_id, ctx.checkpoint_id
                                    );
                                }
                            }

                            // Emit as AI output for visibility in the session log
                            let progress_msg = if let Some(total) = parsed_progress.total {
                                let pct = if total > 0 {
                                    (parsed_progress.current as f64 / total as f64 * 100.0) as u32
                                } else {
                                    0
                                };
                                format!(
                                    "📊 Progress: {}/{} ({}%) - {}",
                                    parsed_progress.current,
                                    total,
                                    pct,
                                    parsed_progress.marker_type
                                )
                            } else {
                                format!(
                                    "📊 Progress: {} - {}",
                                    parsed_progress.current, parsed_progress.marker_type
                                )
                            };

                            let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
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
                            warn!(
                                "Failed to store progress marker '{}': {}",
                                parsed_progress.marker_type, e
                            );
                        }
                    }
                }
            }
        } else {
            // No progress context - just drain the channel to avoid blocking
            loop {
                match progress_rx.recv_timeout(Duration::from_secs(2)) {
                    Ok(_) => {}
                    Err(mpsc::RecvTimeoutError::Timeout) => {
                        if session_done_progress.load(Ordering::Relaxed) {
                            break;
                        }
                    }
                    Err(mpsc::RecvTimeoutError::Disconnected) => break,
                }
            }
        }

        progress_count
    });

    // Reflection fix processor thread - stores reflection fixes in DB and emits events
    let app_handle_reflection = app_handle.clone();
    let reflection_fix_ctx_for_processor = reflection_fix_ctx.clone();
    let session_ctx_for_reflection = session_ctx.clone();

    let reflection_fix_processor_handle = thread::spawn(move || {
        let mut fix_count: u32 = 0;

        if let Some(ctx) = reflection_fix_ctx_for_processor {
            // Use recv_timeout + session_done check so we don't block forever
            // if the stdout thread is abandoned and never drops the sender.
            loop {
                let parsed_fix = match reflection_fix_rx.recv_timeout(Duration::from_secs(2)) {
                    Ok(f) => f,
                    Err(mpsc::RecvTimeoutError::Timeout) => {
                        if session_done_reflection.load(Ordering::Relaxed) {
                            break;
                        }
                        continue;
                    }
                    Err(mpsc::RecvTimeoutError::Disconnected) => break,
                };
                info!(
                    "Detected reflection fix: {} (type: {}, confidence: {})",
                    parsed_fix.description, parsed_fix.fix_type, parsed_fix.confidence
                );

                {
                    let input = CreateReflectionFixInput {
                        source_task_run_id: ctx.source_task_run_id.clone(),
                        reflection_task_run_id: ctx.reflection_task_run_id.clone(),
                        source_finding_id: parsed_fix.source_finding_id,
                        source_knowledge_id: None,
                        fix_type: parsed_fix.fix_type.clone(),
                        fix_description: parsed_fix.description.clone(),
                        file_changed: parsed_fix.file_changed,
                        old_value: parsed_fix.old_value,
                        new_value: parsed_fix.new_value,
                        confidence: parsed_fix.confidence.clone(),
                        source_agent: parsed_fix.source_agent,
                        reasoning: parsed_fix.reasoning,
                        alternatives_considered: parsed_fix.alternatives_considered,
                    };

                    let insert_result: Result<crate::reflection::types::ReflectionFix, String> = {
                        let pg = crate::database::pg::PgDb::global();
                        match tauri::async_runtime::block_on(pg.save_reflection_fix(&input)) {
                            Ok(fix) => {
                                // Set reflection_scope via PG
                                if parsed_fix.scope.as_deref() == Some("universal") {
                                    let _ = tauri::async_runtime::block_on(pg.update_fix_scope(
                                        &fix.id,
                                        "universal",
                                        None,
                                        parsed_fix.applicability.as_deref(),
                                    ));
                                } else {
                                    let is_project_fix = matches!(
                                        fix.fix_type.as_str(),
                                        "project_environment"
                                            | "project_architecture"
                                            | "project_test_pattern"
                                            | "project_recurring_issue"
                                    );
                                    if is_project_fix {
                                        let _ =
                                            tauri::async_runtime::block_on(pg.update_fix_scope(
                                                &fix.id,
                                                "project",
                                                ctx.project_path.as_deref(),
                                                None,
                                            ));
                                    }
                                }
                                // Link error_events via PG
                                if let Some(ref finding_id) = fix.source_finding_id {
                                    let _ = tauri::async_runtime::block_on(
                                        pg.link_error_events_to_fix(&fix.id, finding_id),
                                    );
                                }
                                Ok(fix)
                            }
                            Err(e) => Err(e),
                        }
                    };
                    match insert_result {
                        Ok(fix) => {
                            fix_count += 1;

                            let msg = format!(
                                "Reflection fix recorded: [{}:{}] {}",
                                fix.fix_type, fix.confidence, fix.fix_description
                            );
                            let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                                emit_ai_output(
                                    &app_handle_reflection,
                                    &msg,
                                    "reflection_fix",
                                    None,
                                    session_ctx_for_reflection.as_ref(),
                                );
                            }));

                            // Emit event to frontend
                            let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                                if let Err(e) =
                                    app_handle_reflection.emit("reflection_fix_recorded", &fix)
                                {
                                    warn!("Failed to emit reflection_fix_recorded event: {}", e);
                                }
                            }));

                            // Auto-apply safe fix types
                            let should_auto_apply = matches!(
                                (fix.fix_type.as_str(), fix.confidence.as_str()),
                                ("knowledge_base_update", "high" | "medium")
                                    | ("context_addition", "high")
                                    | ("instruction_clarification", "high")
                                    | ("workflow_step_rewrite", "high")
                                    | ("project_environment", "high" | "medium")
                                    | ("project_architecture", "high" | "medium")
                                    | ("project_test_pattern", "high" | "medium")
                                    | ("project_recurring_issue", "high" | "medium")
                            );

                            if should_auto_apply {
                                match fix.fix_type.as_str() {
                                    // Project-scoped fix types — create knowledge with project_path
                                    "project_environment"
                                    | "project_architecture"
                                    | "project_test_pattern"
                                    | "project_recurring_issue" => {
                                        let category = fix.fix_type.as_str();
                                        let related_files: Vec<String> =
                                            fix.file_changed.iter().cloned().collect();

                                        let knowledge_result = {
                                            let pg = crate::database::pg::PgDb::global();
                                            let kid = uuid::Uuid::new_v4().to_string();
                                            let related_files_json =
                                                serde_json::to_string(&related_files)
                                                    .unwrap_or_default();
                                            tauri::async_runtime::block_on(
                                                pg.create_task_knowledge(
                                                    &kid,
                                                    &ctx.source_task_run_id,
                                                    category,
                                                    "reflection",
                                                    1,
                                                    &fix.fix_description,
                                                    fix.file_changed.as_deref(),
                                                    &fix.confidence,
                                                    &related_files_json,
                                                ),
                                            )
                                        };
                                        match knowledge_result {
                                            Ok(knowledge_id) => {
                                                // Set project_path on the knowledge entry
                                                if let Some(ref pp) = ctx.project_path {
                                                    let pg = crate::database::pg::PgDb::global();
                                                    let _ = tauri::async_runtime::block_on(
                                                        pg.update_task_knowledge_project_path(
                                                            &knowledge_id,
                                                            pp,
                                                        ),
                                                    );
                                                }

                                                info!(
                                                    "Auto-applied project fix as knowledge: {} (category={}, project={:?})",
                                                    knowledge_id, category, ctx.project_path
                                                );
                                                // Best-effort embed so the row is searchable via Tier 0.
                                                {
                                                    let pg = crate::database::pg::PgDb::global();
                                                    let _ = tauri::async_runtime::block_on(
                                                        pg.embed_knowledge_content(
                                                            &knowledge_id,
                                                            &fix.fix_description,
                                                        ),
                                                    );
                                                }
                                                let auto_msg = format!(
                                                    "Auto-applied project fix as {} knowledge: {}",
                                                    category, fix.fix_description
                                                );
                                                let _ = std::panic::catch_unwind(
                                                    std::panic::AssertUnwindSafe(|| {
                                                        emit_ai_output(
                                                            &app_handle_reflection,
                                                            &auto_msg,
                                                            "reflection_auto_apply",
                                                            None,
                                                            session_ctx_for_reflection.as_ref(),
                                                        );
                                                    }),
                                                );
                                            }
                                            Err(e) => warn!(
                                                "Failed to auto-apply project fix as knowledge: {}",
                                                e
                                            ),
                                        }
                                    }
                                    "knowledge_base_update" | "context_addition" => {
                                        // Create task knowledge entry (existing behavior)
                                        let category = match fix.fix_type.as_str() {
                                            "knowledge_base_update" => "recurring_pattern",
                                            "context_addition" => "context",
                                            _ => "observation",
                                        };

                                        let related_files: Vec<String> =
                                            fix.file_changed.iter().cloned().collect();

                                        let kb_result = {
                                            let pg = crate::database::pg::PgDb::global();
                                            let kid = uuid::Uuid::new_v4().to_string();
                                            let related_files_json =
                                                serde_json::to_string(&related_files)
                                                    .unwrap_or_default();
                                            tauri::async_runtime::block_on(
                                                pg.create_task_knowledge(
                                                    &kid,
                                                    &ctx.source_task_run_id,
                                                    category,
                                                    "reflection",
                                                    1,
                                                    &fix.fix_description,
                                                    fix.file_changed.as_deref(),
                                                    &fix.confidence,
                                                    &related_files_json,
                                                ),
                                            )
                                        };
                                        match kb_result {
                                            Ok(knowledge_id) => {
                                                info!("Auto-applied reflection fix as knowledge entry: {}", knowledge_id);
                                                // Best-effort embed so the row is searchable via Tier 0.
                                                {
                                                    let pg = crate::database::pg::PgDb::global();
                                                    let _ = tauri::async_runtime::block_on(
                                                        pg.embed_knowledge_content(
                                                            &knowledge_id,
                                                            &fix.fix_description,
                                                        ),
                                                    );
                                                }
                                                let auto_msg = format!(
                                                    "Auto-applied fix as {} knowledge: {}",
                                                    category, fix.fix_description
                                                );
                                                let _ = std::panic::catch_unwind(
                                                    std::panic::AssertUnwindSafe(|| {
                                                        emit_ai_output(
                                                            &app_handle_reflection,
                                                            &auto_msg,
                                                            "reflection_auto_apply",
                                                            None,
                                                            session_ctx_for_reflection.as_ref(),
                                                        );
                                                    }),
                                                );
                                            }
                                            Err(e) => warn!(
                                                "Failed to auto-apply fix as knowledge: {}",
                                                e
                                            ),
                                        }
                                    }
                                    "instruction_clarification" | "workflow_step_rewrite" => {
                                        use crate::generation_rules as rules;
                                        use crate::step_registry::step_type_knowledge;

                                        // Check if this fix targets a specific step type
                                        if let Some(step_type) =
                                            step_type_knowledge::infer_step_type_from_fix(
                                                &fix.fix_description,
                                            )
                                        {
                                            // Create step type knowledge entry (system-specific layer)
                                            let title =
                                                rules::truncate_to_title(&fix.fix_description);
                                            let stk_input =
                                                step_type_knowledge::InsertKnowledgeInput {
                                                    step_type: step_type.clone(),
                                                    layer: "system_specific".to_string(),
                                                    title: title.clone(),
                                                    content: fix.fix_description.clone(),
                                                    priority: 5,
                                                    provenance: "reflection".to_string(),
                                                    source_fix_id: Some(fix.id.clone()),
                                                };
                                            let stk_result = {
                                                let pg = crate::database::pg::PgDb::global();
                                                tauri::async_runtime::block_on(
                                                    pg.insert_step_type_knowledge(&stk_input),
                                                )
                                            };
                                            match stk_result {
                                                Ok(entry) => {
                                                    info!("Auto-applied reflection fix as step type knowledge: {} (step_type={})", entry.id, step_type);
                                                    let auto_msg = format!(
                                                        "Auto-applied fix as step type knowledge [{}]: {}",
                                                        step_type, title
                                                    );
                                                    let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                                                        emit_ai_output(
                                                            &app_handle_reflection,
                                                            &auto_msg,
                                                            "reflection_auto_apply",
                                                            None,
                                                            session_ctx_for_reflection.as_ref(),
                                                        );
                                                    }));
                                                }
                                                Err(e) => warn!("Failed to auto-apply fix as step type knowledge: {}", e),
                                            }
                                        } else {
                                            // No step type detected — skip generation rule creation.
                                            // Reflection fixes about the reflection process itself
                                            // (instruction_clarification, workflow_step_rewrite) would
                                            // pollute schema_context/hardener/verification agents that
                                            // generate USER workflows, not reflection prompts.
                                            info!(
                                                "Skipping generation rule creation for reflection fix {}: \
                                                 reflection-scoped {} fixes without a step type target \
                                                 are not applicable to user workflow generation",
                                                fix.id, fix.fix_type
                                            );
                                        }
                                    }
                                    _ => {}
                                }
                            }

                            // Direct promotion: create a generation rule immediately
                            // for qualifying fix types at high/medium confidence.
                            {
                                let fixes_slice = [fix];
                                let rules_result = {
                                    let pg = crate::database::pg::PgDb::global();
                                    tauri::async_runtime::block_on(
                                        pg.create_rules_from_reflection_fixes(&fixes_slice),
                                    )
                                };
                                match rules_result {
                                    Ok(n) if n > 0 => {
                                        info!(
                                            "Created {} generation rule(s) directly from reflection fix",
                                            n
                                        );
                                    }
                                    Err(e) => {
                                        warn!(
                                            "Failed to create generation rules from reflection fix: {}",
                                            e
                                        );
                                    }
                                    _ => {}
                                }
                            }
                        }
                        Err(e) => {
                            warn!("Failed to store reflection fix: {}", e);
                        }
                    }
                }
            }
        } else {
            // No explicit reflection fix context — try to infer it from session data.
            // This handles cases where the context wasn't wired through (defensive fallback).
            let inferred_ctx: Option<ReflectionFixContext> = session_ctx_for_reflection
                .as_ref()
                .and_then(|sc| {
                    let reflection_task_run_id = sc.context.task_run_id.clone();
                    // Look up source_task_run_id from PG
                    let source_id: Option<String> = {
                        let pg = crate::database::pg::PgDb::global();
                        tauri::async_runtime::block_on(pg.get_source_task_run_id_for_reflection(&reflection_task_run_id)).ok()?
                    };
                    let source_task_run_id = source_id?;
                    info!(
                        "Inferred reflection fix context from session data: source={}, reflection={}",
                        source_task_run_id, reflection_task_run_id
                    );
                    Some(ReflectionFixContext {
                        source_task_run_id,
                        reflection_task_run_id,
                        project_path: crate::mcp::shared::current_project_path(),
                    })
                });

            if let Some(ctx) = inferred_ctx {
                // We successfully inferred the context — process fixes normally
                loop {
                    let parsed_fix = match reflection_fix_rx.recv_timeout(Duration::from_secs(2)) {
                        Ok(f) => f,
                        Err(mpsc::RecvTimeoutError::Timeout) => {
                            if session_done_reflection.load(Ordering::Relaxed) {
                                break;
                            }
                            continue;
                        }
                        Err(mpsc::RecvTimeoutError::Disconnected) => break,
                    };
                    info!(
                        "Detected reflection fix (inferred ctx): {} (type: {}, confidence: {})",
                        parsed_fix.description, parsed_fix.fix_type, parsed_fix.confidence
                    );

                    {
                        let input = CreateReflectionFixInput {
                            source_task_run_id: ctx.source_task_run_id.clone(),
                            reflection_task_run_id: ctx.reflection_task_run_id.clone(),
                            source_finding_id: parsed_fix.source_finding_id,
                            source_knowledge_id: None,
                            fix_type: parsed_fix.fix_type.clone(),
                            fix_description: parsed_fix.description.clone(),
                            file_changed: parsed_fix.file_changed,
                            old_value: parsed_fix.old_value,
                            new_value: parsed_fix.new_value,
                            confidence: parsed_fix.confidence.clone(),
                            source_agent: parsed_fix.source_agent,
                            reasoning: parsed_fix.reasoning,
                            alternatives_considered: parsed_fix.alternatives_considered,
                        };

                        let fix_result = {
                            let pg = crate::database::pg::PgDb::global();
                            tauri::async_runtime::block_on(pg.save_reflection_fix(&input))
                        };
                        match fix_result {
                            Ok(fix) => {
                                fix_count += 1;
                                info!(
                                    "Stored reflection fix via inferred context: {} (type: {})",
                                    fix.id, fix.fix_type
                                );
                                // Emit event to frontend
                                let msg = format!(
                                    "Reflection fix recorded: [{}:{}] {}",
                                    fix.fix_type, fix.confidence, fix.fix_description
                                );
                                let _ =
                                    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                                        emit_ai_output(
                                            &app_handle_reflection,
                                            &msg,
                                            "reflection_fix",
                                            None,
                                            session_ctx_for_reflection.as_ref(),
                                        );
                                    }));
                            }
                            Err(e) => {
                                warn!("Failed to store reflection fix (inferred ctx): {}", e);
                            }
                        }
                    }
                }
            } else {
                // No context and couldn't infer — just drain the channel
                let mut drain_count = 0u32;
                loop {
                    match reflection_fix_rx.recv_timeout(Duration::from_secs(2)) {
                        Ok(parsed_fix) => {
                            drain_count += 1;
                            warn!(
                                "Dropping reflection fix (no context): {} (type: {}, confidence: {})",
                                parsed_fix.description, parsed_fix.fix_type, parsed_fix.confidence
                            );
                        }
                        Err(mpsc::RecvTimeoutError::Timeout) => {
                            if session_done_reflection.load(Ordering::Relaxed) {
                                break;
                            }
                        }
                        Err(mpsc::RecvTimeoutError::Disconnected) => break,
                    }
                }
                if drain_count > 0 {
                    warn!(
                        "Dropped {} reflection fix(es) because no reflection context was available and could not be inferred",
                        drain_count
                    );
                }
            }
        }

        fix_count
    });

    // Stderr reader thread
    let stderr = child.stderr.take();

    #[cfg(target_os = "windows")]
    let stderr_raw_handle = stderr.as_ref().map(|s| s.as_raw_handle());

    let stderr_handle = thread::spawn(move || {
        let mut output = String::new();
        if let Some(mut stderr) = stderr {
            let _ = stderr.read_to_string(&mut output);
        }
        output
    });

    // Wait for process to complete.
    // Health monitoring is handled by the Doctor service, which observes
    // process health (CPU, memory, activity) and emits events when stuck.
    // The Doctor never kills processes — it only notifies the frontend.
    let status = match child.wait() {
        Ok(status) => status,
        Err(e) => {
            session_done.store(true, Ordering::Relaxed);
            let _ = stop_tx.send(());
            let _ = heartbeat_handle.join();
            let _ = flush_stop_tx.send(());
            if let Some(handle) = db_flush_handle {
                let _ = handle.join();
            }
            let _ = std::fs::remove_file(&prompt_file);
            if let Some(ref p) = tool_policy_settings_path {
                let _ = std::fs::remove_file(p);
            }
            remove_pid(&pid_tracker);
            return Err(format!("Failed to wait for Claude: {}", e));
        }
    };

    // Signal all processor threads that the AI process has exited.
    // This unblocks any recv_timeout loops within ~2 seconds.
    session_done.store(true, Ordering::Relaxed);

    // Cleanup
    let _ = stop_tx.send(());
    let _ = heartbeat_handle.join();

    // Stop the DB flush thread
    let _ = flush_stop_tx.send(());
    if let Some(handle) = db_flush_handle {
        let _ = handle.join();
    }

    // On Windows, close the stdout pipe's read end now that the process has exited.
    // This unblocks the reader thread immediately if child processes are still
    // holding inherited copies of the pipe's write end.
    #[cfg(target_os = "windows")]
    if let Some(raw_handle) = stdout_raw_handle {
        unsafe {
            // SAFETY: The handle was obtained from ChildStdout before it was moved
            // into the reader thread. Closing it here causes the reader's read() to
            // return an error, terminating the BufReader::lines() loop. The reader
            // thread will then exit and join() will return promptly.
            windows_sys::Win32::Foundation::CloseHandle(
                raw_handle as windows_sys::Win32::Foundation::HANDLE,
            );
        }
    }

    // On Windows, also close the stderr pipe's read end.
    #[cfg(target_os = "windows")]
    if let Some(raw_handle) = stderr_raw_handle {
        unsafe {
            windows_sys::Win32::Foundation::CloseHandle(
                raw_handle as windows_sys::Win32::Foundation::HANDLE,
            );
        }
    }

    // Join stdout thread with a bounded wait (fallback for non-Windows or edge cases).
    // On Windows the handle close above should make this return immediately, but
    // the timeout acts as a safety net.
    let (all_output, cli_token_usage) = {
        let (join_tx, join_rx) = mpsc::channel::<(String, Option<StreamJsonUsage>)>();
        let _ = thread::spawn(move || {
            let result = stdout_handle
                .join()
                .unwrap_or_else(|_| (String::new(), None));
            let _ = join_tx.send(result);
        });
        match join_rx.recv_timeout(Duration::from_secs(10)) {
            Ok(result) => result,
            Err(_) => {
                warn!(
                    "Session {}: stdout thread didn't finish within 10s after process exit. \
                     Child process likely holding pipe handle. Using buffered output.",
                    session_id
                );
                // Fall back to the shared buffers which were synced periodically
                let text = shared_output_buf
                    .lock()
                    .map(|s| s.clone())
                    .unwrap_or_default();
                let usage = shared_usage.lock().ok().and_then(|u| *u);
                (text, usage)
            }
        }
    };

    let stderr_output =
        join_with_timeout(stderr_handle, Duration::from_secs(5), "stderr", session_id);
    // Wait for processor threads to complete.
    // With session_done set, these should exit within ~2s. The 10s timeout is a safety net.
    let detected_findings = join_with_timeout(
        finding_processor_handle,
        Duration::from_secs(10),
        "finding_processor",
        session_id,
    );
    let progress_count = join_with_timeout(
        progress_processor_handle,
        Duration::from_secs(10),
        "progress_processor",
        session_id,
    );
    let reflection_fix_count = join_with_timeout(
        reflection_fix_processor_handle,
        Duration::from_secs(10),
        "reflection_fix_processor",
        session_id,
    );
    // Collect all injected steps from the channel
    let mut injected_steps: Vec<ExecutionStepConfig> = Vec::new();
    while let Ok(step) = injected_step_rx.try_recv() {
        injected_steps.push(step);
    }

    // Store parsed causal chain links in the database
    let mut causal_link_count = 0u32;
    {
        let causal_links: Vec<ParsedCausalLink> = {
            let mut links = Vec::new();
            while let Ok(link) = causal_chain_rx.try_recv() {
                links.push(link);
            }
            links
        };

        if !causal_links.is_empty() {
            let pg = crate::database::pg::PgDb::global();
            let rfx_ctx = reflection_fix_ctx.as_ref();
            let task_run_id = rfx_ctx.map(|c| c.source_task_run_id.as_str());

            // Resolve workflow_name from PG
            let workflow_name: Option<String> = task_run_id.and_then(|id| {
                tauri::async_runtime::block_on(pg.get_workflow_name_for_task_run(id)).ok()
            });

            for link in &causal_links {
                match tauri::async_runtime::block_on(pg.insert_causal_event(
                    &link.cause_type,
                    &link.cause_ref,
                    &link.effect_type,
                    &link.effect_ref,
                    &link.relationship,
                    "medium", // AI-identified links are medium confidence
                    "ai_identified",
                    workflow_name.as_deref(),
                    task_run_id,
                    Some(&link.description),
                )) {
                    Ok(()) => causal_link_count += 1,
                    Err(e) => warn!("Failed to store causal link: {}", e),
                }
            }
        }
    }

    let _ = std::fs::remove_file(&prompt_file);
    if let Some(ref p) = tool_policy_settings_path {
        let _ = std::fs::remove_file(p);
    }

    // Log summary of detected findings
    if !detected_findings.is_empty() {
        info!(
            "Session {} detected {} findings",
            session_id,
            detected_findings.len()
        );
    }

    // Log summary of progress markers
    if progress_count > 0 {
        info!(
            "Session {} recorded {} progress markers",
            session_id, progress_count
        );
    }

    // Log summary of reflection fixes
    if reflection_fix_count > 0 {
        info!(
            "Session {} recorded {} reflection fixes",
            session_id, reflection_fix_count
        );
    }

    // Log summary of causal chain links
    if causal_link_count > 0 {
        info!(
            "Session {} recorded {} causal chain links",
            session_id, causal_link_count
        );
    }

    // Log summary of injected steps
    if !injected_steps.is_empty() {
        info!(
            "Session {} collected {} injected verification step(s)",
            session_id,
            injected_steps.len()
        );
    }

    // Emit stderr if any
    if !stderr_output.is_empty() {
        for line in stderr_output.lines() {
            let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                emit_ai_output(
                    app_handle,
                    &format!("[stderr] {}", line),
                    "claude",
                    None,
                    session_ctx.as_ref(),
                );
            }));
        }
    }

    let mut success = status.success();

    // ── Blueprint FailNode enforcement (Phase 3 §3.2 point 2) ─────────────
    // If a FailNode-mode tool policy recorded a violation during the stream,
    // mark the session failed so the caller treats the node as a
    // critical_failure, and surface a [FINDING:error] line (which the UI and
    // finding pipeline render) describing the violating tool + node.
    let failnode_tool = failnode_violation.lock().ok().and_then(|s| s.clone());
    // Blueprint telemetry (Phase 4): surface the rejected tool (if any).
    let tools_rejected: Vec<String> = failnode_tool.iter().cloned().collect();
    if let Some(tool) = failnode_tool {
        success = false;
        let finding_line = format!(
            "[FINDING:error] Tool-policy violation in node '{}': the agentic step \
             used the forbidden tool '{}', which the node's tool policy blocks \
             (on_violation: fail_node).",
            session_id, tool
        );
        warn!(
            "Session {} failed by tool-policy FailNode: forbidden tool '{}' observed",
            session_id, tool
        );
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            emit_ai_output(
                app_handle,
                &finding_line,
                "claude",
                None,
                session_ctx.as_ref(),
            );
        }));
    }

    if let Some(usage) = cli_token_usage {
        info!(
            "Session {} token usage: input={}, output={}, cache_create={}, cache_read={}, total={}, reported_cost_usd={:?}",
            session_id,
            usage.input,
            usage.output,
            usage.cache_creation,
            usage.cache_read,
            usage.input + usage.output,
            usage.total_cost_usd
        );
    }

    info!(
        "Session {} completed: success={}, output_len={}, findings={}, progress_markers={}, reflection_fixes={}, injected_steps={}",
        session_id,
        success,
        all_output.len(),
        detected_findings.len(),
        progress_count,
        reflection_fix_count,
        injected_steps.len()
    );

    // Remove PID from tracker now that session is complete
    remove_pid(&pid_tracker);

    // ── Observable-bridge federation: session-end reconcile ──────────
    //
    // Final pass after the subprocess exits, before the function
    // returns. Stops the per-session watcher (idempotent), pushes any
    // deltas the watcher missed, and logs the per-bridge report.
    if let Some(ctx) = federation_ctx_opt.as_ref() {
        for b in qontinui_runner_lib::observable_bridge::global_registry() {
            let category = b.category();
            let report = run_async_inline(async {
                b.stop_watching(ctx.session_id).await;
                b.reconcile(ctx).await
            });
            crate::claude_session::federation::log_bridge_report(category, ctx, report);
        }
    }

    let tools_used_final: Vec<String> = tools_used.lock().map(|v| v.clone()).unwrap_or_default();

    Ok(CliSessionOutput {
        success,
        output: all_output,
        injected_steps,
        input_tokens: cli_token_usage.map(|u| u.input),
        output_tokens: cli_token_usage.map(|u| u.output),
        cache_creation_tokens: cli_token_usage.map(|u| u.cache_creation),
        cache_read_tokens: cli_token_usage.map(|u| u.cache_read),
        total_cost_usd: cli_token_usage.and_then(|u| u.total_cost_usd),
        tools_used: tools_used_final,
        tools_rejected,
    })
}

/// Run Claude session with retry support.
///
/// Wraps `run_claude_session_inline` with exponential backoff retry logic.
/// On transient failures, the error context is injected into the prompt for the retry.
///
/// # Arguments
/// * `retry_config` - Retry configuration (if None, no retry)
/// * All other arguments are passed to `run_claude_session_inline`
///
/// # Returns
/// * `(bool, String, Option<RetryState>)` - (success, output, retry_state if retries occurred)
#[allow(clippy::too_many_arguments)]
pub fn run_claude_session_with_retry(
    working_dir: &str,
    prompt: &str,
    session_id: &str,
    app_handle: &tauri::AppHandle,
    session_ctx: Option<AiSessionContext>,
    finding_ctx: Option<FindingContext>,
    progress_ctx: Option<ProgressContext>,
    pid_tracker: Option<Arc<std::sync::Mutex<Vec<u32>>>>,
    retry_config: Option<&RetryConfig>,
    doctor_handle: Option<&DoctorHandle>,
    reflection_fix_ctx: Option<ReflectionFixContext>,
    step_injection_ctx: Option<StepInjectionContext>,
    model_override: Option<&str>,
    session_manager: Option<&Arc<crate::claude_session::SessionManager>>,
    task_run_id: Option<&str>,
    cli_session_ctx: Option<&CliSessionContext>,
    db_flush_ctx: Option<&DbFlushContext>,
    tool_policy: Option<&crate::workflow::dag_schema::ToolPolicy>,
) -> Result<CliSessionRetryOutput, String> {
    use std::thread;
    use std::time::Duration;

    // If no retry config or retry disabled, just run once
    let config = match retry_config {
        Some(cfg) if cfg.enabled => cfg,
        _ => {
            let result = run_claude_session_inline(
                working_dir,
                prompt,
                session_id,
                app_handle,
                session_ctx,
                finding_ctx,
                progress_ctx,
                pid_tracker,
                doctor_handle,
                reflection_fix_ctx,
                step_injection_ctx,
                model_override,
                session_manager,
                task_run_id,
                cli_session_ctx,
                db_flush_ctx,
                tool_policy,
            )?;
            return Ok(CliSessionRetryOutput {
                success: result.success,
                output: result.output,
                retry_state: None,
                injected_steps: result.injected_steps,
                input_tokens: result.input_tokens,
                output_tokens: result.output_tokens,
                cache_creation_tokens: result.cache_creation_tokens,
                cache_read_tokens: result.cache_read_tokens,
                total_cost_usd: result.total_cost_usd,
                tools_used: result.tools_used,
                tools_rejected: result.tools_rejected,
            });
        }
    };

    let retry_service = RetryService::new(config.clone());
    let mut retry_state = RetryState::new();
    let mut current_prompt = prompt.to_string();

    loop {
        // Clone contexts for each attempt (they might be consumed)
        let mut ctx_clone = session_ctx.clone();
        let finding_ctx_clone = finding_ctx.clone();
        let progress_ctx_clone = progress_ctx.clone();
        let pid_tracker_clone = pid_tracker.clone();
        let reflection_fix_ctx_clone = reflection_fix_ctx.clone();
        let step_injection_ctx_clone = step_injection_ctx.clone();

        // Update retry information on the context if this is a retry attempt
        if retry_state.attempt > 0 {
            if let Some(ref mut ctx) = ctx_clone {
                // Update the inner ExecutionContext with retry information
                ctx.context.retry_attempt = retry_state.attempt;
                // Set retry_of to the session_id to indicate which session is being retried
                ctx.context.retry_of = Some(session_id.to_string());
            }
        }

        // Try to run the session
        let result = run_claude_session_inline(
            working_dir,
            &current_prompt,
            session_id,
            app_handle,
            ctx_clone,
            finding_ctx_clone,
            progress_ctx_clone,
            pid_tracker_clone,
            doctor_handle,
            reflection_fix_ctx_clone,
            step_injection_ctx_clone,
            model_override,
            session_manager,
            task_run_id,
            cli_session_ctx,
            db_flush_ctx,
            tool_policy,
        );

        match result {
            Ok(cli_output) => {
                // Session succeeded (or at least completed without error)
                if retry_state.attempt > 0 {
                    info!(
                        "Session {} succeeded after {} retries",
                        session_id, retry_state.attempt
                    );
                }
                return Ok(CliSessionRetryOutput {
                    success: cli_output.success,
                    output: cli_output.output,
                    retry_state: Some(retry_state),
                    injected_steps: cli_output.injected_steps,
                    input_tokens: cli_output.input_tokens,
                    output_tokens: cli_output.output_tokens,
                    cache_creation_tokens: cli_output.cache_creation_tokens,
                    cache_read_tokens: cli_output.cache_read_tokens,
                    total_cost_usd: cli_output.total_cost_usd,
                    tools_used: cli_output.tools_used,
                    tools_rejected: cli_output.tools_rejected,
                });
            }
            Err(error) => {
                // Session failed - check if we should retry
                let decision = retry_service.should_retry(&error, &retry_state);

                match decision {
                    crate::orchestrator::RetryDecision::Retry { delay_ms, feedback } => {
                        // Check if feedback will be injected
                        let will_inject_feedback =
                            config.feedback_injection && !feedback.is_empty();

                        // Record this attempt
                        retry_state.record_attempt(&error, delay_ms, will_inject_feedback);

                        // Emit retry attempt event to frontend
                        let task_run_id_str = session_ctx
                            .as_ref()
                            .map(|ctx| ctx.context.task_run_id.as_str())
                            .unwrap_or(session_id);
                        StatusEventEmitter::emit_retry_attempt(
                            app_handle,
                            task_run_id_str,
                            &retry_state,
                            false,
                            Some(delay_ms),
                            config.max_retries,
                        );

                        warn!(
                            "Session {} failed (attempt {}), retrying in {}ms: {}",
                            session_id, retry_state.attempt, delay_ms, error
                        );

                        // Wait before retry
                        thread::sleep(Duration::from_millis(delay_ms));

                        // If feedback injection is enabled, prepend error context to prompt
                        if will_inject_feedback {
                            current_prompt = format!("{}\n\n---\n\n{}", feedback, prompt);
                            info!(
                                "Injected {} chars of feedback context for retry",
                                feedback.len()
                            );
                        }
                    }
                    crate::orchestrator::RetryDecision::GiveUp { reason } => {
                        // Record final attempt and give up
                        retry_state.record_attempt(&error, 0, false);

                        // Emit exhausted retry event to frontend
                        let task_run_id_str = session_ctx
                            .as_ref()
                            .map(|ctx| ctx.context.task_run_id.as_str())
                            .unwrap_or(session_id);
                        StatusEventEmitter::emit_retry_attempt(
                            app_handle,
                            task_run_id_str,
                            &retry_state,
                            true,
                            None,
                            config.max_retries,
                        );

                        warn!(
                            "Session {} giving up after {} attempts: {}",
                            session_id, retry_state.attempt, reason
                        );

                        return Err(format!(
                            "Session failed after {} attempts: {} (last error: {})",
                            retry_state.attempt, reason, error
                        ));
                    }
                }
            }
        }
    }
}

/// Run an interactive Claude CLI session using the bidirectional stream-json protocol.
///
/// Unlike `run_claude_session_inline` which sends a single prompt and waits for completion,
/// this function spawns a `ClaudeSession` that supports multiple turns, user message queuing,
/// and interrupt. The session is registered with the `SessionManager` so the frontend can
/// interact with it via the `ai_session` Tauri commands.
///
/// Returns `(success, output)` after the session completes.
#[allow(clippy::too_many_arguments)]
pub fn run_claude_session_interactive(
    working_dir: &str,
    prompt: &str,
    session_id: &str,
    app_handle: &tauri::AppHandle,
    session_ctx: Option<AiSessionContext>,
    finding_ctx: Option<FindingContext>,
    progress_ctx: Option<ProgressContext>,
    pid_tracker: Option<Arc<std::sync::Mutex<Vec<u32>>>>,
    session_manager: &Arc<crate::claude_session::SessionManager>,
    task_run_id: &str,
    doctor_handle: Option<&DoctorHandle>,
    _reflection_fix_ctx: Option<ReflectionFixContext>,
    _step_injection_ctx: Option<StepInjectionContext>,
    model_override: Option<&str>,
    tool_policy: Option<&crate::workflow::dag_schema::ToolPolicy>,
) -> Result<CliSessionOutput, String> {
    use crate::claude_session::ClaudeSession;
    use crate::commands::ai_session::emit_session_state;
    use std::sync::Arc;

    info!(
        "Starting interactive Claude session: {} (task_run_id: {})",
        session_id, task_run_id
    );

    // Spawn the interactive session (performs init handshake)
    let session = ClaudeSession::spawn(
        working_dir,
        session_id,
        app_handle,
        session_ctx.clone(),
        finding_ctx,
        progress_ctx,
        pid_tracker,
        model_override,
        None, // worktree — promoted later via ClaudeSession::promote_to_worktree
        tool_policy,
        None, // cli_session_ctx — non-chat spawn; `cli_session_pin` mints its --session-id
        None, // agent_log_emitter — non-interactive path, no coord agent_logs
        // Autonomous / chat spawn: never prompts (plan 2026-09-20 Phase 9).
        crate::session::launch_spec::PermissionMode::BypassPermissions,
    )?;

    // Register with Doctor health monitoring
    if let Some(handle) = doctor_handle {
        let reg = crate::doctor::ProcessRegistration {
            pid: session.pid(),
            process_type: crate::doctor::ProcessType::SessionStreaming,
            label: format!("Claude interactive session: {}", session_id),
            last_activity: Some(session.last_activity_tracker()),
        };
        if let Err(e) = handle.register_blocking(reg) {
            warn!("Failed to register interactive session with Doctor: {}", e);
        }
    }

    let session = Arc::new(session);

    // Register with session manager so frontend can interact
    session_manager.register(task_run_id, session.clone())?;

    // Emit initial "ready" state
    emit_session_state(app_handle, task_run_id, session_id, session.state());

    // Send the initial prompt
    session.send_initial_prompt(prompt)?;

    // Emit "processing" state
    emit_session_state(app_handle, task_run_id, session_id, session.state());

    // Wait for the session to complete (blocks until CLI exits)
    let (success, output) = session.wait_for_completion(None)?;

    // If session didn't reach Closed (e.g. timeout), close it explicitly
    if session.state() != crate::claude_session::SessionState::Closed {
        warn!(
            "Session {} not closed after wait_for_completion (state: {}), closing explicitly",
            session_id,
            session.state()
        );
        let _ = session.close();
    }

    // Emit "closed" state
    emit_session_state(
        app_handle,
        task_run_id,
        session_id,
        crate::claude_session::SessionState::Closed,
    );

    // Unregister from session manager
    session_manager.remove(task_run_id);

    // Unregister from Doctor health monitoring
    if let Some(handle) = doctor_handle {
        let _ = handle.unregister_blocking(session.pid());
    }

    info!(
        "Interactive session {} completed (success={}, output={} chars)",
        session_id,
        success,
        output.len()
    );

    // Note: Step injection and token tracking not implemented for interactive sessions yet
    Ok(CliSessionOutput {
        success,
        output,
        injected_steps: Vec::new(),
        input_tokens: None,
        output_tokens: None,
        cache_creation_tokens: None,
        cache_read_tokens: None,
        total_cost_usd: None,
        tools_used: Vec::new(),
        tools_rejected: Vec::new(),
    })
}

/// Run an interactive Claude CLI session with retry support.
///
/// Wraps `run_claude_session_interactive` with the same retry logic as
/// `run_claude_session_with_retry`.
#[allow(clippy::too_many_arguments)]
pub fn run_claude_session_interactive_with_retry(
    working_dir: &str,
    prompt: &str,
    session_id: &str,
    app_handle: &tauri::AppHandle,
    session_ctx: Option<AiSessionContext>,
    finding_ctx: Option<FindingContext>,
    progress_ctx: Option<ProgressContext>,
    pid_tracker: Option<Arc<std::sync::Mutex<Vec<u32>>>>,
    retry_config: Option<&RetryConfig>,
    session_manager: &Arc<crate::claude_session::SessionManager>,
    task_run_id: &str,
    doctor_handle: Option<&DoctorHandle>,
    reflection_fix_ctx: Option<ReflectionFixContext>,
    step_injection_ctx: Option<StepInjectionContext>,
    model_override: Option<&str>,
    tool_policy: Option<&crate::workflow::dag_schema::ToolPolicy>,
) -> Result<CliSessionRetryOutput, String> {
    use std::thread;
    use std::time::Duration;

    // If no retry config or retry disabled, just run once
    let config = match retry_config {
        Some(cfg) if cfg.enabled => cfg,
        _ => {
            let result = run_claude_session_interactive(
                working_dir,
                prompt,
                session_id,
                app_handle,
                session_ctx,
                finding_ctx,
                progress_ctx,
                pid_tracker,
                session_manager,
                task_run_id,
                doctor_handle,
                reflection_fix_ctx,
                step_injection_ctx,
                model_override,
                tool_policy,
            )?;
            return Ok(CliSessionRetryOutput {
                success: result.success,
                output: result.output,
                retry_state: None,
                injected_steps: result.injected_steps,
                input_tokens: result.input_tokens,
                output_tokens: result.output_tokens,
                cache_creation_tokens: result.cache_creation_tokens,
                cache_read_tokens: result.cache_read_tokens,
                total_cost_usd: result.total_cost_usd,
                tools_used: result.tools_used,
                tools_rejected: result.tools_rejected,
            });
        }
    };

    let retry_service = RetryService::new(config.clone());
    let mut retry_state = RetryState::new();
    let mut current_prompt = prompt.to_string();

    loop {
        let mut ctx_clone = session_ctx.clone();
        let finding_ctx_clone = finding_ctx.clone();
        let progress_ctx_clone = progress_ctx.clone();
        let pid_tracker_clone = pid_tracker.clone();
        let reflection_fix_ctx_clone = reflection_fix_ctx.clone();
        let step_injection_ctx_clone = step_injection_ctx.clone();

        // Update retry information on the context if this is a retry attempt
        if retry_state.attempt > 0 {
            if let Some(ref mut ctx) = ctx_clone {
                ctx.context.retry_attempt = retry_state.attempt;
                ctx.context.retry_of = Some(session_id.to_string());
            }
        }

        let result = run_claude_session_interactive(
            working_dir,
            &current_prompt,
            session_id,
            app_handle,
            ctx_clone,
            finding_ctx_clone,
            progress_ctx_clone,
            pid_tracker_clone,
            session_manager,
            task_run_id,
            doctor_handle,
            reflection_fix_ctx_clone,
            step_injection_ctx_clone,
            model_override,
            tool_policy,
        );

        match result {
            Ok(cli_output) => {
                if retry_state.attempt > 0 {
                    info!(
                        "Interactive session {} succeeded after {} retries",
                        session_id, retry_state.attempt
                    );
                }
                return Ok(CliSessionRetryOutput {
                    success: cli_output.success,
                    output: cli_output.output,
                    retry_state: Some(retry_state),
                    injected_steps: cli_output.injected_steps,
                    input_tokens: cli_output.input_tokens,
                    output_tokens: cli_output.output_tokens,
                    cache_creation_tokens: cli_output.cache_creation_tokens,
                    cache_read_tokens: cli_output.cache_read_tokens,
                    total_cost_usd: cli_output.total_cost_usd,
                    tools_used: cli_output.tools_used,
                    tools_rejected: cli_output.tools_rejected,
                });
            }
            Err(error) => {
                let decision = retry_service.should_retry(&error, &retry_state);

                match decision {
                    crate::orchestrator::RetryDecision::Retry { delay_ms, feedback } => {
                        let will_inject_feedback =
                            config.feedback_injection && !feedback.is_empty();

                        retry_state.record_attempt(&error, delay_ms, will_inject_feedback);

                        // Emit retry attempt event to frontend
                        StatusEventEmitter::emit_retry_attempt(
                            app_handle,
                            task_run_id,
                            &retry_state,
                            false,
                            Some(delay_ms),
                            config.max_retries,
                        );

                        warn!(
                            "Interactive session {} failed (attempt {}), retrying in {}ms: {}",
                            session_id, retry_state.attempt, delay_ms, error
                        );

                        thread::sleep(Duration::from_millis(delay_ms));

                        if will_inject_feedback {
                            current_prompt = format!("{}\n\n---\n\n{}", feedback, prompt);
                        }
                    }
                    crate::orchestrator::RetryDecision::GiveUp { reason } => {
                        retry_state.record_attempt(&error, 0, false);

                        // Emit exhausted retry event to frontend
                        StatusEventEmitter::emit_retry_attempt(
                            app_handle,
                            task_run_id,
                            &retry_state,
                            true,
                            None,
                            config.max_retries,
                        );

                        warn!(
                            "Interactive session {} giving up after {} attempts: {}",
                            session_id, retry_state.attempt, reason
                        );

                        return Err(format!(
                            "Session failed after {} attempts: {} (last error: {})",
                            retry_state.attempt, reason, error
                        ));
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod usage_extraction_tests {
    use super::{extract_usage_from_stream_json, StreamJsonUsage};

    /// A recorded `claude -p --output-format stream-json --verbose` session:
    /// init, three assistant messages (two sharing one API message id, as the
    /// CLI emits them per content block), a tool result, and the terminal
    /// `result` event that carries the session totals.
    const RECORDED_SESSION: &str = include_str!("fixtures/stream_json_session_with_cache.jsonl");

    /// What the stdout loop in `run_claude_session_inline` does: the first
    /// line that yields usage wins.
    fn first_usage(transcript: &str) -> Option<StreamJsonUsage> {
        transcript.lines().find_map(extract_usage_from_stream_json)
    }

    #[test]
    fn recorded_session_yields_all_four_counts_and_reported_cost() {
        let usage = first_usage(RECORDED_SESSION).expect("the result event carries usage");
        assert_eq!(
            usage,
            StreamJsonUsage {
                input: 11,
                output: 397,
                cache_creation: 6402,
                cache_read: 31002,
                total_cost_usd: Some(0.03689355),
            }
        );
    }

    #[test]
    fn only_the_result_event_is_read() {
        // Assistant lines carry per-message `usage` too; reading one of those
        // would record a single turn as the whole session.
        for line in RECORDED_SESSION
            .lines()
            .filter(|l| !l.contains(r#""type":"result""#))
        {
            assert_eq!(extract_usage_from_stream_json(line), None, "line: {line}");
        }
    }

    #[test]
    fn missing_cache_counters_read_as_zero_and_missing_cost_as_none() {
        let line = r#"{"type":"result","subtype":"success","usage":{"input_tokens":120,"output_tokens":30}}"#;
        assert_eq!(
            extract_usage_from_stream_json(line),
            Some(StreamJsonUsage {
                input: 120,
                output: 30,
                cache_creation: 0,
                cache_read: 0,
                total_cost_usd: None,
            })
        );
    }

    #[test]
    fn nested_object_result_usage_and_cost_are_read() {
        let line = r#"{"type":"result","result":{"usage":{"input_tokens":5,"output_tokens":6,"cache_read_input_tokens":7},"total_cost_usd":0.0002}}"#;
        assert_eq!(
            extract_usage_from_stream_json(line),
            Some(StreamJsonUsage {
                input: 5,
                output: 6,
                cache_creation: 0,
                cache_read: 7,
                total_cost_usd: Some(0.0002),
            })
        );
    }

    #[test]
    fn a_negative_reported_cost_is_not_a_cost() {
        let line = r#"{"type":"result","total_cost_usd":-1.0,"usage":{"input_tokens":1,"output_tokens":1}}"#;
        assert_eq!(
            extract_usage_from_stream_json(line).and_then(|u| u.total_cost_usd),
            None
        );
    }

    #[test]
    fn a_result_without_token_counts_yields_nothing() {
        let line =
            r#"{"type":"result","total_cost_usd":0.5,"usage":{"cache_read_input_tokens":9}}"#;
        assert_eq!(extract_usage_from_stream_json(line), None);
    }
}

#[cfg(test)]
mod telemetry_tests {
    use super::push_tool_used;

    #[test]
    fn push_tool_used_dedups_preserving_order() {
        let mut acc: Vec<String> = Vec::new();
        push_tool_used(&mut acc, "A");
        push_tool_used(&mut acc, "B");
        push_tool_used(&mut acc, "A");
        assert_eq!(acc, vec!["A".to_string(), "B".to_string()]);
    }

    #[test]
    fn push_tool_used_keeps_first_occurrence_order() {
        let mut acc: Vec<String> = Vec::new();
        for t in ["Bash", "Edit", "Bash", "Read", "Edit"] {
            push_tool_used(&mut acc, t);
        }
        assert_eq!(
            acc,
            vec!["Bash".to_string(), "Edit".to_string(), "Read".to_string()]
        );
    }
}

#[cfg(test)]
mod spawn_env_tests {
    use super::build_inline_child_command;

    // =======================================================================
    // Inline runner spawn seam — production call-site coverage for the
    // credential scrub (plan
    // 2026-08-07-runner-context-visibility-and-session-env-secret-hygiene).
    //
    // `build_inline_child_command` IS the command `run_claude_session_inline`
    // spawns — deleting the `scrub_credential_env_std` call from it reddens
    // this test.
    // =======================================================================

    #[test]
    fn inline_child_command_scrubs_credential_values() {
        let args = vec!["/c".to_string(), "claude".to_string()];
        let cmd = build_inline_child_command("cmd.exe", &args, ".", None);

        crate::terminal::assert_credentials_scrubbed_std(&cmd, "build_inline_child_command");

        let envs: Vec<(String, Option<String>)> = cmd
            .get_envs()
            .map(|(k, v)| {
                (
                    k.to_string_lossy().to_string(),
                    v.map(|v| v.to_string_lossy().to_string()),
                )
            })
            .collect();
        for marker in ["CLAUDECODE", "CLAUDE_CODE_CHILD_SESSION"] {
            assert!(
                envs.iter().any(|(k, v)| k == marker && v.is_none()),
                "{marker} must still be stripped"
            );
        }
    }

    /// The non-interactive git credential posture, asserted from the ONE shared
    /// list so this seam cannot drift from the other seven. Removing the
    /// `apply_non_interactive_git_env_*` call from the production function
    /// reddens this test.
    #[test]
    fn inline_child_command_applies_non_interactive_git_posture() {
        let args = vec!["/c".to_string(), "claude".to_string()];
        let cmd = build_inline_child_command("cmd.exe", &args, ".", None);
        crate::credential_helper::assert_non_interactive_git_posture_std(
            &cmd,
            "build_inline_child_command",
        );
        crate::terminal::assert_python_utf8_default_std(&cmd, "build_inline_child_command");
    }

    /// The value the command sets for `name`: `None` when it does not touch
    /// it, `Some(None)` when it removes it.
    fn env_value(cmd: &std::process::Command, name: &str) -> Option<Option<String>> {
        cmd.get_envs()
            .find(|(k, _)| *k == name)
            .map(|(_, v)| v.map(|v| v.to_string_lossy().to_string()))
    }

    /// **The inline child runs under the account it was given.** It used to
    /// set no `CLAUDE_CONFIG_DIR` at all, so it ran under the runner's ambient
    /// account whatever any mode picked. With no dir it sets none (the
    /// ambient default, unchanged).
    #[test]
    fn inline_child_command_pins_the_given_config_dir() {
        let _amb = crate::test_env::isolated_ambient();
        let cmd =
            build_inline_child_command("cmd.exe", &[], ".", Some("/qontinui-test/inline/acct"));
        assert_eq!(
            env_value(&cmd, "CLAUDE_CONFIG_DIR"),
            Some(Some("/qontinui-test/inline/acct".to_string()))
        );

        let cmd = build_inline_child_command("cmd.exe", &[], ".", None);
        assert_eq!(env_value(&cmd, "CLAUDE_CONFIG_DIR"), None);
    }

    /// A declared model gateway still wins over the account pin: the pin is
    /// set BEFORE the scrub, and the gateway's child-env plan (applied inside
    /// the scrub) re-pins `CLAUDE_CONFIG_DIR` to the gateway dir. Here the
    /// gateway is unresolved (a recorded marker with no declaration), which
    /// pins it to the unroutable dir — any gateway arm overrides the pin.
    #[test]
    fn a_declared_gateway_wins_over_the_inline_account_pin() {
        let _amb = crate::test_env::isolated_ambient();
        let g = crate::model_gateway::ModelGatewaySettings {
            base_url: Some("https://inline-pin-gw.example.com".to_string()),
            api_key_helper: Some("echo inline-pin-key".to_string()),
            ..Default::default()
        }
        .resolve()
        .unwrap()
        .unwrap();
        crate::model_gateway::write_marker_at(&crate::model_gateway::gateway_dir().unwrap(), &g)
            .unwrap();
        let plan = crate::model_gateway::live_child_env_plan();
        let gateway_dir = plan
            .set
            .iter()
            .find(|(k, _)| k == "CLAUDE_CONFIG_DIR")
            .map(|(_, v)| v.clone())
            .expect("a gateway child-env plan always pins CLAUDE_CONFIG_DIR");
        assert_ne!(gateway_dir, "/qontinui-test/inline/acct");

        let cmd =
            build_inline_child_command("cmd.exe", &[], ".", Some("/qontinui-test/inline/acct"));
        assert_eq!(
            env_value(&cmd, "CLAUDE_CONFIG_DIR"),
            Some(Some(gateway_dir))
        );
    }
}

#[cfg(test)]
mod cli_session_pin_tests {
    //! Plan `2026-11-21-a-live-claude-session-loses-its-sessions-pid-json-record`
    //! Phase 2: every runner-spawned stream-json `claude` carries exactly one
    //! session id in argv. The argv is rendered through the real launch seam
    //! and asserted as literal tokens.
    use super::{cli_session_pin, stream_json_launch_spec, CliPin, CliSessionContext};
    use crate::session::launch_spec::{render_argv, LaunchConfig};

    /// The argv a stream-json spawn renders for `ctx`, through the same two
    /// functions both seams call: `cli_session_pin` and
    /// `stream_json_launch_spec`.
    fn argv_for(ctx: Option<&CliSessionContext>) -> Vec<String> {
        let spec = stream_json_launch_spec(
            cli_session_pin(ctx),
            None,
            vec![
                "--output-format".to_string(),
                "stream-json".to_string(),
                "--input-format".to_string(),
                "stream-json".to_string(),
                "--verbose".to_string(),
            ],
        );
        render_argv(&spec, &LaunchConfig::default(), "claude")
    }

    fn count(argv: &[String], flag: &str) -> usize {
        argv.iter().filter(|a| a.as_str() == flag).count()
    }

    fn value_after<'a>(argv: &'a [String], flag: &str) -> Option<&'a str> {
        let i = argv.iter().position(|a| a == flag)?;
        argv.get(i + 1).map(String::as_str)
    }

    /// The measured nilan escape: a spawn with no CLI context used to render
    /// neither flag. Now it carries exactly one `--session-id <uuid>`.
    #[test]
    fn a_spawn_without_context_carries_exactly_one_minted_session_id() {
        let argv = argv_for(None);
        assert_eq!(count(&argv, "--session-id"), 1, "argv: {argv:?}");
        assert_eq!(count(&argv, "--resume"), 0, "argv: {argv:?}");
        let id = value_after(&argv, "--session-id").expect("a value follows --session-id");
        assert!(
            uuid::Uuid::parse_str(id).is_ok(),
            "the minted id must be a uuid, got {id:?}"
        );
        // Two spawns never share a minted id.
        let other = argv_for(None);
        assert_ne!(value_after(&other, "--session-id"), Some(id));
    }

    #[test]
    fn a_new_session_context_rides_session_id_verbatim() {
        let ctx = CliSessionContext {
            cli_session_id: "0d476e97-7de4-429b-ad6b-e94b06a79511".to_string(),
            is_resume: false,
        };
        let argv = argv_for(Some(&ctx));
        assert_eq!(count(&argv, "--session-id"), 1, "argv: {argv:?}");
        assert_eq!(count(&argv, "--resume"), 0, "argv: {argv:?}");
        assert_eq!(
            value_after(&argv, "--session-id"),
            Some("0d476e97-7de4-429b-ad6b-e94b06a79511")
        );
    }

    #[test]
    fn a_resume_context_rides_resume_and_mints_nothing() {
        let ctx = CliSessionContext {
            cli_session_id: "52e88829-c137-421d-893a-b45feac50a00".to_string(),
            is_resume: true,
        };
        let argv = argv_for(Some(&ctx));
        assert_eq!(count(&argv, "--resume"), 1, "argv: {argv:?}");
        assert_eq!(count(&argv, "--session-id"), 0, "argv: {argv:?}");
        assert_eq!(
            value_after(&argv, "--resume"),
            Some("52e88829-c137-421d-893a-b45feac50a00")
        );
    }

    /// The spec builder carries the pin's one flag and nothing else: `New`
    /// rides `--session-id`, `Resume` rides `--resume`, never both, never
    /// neither.
    #[test]
    fn stream_json_launch_spec_carries_exactly_the_pins_flag() {
        let new = stream_json_launch_spec(
            CliPin::New("7b97f1e8-35c0-4bec-992d-63e5a3dc55d7".to_string()),
            Some("sonnet"),
            Vec::new(),
        );
        assert_eq!(
            new.session_id.as_deref(),
            Some("7b97f1e8-35c0-4bec-992d-63e5a3dc55d7")
        );
        assert_eq!(new.resume_id, None);
        assert_eq!(new.model.as_deref(), Some("sonnet"));

        let resumed = stream_json_launch_spec(
            CliPin::Resume("52e88829-c137-421d-893a-b45feac50a00".to_string()),
            None,
            Vec::new(),
        );
        assert_eq!(resumed.session_id, None);
        assert_eq!(
            resumed.resume_id.as_deref(),
            Some("52e88829-c137-421d-893a-b45feac50a00")
        );
    }

    /// Both stream-json spawn seams take their pin from `cli_session_pin` AND
    /// hand that same pin to `stream_json_launch_spec`, building no
    /// `LaunchSpec` of their own. A seam that computes the pin and then builds
    /// its own spec — `session_id: None, resume_id: None` — escapes again even
    /// though it still calls `cli_session_pin`; this reds that seam.
    #[test]
    fn both_stream_json_spawn_seams_take_their_pins_from_the_shared_helper() {
        // Each seam's body: from its `fn` line to the next item at the same
        // indent (whichever kind of `fn` comes first).
        fn body_of<'a>(src: &'a str, start: &str, indent: &str) -> &'a str {
            let from = src
                .find(start)
                .unwrap_or_else(|| panic!("seam {start:?} not found"));
            let body = src.get(from..).expect("`find` returns a char boundary");
            let rest = body
                .get(1..)
                .expect("each seam starts with a one-byte ASCII char");
            let end = ["pub fn ", "pub(crate) fn ", "fn "]
                .iter()
                .filter_map(|kind| rest.find(&format!("\n{indent}{kind}")))
                .min()
                .unwrap_or_else(|| panic!("seam {start:?} has no end"));
            body.get(..end + 1).expect("a newline is a char boundary")
        }
        for (name, body) in [
            (
                "claude_session/session.rs ClaudeSession::spawn_body",
                body_of(include_str!("session.rs"), "    fn spawn_body(", "    "),
            ),
            (
                "claude_session/runner.rs run_claude_session_inline",
                body_of(
                    include_str!("runner.rs"),
                    "\nfn run_claude_session_inline(",
                    "",
                ),
            ),
        ] {
            assert!(
                body.contains(&["cli_session_pin", "(cli_session_ctx)"].concat()),
                "{name} must derive its CLI pin through cli_session_pin"
            );
            assert!(
                body.contains(&["stream_json_launch_spec", "(cli_pin, "].concat()),
                "{name} must build its spec from that pin through stream_json_launch_spec"
            );
            assert!(
                !body.contains(&["LaunchSpec", " {"].concat()),
                "{name} must not build a LaunchSpec of its own"
            );
        }
    }
}

#[cfg(test)]
mod inline_account_tests {
    use super::resolve_inline_config_dir_with;
    use crate::ai_provider::config::test_support::dir_with_live_credentials;
    use crate::ai_provider::config::ResolvedConfigDirRestore;
    use crate::ai_provider::{set_resolved_config_dir, AccountChoice};
    use crate::execution_context::AiSessionContext;
    use crate::settings::{AccountSelectionMode, ClaudeCliSettings};

    /// The re-pick for a choice that is not cooled: never called.
    fn no_pick() -> Option<String> {
        panic!("a live (or absent) choice must not take a re-pick")
    }

    /// Hermetic guards for every test here: an isolated ambient FIRST (so a
    /// host gateway marker or roster cannot change the resolver's arm), then
    /// the fleet pin. Locals drop in reverse order — the pin first, as
    /// `EnvLockGuard` requires.
    fn hermetic(
        mode: AccountSelectionMode,
    ) -> (
        crate::mcp::fleet_policy_poller::AccountSelectionPin,
        qontinui_runner_lib::ambient::test_support::IsolatedAmbient,
    ) {
        let ambient = crate::test_env::isolated_ambient();
        let pin = crate::mcp::fleet_policy_poller::pin_account_selection_for_test(Some(mode));
        (pin, ambient)
    }

    fn auto_mode_cli() -> ClaudeCliSettings {
        ClaudeCliSettings {
            account_selection_mode: AccountSelectionMode::WeightedRandom,
            account_selection_pinned: false,
            config_dir: None,
            ..Default::default()
        }
    }

    /// **The inline runner resolves the workflow's own pick, not the global.**
    /// A sibling's draw rewrote `RESOLVED_CONFIG_DIR` after the workflow
    /// picked; the session ctx still carries the workflow's pick and that is
    /// what the child, the launch template and the trust pre-accept get. With
    /// no choice the global is not read at all.
    #[test]
    fn the_inline_runner_resolves_the_session_ctx_pick_not_the_global() {
        let _guards = hermetic(AccountSelectionMode::WeightedRandom);
        let (_mine_guard, mine) = dir_with_live_credentials();
        let (_sibling_guard, sibling) = dir_with_live_credentials();
        let _restore = ResolvedConfigDirRestore::capture();
        set_resolved_config_dir(Some(sibling));

        let mut ctx = AiSessionContext::agentic("task-inline", "Inline", 1);
        ctx.account = Some(AccountChoice::Picked(mine.clone()));
        assert_eq!(
            resolve_inline_config_dir_with(&auto_mode_cli(), Some(&ctx), no_pick, || true),
            Ok(Some(mine))
        );

        ctx.account = None;
        assert_eq!(
            resolve_inline_config_dir_with(&auto_mode_cli(), Some(&ctx), no_pick, || true),
            Ok(None)
        );
        assert_eq!(
            resolve_inline_config_dir_with(&auto_mode_cli(), None, no_pick, || true),
            Ok(None)
        );
    }

    /// **A pick whose credentials died does not silently become the ambient
    /// account.** It falls to the ambient default only when that default has
    /// live credentials (the `spawn_claude_child` check); with none the inline
    /// spawn refuses with an actionable reason instead of starting a child
    /// that 401s.
    #[test]
    fn a_dead_pick_falls_to_the_ambient_account_only_when_it_is_live() {
        let _guards = hermetic(AccountSelectionMode::WeightedRandom);
        let dead = tempfile::tempdir().unwrap();
        let mut ctx = AiSessionContext::agentic("task-inline-dead", "Inline", 1);
        ctx.account = Some(AccountChoice::Picked(
            dead.path().to_string_lossy().to_string(),
        ));

        assert_eq!(
            resolve_inline_config_dir_with(&auto_mode_cli(), Some(&ctx), no_pick, || true),
            Ok(None)
        );
        let err = resolve_inline_config_dir_with(&auto_mode_cli(), Some(&ctx), no_pick, || false)
            .expect_err("no live account anywhere must refuse the spawn");
        assert!(
            err.contains("no authenticated Claude account")
                && err.contains("rejected_no_credentials"),
            "the refusal names why: {err}"
        );
        // ...and is final: the retry wrapper gives up on it at once, even one
        // whose configured patterns WOULD retry this text — the marker, not a
        // pattern miss, is what stops it.
        let mut config = crate::orchestrator::RetryConfig::default();
        config
            .retryable_errors
            .push("no authenticated claude account".to_string());
        let service = crate::orchestrator::RetryService::new(config);
        assert!(
            service.is_retryable_error(&err),
            "the patterns alone would retry the refusal: {err}"
        );
        assert!(
            matches!(
                service.should_retry(&err, &crate::orchestrator::RetryState::new()),
                crate::orchestrator::RetryDecision::GiveUp { .. }
            ),
            "the no-account refusal must be non-retryable: {err}"
        );
    }

    /// **A workflow pick that rotation has since cooled is re-drawn for the
    /// inline spawn**, and the re-pick is what the child gets; a cooled
    /// PIN is the caller's decision and is kept.
    #[test]
    fn a_cooled_workflow_pick_is_re_picked_but_a_cooled_pin_is_kept() {
        let _guards = hermetic(AccountSelectionMode::WeightedRandom);
        let (_cooled_guard, cooled) = dir_with_live_credentials();
        let (_fresh_guard, fresh) = dir_with_live_credentials();
        crate::ai_provider::config::mark_account_rate_limited(&cooled);

        let mut ctx = AiSessionContext::agentic("task-inline-cooled", "Inline", 1);
        ctx.account = Some(AccountChoice::Picked(cooled.clone()));
        let fresh_pick = fresh.clone();
        assert_eq!(
            resolve_inline_config_dir_with(
                &auto_mode_cli(),
                Some(&ctx),
                move || Some(fresh_pick),
                || true
            ),
            Ok(Some(fresh))
        );

        ctx.account = Some(AccountChoice::Pinned(cooled.clone()));
        assert_eq!(
            resolve_inline_config_dir_with(&auto_mode_cli(), Some(&ctx), no_pick, || true),
            Ok(Some(cooled.clone()))
        );
        crate::ai_provider::config::test_support::clear_cooldown(&cooled);
    }
}
