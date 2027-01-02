//! Fix agent: spawns Claude CLI to implement reflection fixes.
//!
//! Ported from the supervisor's pipeline mode fix agent.

use std::process::Stdio;
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::sync::watch;
use tracing::{error, info, warn};

/// Fix types that indicate the workflow itself needs structural changes (rebuild).
const REBUILD_FIX_TYPES: &[&str] = &[
    "workflow_step_rewrite",
    "instruction_clarification",
    "context_addition",
];

/// Check if any fixes require a workflow rebuild.
pub fn should_rebuild(fixes: &[serde_json::Value]) -> bool {
    for fix in fixes {
        let fix_type = fix
            .get("fix_type")
            .or_else(|| fix.get("type"))
            .and_then(|v| v.as_str())
            .unwrap_or("");
        if REBUILD_FIX_TYPES.iter().any(|&rt| fix_type.contains(rt)) {
            return true;
        }
    }
    false
}

/// Build the fix agent's `claude --print` command, fully env-prepared.
///
/// The credential scrub is the LAST env mutation: nothing between here and
/// [`run_fix_agent`]'s `cmd.spawn()` touches the env (only the Windows
/// creation-flag, which is not env). See
/// `crate::terminal::CREDENTIAL_VALUE_ENV_VARS` — this agent runs
/// `bypassPermissions`, and its stdout/stderr are streamed into the runner's
/// logs, so an `env` dump here is doubly persisted.
///
/// Returned by value so the constructed environment is unit-testable without
/// spawning `claude`. `session_id` is the one id the process runs under; the
/// caller mints it at the spawn site ([`run_fix_agent`]), so a caller that only
/// probes the command (the config report's env-seam probe) mints and logs
/// nothing.
pub(crate) fn build_fix_agent_command(
    prompt_file: &str,
    model: &str,
    session_id: &str,
) -> tokio::process::Command {
    // The operator's session posture (review M2): bypass by default, `dontAsk`
    // plus the allow-list when selected.
    let permission = crate::settings::get_claude_session_permission()
        .apply(crate::session::launch_spec::PermissionMode::BypassPermissions);
    build_fix_agent_command_with(prompt_file, model, &permission, session_id)
}

/// [`build_fix_agent_command`] with an explicit permission mode and session id
/// (pure over its inputs, so the argv is testable without settings or a mint).
pub(crate) fn build_fix_agent_command_with(
    prompt_file: &str,
    model: &str,
    permission: &crate::session::launch_spec::PermissionMode,
    session_id: &str,
) -> tokio::process::Command {
    let mut cmd = tokio::process::Command::new("claude");
    cmd.args(["--print", prompt_file]);
    cmd.args(permission.render());
    cmd.args(["--output-format", "text", "--model", model]);
    cmd.args(["--session-id", session_id]);
    cmd.env_remove("CLAUDECODE")
        // Same rule, sibling marker — see `session::transport::claude_cli` docs.
        .env_remove(qontinui_runner_lib::claude_env::CLAUDE_CHILD_SESSION_ENV)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    #[cfg(windows)]
    cmd.creation_flags(0x0800_0000); // CREATE_NO_WINDOW

    // Full non-interactive git credential posture — this seam spawns a
    // `claude` that can run `git push`, so without it a credential prompt
    // is an infinite silent hang. One shared list, eight seams; see
    // `credential_helper::non_interactive_git_env`.
    crate::credential_helper::apply_non_interactive_git_env_tokio(&mut cmd);
    crate::terminal::apply_python_utf8_default_tokio(&mut cmd);
    crate::terminal::scrub_credential_env_tokio(&mut cmd);

    cmd
}

/// Build a prompt for Claude CLI to implement fixes.
pub fn build_fix_prompt(fixes: &[serde_json::Value], additional_context: Option<&str>) -> String {
    let mut prompt = String::from("# Implement Reflection Fixes\n\n");
    prompt.push_str("The following issues were found during workflow reflection. Fix them.\n\n");

    for (i, fix) in fixes.iter().enumerate() {
        let fix_type = fix
            .get("fix_type")
            .or_else(|| fix.get("type"))
            .and_then(|v| v.as_str())
            .unwrap_or("unknown");
        let description = fix
            .get("description")
            .or_else(|| fix.get("message"))
            .and_then(|v| v.as_str())
            .unwrap_or("No description");
        let file = fix
            .get("file")
            .or_else(|| fix.get("file_path"))
            .and_then(|v| v.as_str());

        prompt.push_str(&format!("## Fix {} — {}\n\n", i + 1, fix_type));
        prompt.push_str(&format!("{}\n", description));
        if let Some(f) = file {
            prompt.push_str(&format!("\n**File:** `{}`\n", f));
        }
        prompt.push('\n');
    }

    prompt.push_str("## Instructions\n\n");
    prompt.push_str("1. Read the relevant files mentioned above\n");
    prompt.push_str("2. Make minimal, targeted fixes for each issue\n");
    prompt.push_str("3. Do NOT refactor or change unrelated code\n");
    prompt.push_str("4. Do NOT add new features\n");

    if let Some(ctx) = additional_context {
        prompt.push_str(&format!("\n## Additional Context\n\n{}\n", ctx));
    }

    prompt
}

/// Spawn Claude CLI to implement fixes. Returns Ok(true) on success.
pub async fn run_fix_agent(
    prompt: &str,
    model: &str,
    timeout_secs: u64,
    stop_rx: &watch::Receiver<bool>,
) -> Result<bool, String> {
    // Agent-registry spawn authorization (plan
    // `2026-07-28-migrate-claude-md-into-qontinui.md` Phase 4c, served clause
    // `agent-spawn-authorization`). This launches the `claude` CLI on the
    // user's own AI account from an autonomous loop. It is `--print` — a
    // one-shot that dies with the step that asked for it — so it is an
    // `in_session_subagent` (implied-by-task, bounded), not a standing spawn.
    // Checked before the prompt file is written so a refusal leaves no
    // artifacts behind.
    let authz = crate::agent_authorization::authorize_spawn(
        Some("orchestration-fix-agent"),
        crate::agent_authorization::SpawnPath::InSessionSubagent,
        // The fix step of an orchestration loop that is already running; the
        // loop's own new work (its fan-out) is what the device drain defers.
        crate::agent_authorization::DrainAdmission::Exempt {
            why: "orchestration-loop fix step of a loop that is already running",
        },
    )
    .await;
    if let Some(refusal) = authz.refusal() {
        return Err(refusal);
    }

    // Write prompt to temp file
    let prompt_file = std::env::temp_dir().join("qontinui-orchestration-fix-prompt.md");
    tokio::fs::write(&prompt_file, prompt)
        .await
        .map_err(|e| format!("Failed to write prompt file: {}", e))?;

    info!(
        "Fix agent: spawning Claude CLI (model={}, timeout={}s)",
        model, timeout_secs
    );

    // The one id this process runs under, in argv where the session census
    // reads it — the CLI would otherwise pick its own and leave argv id-less
    // (plan `2026-11-21-a-live-claude-session-loses-its-sessions-pid-json-record`,
    // Phase 2; `claude_session::runner::CliPin` documents the mint). Minted
    // here, at the spawn, so only a fix agent that actually starts gets one.
    let session_id = crate::claude_session::runner::mint_cli_session_id();
    info!(session_id = %session_id, "fix agent: claude --print pinned to session id");
    let mut cmd = build_fix_agent_command(&prompt_file.display().to_string(), model, &session_id);

    // Retries a transient launch failure (the CLI mid-reinstall by its own
    // auto-updater) before reporting it.
    let launch = crate::headless_scope::Launch {
        stdin: crate::headless_scope::Stream::Inherit,
        ..crate::headless_scope::Launch::PIPED
    };
    let mut child = crate::claude_cli_spawn::spawn_tokio_with_retry(&mut cmd, None, launch)
        .await
        .map_err(|f| format!("Failed to spawn Claude CLI: {}", f.describe_error()))?;

    // Log stdout/stderr
    let stdout = child.stdout.take();
    let stderr = child.stderr.take();

    let log_handle = tokio::spawn(async move {
        if let Some(stdout) = stdout {
            let reader = BufReader::new(stdout);
            let mut lines = reader.lines();
            while let Ok(Some(line)) = lines.next_line().await {
                info!("Fix agent stdout: {}", line);
            }
        }
    });

    let stderr_handle = tokio::spawn(async move {
        if let Some(stderr) = stderr {
            let reader = BufReader::new(stderr);
            let mut lines = reader.lines();
            while let Ok(Some(line)) = lines.next_line().await {
                warn!("Fix agent stderr: {}", line);
            }
        }
    });

    // Wait with timeout, checking stop signal periodically
    let timeout = if timeout_secs == 0 {
        Duration::from_secs(3600) // 1 hour max if no timeout
    } else {
        Duration::from_secs(timeout_secs)
    };

    let result = tokio::select! {
        result = tokio::time::timeout(timeout, child.wait()) => {
            match result {
                Ok(Ok(status)) => {
                    let _ = log_handle.await;
                    let _ = stderr_handle.await;
                    if status.success() {
                        info!("Fix agent: completed successfully");
                        Ok(true)
                    } else {
                        warn!("Fix agent: Claude CLI exited with status: {}", status);
                        Ok(false)
                    }
                }
                Ok(Err(e)) => {
                    let _ = child.kill().await;
                    Err(format!("Claude CLI process error: {}", e))
                }
                Err(_) => {
                    let _ = child.kill().await;
                    error!("Fix agent: timed out after {}s", timeout_secs);
                    Ok(false)
                }
            }
        }
        _ = async {
            loop {
                tokio::time::sleep(Duration::from_secs(2)).await;
                if *stop_rx.borrow() {
                    return;
                }
            }
        } => {
            let _ = child.kill().await;
            info!("Fix agent: stopped by user");
            Ok(false)
        }
    };

    // Clean up prompt file
    let _ = tokio::fs::remove_file(&prompt_file).await;

    result
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The eighth Claude-spawning seam. It carries no credential-scrub test of
    /// its own, so this is the only per-seam assertion that this spawn path
    /// cannot reach a credential prompt. Removing the
    /// `apply_non_interactive_git_env_tokio` call from
    /// [`build_fix_agent_command`] reddens it.
    /// Review M2: the fix agent honours the allow-list posture. The whole
    /// argv, literally: the builder is pure over its inputs, the session id
    /// included.
    #[test]
    fn fix_agent_command_renders_the_session_permission_posture() {
        use crate::session::launch_spec::PermissionMode;
        let cmd = build_fix_agent_command_with(
            "/tmp/p.txt",
            "sonnet",
            &PermissionMode::AllowList {
                tools: vec!["Edit".to_string()],
            },
            "7b97f1e8-35c0-4bec-992d-63e5a3dc55d7",
        );
        let args: Vec<String> = cmd
            .as_std()
            .get_args()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        assert_eq!(
            args,
            [
                "--print",
                "/tmp/p.txt",
                "--permission-mode",
                "dontAsk",
                "--allowedTools",
                "Edit",
                "--output-format",
                "text",
                "--model",
                "sonnet",
                "--session-id",
                "7b97f1e8-35c0-4bec-992d-63e5a3dc55d7",
            ]
        );
    }

    /// Plan `2026-11-21-a-live-claude-session-loses-its-sessions-pid-json-record`
    /// Phase 2: the fix agent's one-shot `claude --print` carries exactly the
    /// one `--session-id <id>` it was given — the whole argv, literally.
    #[test]
    fn fix_agent_command_carries_exactly_one_session_id() {
        let cmd = build_fix_agent_command_with(
            "/tmp/p.txt",
            "sonnet",
            &crate::session::launch_spec::PermissionMode::BypassPermissions,
            "52e88829-c137-421d-893a-b45feac50a00",
        );
        let args: Vec<String> = cmd
            .as_std()
            .get_args()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        assert_eq!(
            args,
            [
                "--print",
                "/tmp/p.txt",
                "--permission-mode",
                "bypassPermissions",
                "--output-format",
                "text",
                "--model",
                "sonnet",
                "--session-id",
                "52e88829-c137-421d-893a-b45feac50a00",
            ]
        );
    }

    /// The production builder carries the id it is given — exactly one
    /// `--session-id` with that value — and the spawn site mints a fresh one
    /// per run (`mint_cli_session_id`, a v4 uuid).
    #[test]
    fn build_fix_agent_command_carries_the_session_id_it_is_given() {
        let id = crate::claude_session::runner::mint_cli_session_id();
        assert!(uuid::Uuid::parse_str(&id).is_ok(), "not a uuid: {id:?}");
        assert_ne!(id, crate::claude_session::runner::mint_cli_session_id());
        let cmd = build_fix_agent_command("/tmp/p.txt", "sonnet", &id);
        let args: Vec<String> = cmd
            .as_std()
            .get_args()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        assert_eq!(
            args.iter().filter(|a| a.as_str() == "--session-id").count(),
            1,
            "args: {args:?}"
        );
        let i = args.iter().position(|a| a == "--session-id").unwrap();
        assert_eq!(args[i + 1], id, "args: {args:?}");
    }

    /// The spawn site mints the id and hands it to the builder: a mutant that
    /// builds with a constant or skips the mint reddens this.
    #[test]
    fn run_fix_agent_mints_the_session_id_at_the_spawn() {
        let src = include_str!("fix_agent.rs");
        let start = src
            .find(concat!("pub async fn ", "run_fix_agent"))
            .expect("run_fix_agent");
        let body = src.get(start..).expect("`find` returns a char boundary");
        let mint = body
            .find(concat!(
                "let session_id = crate::claude_session::runner::",
                "mint_cli_session_id();"
            ))
            .expect("run_fix_agent mints the id");
        let build = body
            .find(concat!(
                "build_fix_agent_command(&prompt_file.display().to_string(), model, ",
                "&session_id)"
            ))
            .expect("run_fix_agent passes the minted id to the builder");
        assert!(mint < build);
    }

    #[test]
    fn fix_agent_command_applies_non_interactive_git_posture() {
        let cmd = build_fix_agent_command("/tmp/prompt.txt", "sonnet", "(test)");
        crate::credential_helper::assert_non_interactive_git_posture_tokio(
            &cmd,
            "build_fix_agent_command",
        );
        crate::terminal::assert_python_utf8_default_tokio(&cmd, "build_fix_agent_command");
    }
}
