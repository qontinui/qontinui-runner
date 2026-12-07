#![allow(dead_code)]

use super::config::get_effective_config_dir;
use super::process::spawn_and_wait_with_doctor;
use super::types::AiResponse;
use crate::doctor::DoctorHandle;
use crate::settings::{self, CliExecutionMode};
use crate::str_utils::truncate_str;
use tracing::{debug, error, info, warn};

/// Run a prompt via Claude CLI.
///
/// The process runs until completion — health monitoring is handled by the Doctor service.
pub(super) fn run_claude_cli(
    prompt: &str,
    settings: &settings::ClaudeCliSettings,
    model_override: Option<&str>,
    doctor_handle: Option<&DoctorHandle>,
) -> AiResponse {
    let system = std::env::consts::OS;

    // Determine effective execution mode
    let effective_mode = match settings.execution_mode {
        CliExecutionMode::Auto => {
            if system == "windows" {
                CliExecutionMode::WindowsNative
            } else {
                CliExecutionMode::Native
            }
        }
        mode => mode,
    };

    let claude_program = settings.custom_path.as_deref().unwrap_or("claude");
    let (effective_dir, _config_dir_source) = get_effective_config_dir(settings);
    let config_dir = effective_dir.as_deref();

    // Silently refresh OAuth credentials if expired before spawning the subprocess.
    super::oauth_refresh::try_ensure_valid_credentials(config_dir);

    info!(
        "Running Claude CLI (mode: {:?}, program: {}, config_dir: {:?}, model_override: {:?}, prompt_len: {})",
        effective_mode, claude_program, config_dir, model_override, prompt.len()
    );

    // On Windows, always use stdin piping (file-based approach) because
    // cmd.exe /c interprets special characters (", %, ^, &, |, >, <) in
    // command-line arguments, which corrupts JSON content in prompts.
    // On other platforms, only use stdin for long prompts.
    let use_stdin =
        matches!(effective_mode, CliExecutionMode::WindowsNative) || prompt.len() > 8000;

    if use_stdin {
        // Use file-based approach for long prompts (avoids Windows cmd length limits)
        run_claude_cli_with_file(
            prompt,
            claude_program,
            effective_mode,
            config_dir,
            model_override,
            doctor_handle,
        )
    } else {
        // Use command-line argument for short prompts
        run_claude_cli_with_arg(
            prompt,
            claude_program,
            effective_mode,
            config_dir,
            model_override,
            doctor_handle,
        )
    }
}

/// Run Claude CLI with prompt in a temp file (for long prompts).
///
/// Writes the prompt to a temp file and uses PowerShell to read it and pipe to Claude.
/// This avoids Windows command line length limitations.
/// The process runs until completion — health monitoring is handled by the Doctor service.
fn run_claude_cli_with_file(
    prompt: &str,
    claude_program: &str,
    effective_mode: CliExecutionMode,
    config_dir: Option<&str>,
    model_override: Option<&str>,
    doctor_handle: Option<&DoctorHandle>,
) -> AiResponse {
    // Write prompt to a temp file
    let temp_dir = std::env::temp_dir();
    let prompt_file = temp_dir.join(format!("ai-prompt-{}.txt", uuid::Uuid::new_v4()));

    if let Err(e) = std::fs::write(&prompt_file, prompt) {
        return AiResponse::error(format!("Failed to write prompt to temp file: {}", e));
    }

    // Build a PowerShell command that reads the file and pipes to Claude
    let prompt_path = prompt_file.to_string_lossy();

    // The flags after the program: `--print`, the minted session id (so the
    // spawned process carries an id in argv for the fleet's census), and the
    // model override when there is one.
    let session_id = crate::claude_session::runner::one_shot_session_id_args();
    let print_flags = print_flags(&session_id, model_override);
    let script = file_mode_script(
        effective_mode,
        config_dir,
        &prompt_path,
        claude_program,
        &print_flags,
    );

    let output_result = match effective_mode {
        CliExecutionMode::WindowsNative | CliExecutionMode::Auto => {
            // Use PowerShell to read file and pipe to Claude
            // This properly handles the stdin piping that cmd.exe struggles with
            spawn_and_wait_with_doctor(
                crate::process_helpers::no_window("powershell.exe").args([
                    "-NoProfile",
                    "-ExecutionPolicy",
                    "Bypass",
                    "-Command",
                    &script,
                ]),
                "Claude CLI response (file)",
                doctor_handle,
            )
        }
        CliExecutionMode::Wsl => spawn_and_wait_with_doctor(
            crate::process_helpers::no_window("wsl").args(["bash", "-c", &script]),
            "Claude CLI response (WSL file)",
            doctor_handle,
        ),
        CliExecutionMode::Native => spawn_and_wait_with_doctor(
            crate::process_helpers::no_window("sh").args(["-c", &script]),
            "Claude CLI response (native file)",
            doctor_handle,
        ),
    };

    // Clean up temp file
    let _ = std::fs::remove_file(&prompt_file);

    match output_result {
        Ok(output) => process_cli_output(output),
        Err(e) => {
            let error_msg = format!(
                "Failed to execute Claude CLI: {}. Is Claude Code installed and in PATH?",
                e
            );
            error!("{}", error_msg);
            AiResponse::error(error_msg)
        }
    }
}

/// The flags after the program for a file-piped one-shot: `--print`, the minted
/// session-id pair, then the model override when there is one.
fn print_flags(session_id: &[String; 2], model_override: Option<&str>) -> String {
    let model_flag = model_override
        .map(|m| format!(" --model {}", m))
        .unwrap_or_default();
    format!("--print {} {}{}", session_id[0], session_id[1], model_flag)
}

/// The shell script the file-piping one-shot hands its interpreter, per
/// execution mode. `print_flags` is everything after the program name
/// (`--print --session-id <id>[ --model <m>]`), so the three arms cannot drift
/// on which flags a one-shot carries. Pure, so every arm is testable on any OS.
fn file_mode_script(
    mode: CliExecutionMode,
    config_dir: Option<&str>,
    prompt_path: &str,
    claude_program: &str,
    print_flags: &str,
) -> String {
    match mode {
        CliExecutionMode::WindowsNative | CliExecutionMode::Auto => {
            // PowerShell reads the file and pipes it to Claude. If config_dir
            // is set, the env var is set in PowerShell first.
            if let Some(dir) = config_dir {
                let escaped_dir = dir.replace('\'', "''");
                format!(
                    "$env:CLAUDE_CONFIG_DIR = '{}'; Get-Content -Path '{}' -Raw -Encoding UTF8 | {} {}",
                    escaped_dir, prompt_path, claude_program, print_flags
                )
            } else {
                format!(
                    "Get-Content -Path '{}' -Raw -Encoding UTF8 | {} {}",
                    prompt_path, claude_program, print_flags
                )
            }
        }
        CliExecutionMode::Wsl => {
            // `cat` the file; the Windows path is converted to its WSL spelling.
            let wsl_path = prompt_path.replace('\\', "/").replace("C:", "/mnt/c");
            if let Some(dir) = config_dir {
                let escaped_dir = dir.replace('\'', "'\\''");
                format!(
                    "export CLAUDE_CONFIG_DIR='{}'; cat '{}' | {} {}",
                    escaped_dir, wsl_path, claude_program, print_flags
                )
            } else {
                format!("cat '{}' | {} {}", wsl_path, claude_program, print_flags)
            }
        }
        CliExecutionMode::Native => {
            if let Some(dir) = config_dir {
                let escaped_dir = dir.replace('\'', "'\\''");
                format!(
                    "export CLAUDE_CONFIG_DIR='{}'; cat '{}' | {} {}",
                    escaped_dir, prompt_path, claude_program, print_flags
                )
            } else {
                format!("cat '{}' | {} {}", prompt_path, claude_program, print_flags)
            }
        }
    }
}

/// The argv of the short-prompt one-shot, after the program the `Command` is
/// built from: `cmd.exe` on Windows (`/c <claude> ...`), `wsl` under WSL
/// (`<claude> ...`), `<claude>` itself natively (`--print ...`). The session
/// id pair goes right after `--print`, BEFORE `-p`: the prompt must follow `-p`
/// directly, so nothing is ever placed between them. Pure, so every arm is
/// testable on any OS.
fn arg_mode_argv(
    mode: CliExecutionMode,
    claude_program: &str,
    prompt: &str,
    model_override: Option<&str>,
    session_id_args: &[String],
) -> Vec<String> {
    let mut args: Vec<String> = match mode {
        CliExecutionMode::WindowsNative | CliExecutionMode::Auto => {
            vec!["/c".to_string(), claude_program.to_string()]
        }
        CliExecutionMode::Wsl => vec![claude_program.to_string()],
        CliExecutionMode::Native => Vec::new(),
    };
    args.push("--print".to_string());
    args.extend(session_id_args.iter().cloned());
    args.push("-p".to_string());
    args.push(prompt.to_string());
    if let Some(model) = model_override {
        args.push("--model".to_string());
        args.push(model.to_string());
    }
    args
}

/// Run Claude CLI with prompt as command-line argument (for short prompts).
///
/// The process runs until completion — health monitoring is handled by the Doctor service.
fn run_claude_cli_with_arg(
    prompt: &str,
    claude_program: &str,
    effective_mode: CliExecutionMode,
    config_dir: Option<&str>,
    model_override: Option<&str>,
    doctor_handle: Option<&DoctorHandle>,
) -> AiResponse {
    let session_id = crate::claude_session::runner::one_shot_session_id_args();
    let args = arg_mode_argv(
        effective_mode,
        claude_program,
        prompt,
        model_override,
        &session_id,
    );
    let output_result = match effective_mode {
        CliExecutionMode::WindowsNative | CliExecutionMode::Auto => {
            let mut cmd = crate::process_helpers::cmd_no_window();
            cmd.args(&args);
            if let Some(dir) = config_dir {
                cmd.env("CLAUDE_CONFIG_DIR", dir);
            }
            spawn_and_wait_with_doctor(&mut cmd, "Claude CLI response (arg)", doctor_handle)
        }
        CliExecutionMode::Wsl => {
            let mut cmd = crate::process_helpers::no_window("wsl");
            cmd.args(&args);
            if let Some(dir) = config_dir {
                cmd.env("CLAUDE_CONFIG_DIR", dir);
            }
            spawn_and_wait_with_doctor(&mut cmd, "Claude CLI response (WSL arg)", doctor_handle)
        }
        CliExecutionMode::Native => {
            let mut cmd = crate::process_helpers::no_window(claude_program);
            cmd.args(&args);
            if let Some(dir) = config_dir {
                cmd.env("CLAUDE_CONFIG_DIR", dir);
            }
            spawn_and_wait_with_doctor(&mut cmd, "Claude CLI response (native arg)", doctor_handle)
        }
    };

    match output_result {
        Ok(output) => process_cli_output(output),
        Err(e) => {
            let error_msg = format!(
                "Failed to execute Claude CLI: {}. Is Claude Code installed and in PATH?",
                e
            );
            error!("{}", error_msg);
            AiResponse::error(error_msg)
        }
    }
}

// ── One-shot option scorer (terminal auto-response judge-rework Phase 2) ──────
//
// The terminal auto-response engine's `resolve_by_scoring` rules need each
// policy option scored on each dimension *before* coord composes a winner.
// Rather than coord running an LLM, the runner scores via its OWN authenticated
// Claude CLI — same binary resolution + config-dir/auth/env discipline as
// `run_claude_cli` above, but as a non-interactive `claude -p <prompt>` print
// call with a bounded timeout that returns the raw stdout (the scores JSON) and
// fails closed (`None`) on a nonzero exit / timeout / missing binary. The
// caller (`terminal::auto_response`) builds the prompt, parses the JSON, and is
// the one that fails-safe-injects-nothing on a `None`.

use crate::settings::ClaudeCliSettings;
use std::process::Stdio;
use std::time::Duration;

/// Path to the `claude` binary for the one-shot scorer. Honors
/// `QONTINUI_CLAUDE_BIN` (the same override the agent runtime + mock fixture
/// use) first, then the user's configured `custom_path`, then PATH `claude` —
/// so the scorer runs the SAME CLI the runner already uses.
fn scorer_claude_program(settings: &ClaudeCliSettings) -> String {
    std::env::var("QONTINUI_CLAUDE_BIN")
        .ok()
        .or_else(|| settings.custom_path.clone())
        .unwrap_or_else(|| "claude".to_string())
}

/// Run `claude -p <prompt>` (non-interactive print mode) once and return its
/// trimmed stdout, or `None` on any failure (spawn error / missing binary /
/// nonzero exit / timeout). Fail-closed by design — the auto-response caller
/// injects NOTHING on `None`.
///
/// Auth/config reuse: resolves the effective config dir the same way the rest
/// of the CLI provider does ([`get_effective_config_dir`]) and exports it as
/// `CLAUDE_CONFIG_DIR`, refreshing OAuth credentials first — so the one-shot
/// authenticates as the SAME account the runner's sessions use. `CLAUDECODE` is
/// removed so a runner already running inside Claude Code can still spawn the
/// nested print call (mirrors [`process::spawn_and_wait_with_doctor`]).
///
/// Bounded by `timeout`: the child is killed and `None` returned if it does not
/// exit in time, so a wedged CLI never strands the scheduler task.
/// Build the one-shot scorer's `claude --print` command, fully env-prepared.
///
/// On Windows route through cmd.exe `/c` (so a `.cmd`/`.ps1` shim on PATH
/// resolves), elsewhere invoke the program directly. The prompt is piped over
/// STDIN by the caller (not passed as a `-p` argv) — the scoring prompt is long
/// + multi-line + JSON-heavy, and cmd.exe corrupts special chars
/// (`"`, `%`, `^`, `&`, `|`, `<`, `>`) in arguments (the exact reason
/// `run_claude_cli` always pipes on Windows). `claude --print` reads the prompt
/// from stdin when no positional prompt is given.
///
/// **This seam does NOT route through
/// [`super::process::spawn_and_wait_with_doctor`]** — it spawns and polls its
/// own child so it can enforce a timeout — so it needs its own copy of the env
/// preamble, credential scrub included. The scrub is last: the returned command
/// is spawned directly by [`score_options_via_cli`] with no further env
/// mutation. See `crate::terminal::CREDENTIAL_VALUE_ENV_VARS`.
///
/// Returned by value (rather than the env work being inlined at the call site)
/// so the constructed environment is unit-testable without spawning `claude`.
pub(crate) fn build_scorer_command(
    program: &str,
    config_dir: Option<&str>,
) -> std::process::Command {
    build_scorer_command_with_session_id_args(
        program,
        config_dir,
        &crate::claude_session::runner::one_shot_session_id_args(),
    )
}

/// [`build_scorer_command`] with the session-id argv pair given, so a test can
/// assert the literal argv. The pair goes right after `--print`, in both arms.
fn build_scorer_command_with_session_id_args(
    program: &str,
    config_dir: Option<&str>,
    session_id_args: &[String],
) -> std::process::Command {
    let mut cmd = if std::env::consts::OS == "windows" {
        let mut c = crate::process_helpers::cmd_no_window();
        c.args(["/c", program, "--print"]);
        c.args(session_id_args);
        c
    } else {
        let mut c = crate::process_helpers::no_window(program);
        c.arg("--print");
        c.args(session_id_args);
        c
    };
    if let Some(dir) = config_dir {
        cmd.env("CLAUDE_CONFIG_DIR", dir);
    }
    cmd.env_remove("CLAUDECODE");
    // Same rule, sibling marker — see `session::transport::claude_cli` docs.
    cmd.env_remove(qontinui_runner_lib::claude_env::CLAUDE_CHILD_SESSION_ENV);
    cmd.env("QONTINUI_TRACE_ID", uuid::Uuid::new_v4().to_string());
    cmd.stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    // Full non-interactive git credential posture — this seam spawns a
    // `claude` that can run `git push`, so without it a credential prompt
    // is an infinite silent hang. One shared list, eight seams; see
    // `credential_helper::non_interactive_git_env`.
    crate::credential_helper::apply_non_interactive_git_env_std(&mut cmd);
    crate::terminal::apply_python_utf8_default_std(&mut cmd);
    crate::terminal::scrub_credential_env_std(&mut cmd);

    cmd
}

pub(crate) fn score_options_via_cli(
    prompt: &str,
    settings: &ClaudeCliSettings,
    timeout: Duration,
) -> Option<String> {
    let program = scorer_claude_program(settings);
    let (config_dir, _config_dir_source) = get_effective_config_dir(settings);

    // Refresh OAuth before spawning, same as run_claude_cli.
    super::oauth_refresh::try_ensure_valid_credentials(config_dir.as_deref());

    let mut cmd = build_scorer_command(&program, config_dir.as_deref());

    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) => {
            warn!(error = %e, "auto_response scorer: failed to spawn claude CLI — no scores");
            return None;
        }
    };

    // Write the prompt to the child's stdin and close it so the CLI sees EOF
    // and starts producing output. Failure to write → fail closed. The scoring
    // prompt is a few KB (terminal context + a handful of options/dimensions),
    // well under the OS pipe buffer, so a single blocking write-before-read
    // can't deadlock against the child filling its stdout pipe.
    if let Some(mut stdin) = child.stdin.take() {
        use std::io::Write;
        if let Err(e) = stdin.write_all(prompt.as_bytes()) {
            warn!(error = %e, "auto_response scorer: writing prompt to stdin failed — no scores");
            let _ = child.kill();
            let _ = child.wait();
            return None;
        }
        // Drop closes stdin (EOF).
    }

    // Bounded wait: poll for exit up to `timeout`, then kill + fail closed.
    let deadline = std::time::Instant::now() + timeout;
    loop {
        match child.try_wait() {
            Ok(Some(_status)) => break,
            Ok(None) => {
                if std::time::Instant::now() >= deadline {
                    warn!(
                        timeout_secs = timeout.as_secs(),
                        "auto_response scorer: claude CLI timed out — killing, no scores"
                    );
                    let _ = child.kill();
                    let _ = child.wait();
                    return None;
                }
                std::thread::sleep(Duration::from_millis(100));
            }
            Err(e) => {
                warn!(error = %e, "auto_response scorer: wait failed — no scores");
                let _ = child.kill();
                return None;
            }
        }
    }

    let output = match child.wait_with_output() {
        Ok(o) => o,
        Err(e) => {
            warn!(error = %e, "auto_response scorer: collecting output failed — no scores");
            return None;
        }
    };

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        warn!(
            exit = ?output.status.code(),
            stderr = %truncate_str(&stderr, 300),
            "auto_response scorer: claude CLI nonzero exit — no scores"
        );
        return None;
    }

    let stdout = String::from_utf8_lossy(&output.stdout).trim().to_string();
    if stdout.is_empty() {
        debug!("auto_response scorer: claude CLI produced empty stdout — no scores");
        return None;
    }
    Some(stdout)
}

/// Process CLI output into AiResponse
///
/// Note: CLI providers don't expose token counts in their output,
/// so input_tokens and output_tokens will be None.
fn process_cli_output(output: std::process::Output) -> AiResponse {
    let stdout = String::from_utf8_lossy(&output.stdout).to_string();
    let stderr = String::from_utf8_lossy(&output.stderr).to_string();

    if output.status.success() {
        debug!("Claude CLI response length: {} chars", stdout.len());
        if stdout.trim().is_empty() && !stderr.trim().is_empty() {
            // CLI exited 0 but produced no stdout — stderr likely has the real error
            warn!(
                "Claude CLI exited successfully but stdout is empty. stderr ({} chars): {}",
                stderr.len(),
                if stderr.len() > 1000 {
                    truncate_str(&stderr, 1000)
                } else {
                    &stderr
                }
            );
            // Return as error since empty output is not useful
            AiResponse::error(format!(
                "Claude CLI produced no output. stderr: {}",
                if stderr.len() > 500 {
                    truncate_str(&stderr, 500)
                } else {
                    &stderr
                }
            ))
        } else {
            AiResponse::success(stdout)
        }
    } else {
        let exit_code = output
            .status
            .code()
            .map(|c| c.to_string())
            .unwrap_or_else(|| "signal".to_string());

        // Include stdout in error when stderr is empty (common on Windows where
        // PowerShell piping may redirect child stderr to its own error stream)
        let diagnostic = if stderr.trim().is_empty() && !stdout.trim().is_empty() {
            format!(
                "Claude CLI failed (exit {}): stdout: {}",
                exit_code,
                if stdout.len() > 500 {
                    truncate_str(&stdout, 500)
                } else {
                    &stdout
                }
            )
        } else if stderr.trim().is_empty() {
            format!(
                "Claude CLI failed (exit {}) with no output. Check that 'claude' is in PATH and authenticated.",
                exit_code
            )
        } else {
            format!("Claude CLI failed (exit {}): {}", exit_code, stderr)
        };

        error!("{}", diagnostic);
        AiResponse::error_with_output(stdout, diagnostic)
    }
}

#[cfg(test)]
mod tests {
    use super::{
        arg_mode_argv, build_scorer_command, build_scorer_command_with_session_id_args,
        file_mode_script, print_flags,
    };
    use crate::settings::CliExecutionMode;

    // =======================================================================
    // Auto-response option scorer — production call-site coverage for the
    // credential scrub (plan
    // 2026-08-07-runner-context-visibility-and-session-env-secret-hygiene).
    //
    // This seam was missed by #1056's review: it spawns `claude --print`
    // directly instead of going through `process::spawn_and_wait_with_doctor`,
    // so the choke-point fix does NOT cover it. `build_scorer_command` IS the
    // command `score_options_via_cli` spawns — deleting the
    // `scrub_credential_env_std` call from it reddens this test.
    // =======================================================================

    #[test]
    fn scorer_command_scrubs_credential_values() {
        // The scrub applies the LIVE model-gateway plan, which reads the
        // runner config dir. A sibling test's `IsolatedAmbient` rewrites the
        // process env (on Windows, `USERPROFILE` too, which can make the
        // platform config dir unresolvable mid-test); an unresolvable dir is
        // an unresolved gateway that pins `CLAUDE_CONFIG_DIR` away. Hold the
        // fixture so this test reads a known, gateway-free config dir.
        let _amb = crate::test_env::isolated_ambient();
        let cmd = build_scorer_command("claude", Some("/tmp/claude-config"));

        crate::terminal::assert_credentials_scrubbed_std(&cmd, "build_scorer_command");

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
            "the resolved account pin must survive"
        );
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
    fn scorer_command_applies_non_interactive_git_posture() {
        let cmd = build_scorer_command("claude", Some("/tmp/claude-config"));
        crate::credential_helper::assert_non_interactive_git_posture_std(
            &cmd,
            "build_scorer_command",
        );
        crate::terminal::assert_python_utf8_default_std(&cmd, "build_scorer_command");
    }

    // =======================================================================
    // One-shot `--print` spawns carry a minted `--session-id` (plan
    // 2026-11-22-runner-one-shot-claude-spawns-carry-a-session-id-and-the-
    // identity-shims-share-one-token-list, Phase 3). Every assertion is a
    // LITERAL argv or script; the pure builders make each OS arm testable
    // here regardless of the dev OS.
    // =======================================================================

    const ID: &str = "11111111-1111-4111-8111-111111111111";
    /// A literal backslash, for the Windows path spellings in expected strings.
    const BS: &str = r"\";

    fn id_args() -> Vec<String> {
        vec!["--session-id".to_string(), ID.to_string()]
    }

    fn argv_of(cmd: &std::process::Command) -> Vec<String> {
        cmd.get_args()
            .map(|a| a.to_string_lossy().into_owned())
            .collect()
    }

    #[test]
    fn short_prompt_argv_carries_the_session_id_before_dash_p_in_every_arm() {
        let native = arg_mode_argv(
            CliExecutionMode::Native,
            "claude",
            "hello",
            Some("haiku"),
            &id_args(),
        );
        assert_eq!(
            native,
            [
                "--print",
                "--session-id",
                ID,
                "-p",
                "hello",
                "--model",
                "haiku"
            ]
        );
        let wsl = arg_mode_argv(CliExecutionMode::Wsl, "claude", "hello", None, &id_args());
        assert_eq!(
            wsl,
            ["claude", "--print", "--session-id", ID, "-p", "hello"]
        );
        let win = arg_mode_argv(
            CliExecutionMode::WindowsNative,
            "claude",
            "hello",
            Some("haiku"),
            &id_args(),
        );
        assert_eq!(
            win,
            [
                "/c",
                "claude",
                "--print",
                "--session-id",
                ID,
                "-p",
                "hello",
                "--model",
                "haiku"
            ]
        );
    }

    #[test]
    fn print_flags_orders_print_then_id_then_model() {
        let id = ["--session-id".to_string(), ID.to_string()];
        assert_eq!(print_flags(&id, None), format!("--print --session-id {ID}"));
        assert_eq!(
            print_flags(&id, Some("haiku")),
            format!("--print --session-id {ID} --model haiku")
        );
    }

    #[test]
    fn file_piping_scripts_carry_the_session_id_in_every_arm() {
        let flags = format!("--print --session-id {ID} --model haiku");
        assert_eq!(
            file_mode_script(
                CliExecutionMode::WindowsNative,
                Some(r"C:\cfg"),
                r"C:\tmp\p.txt",
                "claude",
                &flags
            ),
            format!(
                "$env:CLAUDE_CONFIG_DIR = 'C:{BS}cfg'; Get-Content -Path 'C:{BS}tmp{BS}p.txt' -Raw -Encoding UTF8 | claude --print --session-id {ID} --model haiku"
            )
        );
        assert_eq!(
            file_mode_script(
                CliExecutionMode::Wsl,
                None,
                r"C:\tmp\p.txt",
                "claude",
                &flags
            ),
            format!("cat '/mnt/c/tmp/p.txt' | claude --print --session-id {ID} --model haiku")
        );
        assert_eq!(
            file_mode_script(
                CliExecutionMode::Native,
                Some("/cfg"),
                "/tmp/p.txt",
                "claude",
                &flags
            ),
            format!(
                "export CLAUDE_CONFIG_DIR='/cfg'; cat '/tmp/p.txt' | claude --print --session-id {ID} --model haiku"
            )
        );
    }

    #[test]
    fn scorer_argv_carries_the_session_id_right_after_print() {
        let cmd = build_scorer_command_with_session_id_args("claude", None, &id_args());
        let expected: Vec<&str> = if cfg!(windows) {
            vec!["/c", "claude", "--print", "--session-id", ID]
        } else {
            vec!["--print", "--session-id", ID]
        };
        assert_eq!(argv_of(&cmd), expected);
    }

    /// The production builder mints the id itself: exactly one `--session-id`,
    /// followed by a v4 uuid, and a different one on every call.
    #[test]
    fn production_scorer_command_mints_a_fresh_v4_session_id_each_call() {
        let ids: Vec<String> = (0..2)
            .map(|_| {
                let argv = argv_of(&build_scorer_command("claude", None));
                assert_eq!(
                    argv.iter().filter(|a| *a == "--session-id").count(),
                    1,
                    "{argv:?}"
                );
                let i = argv.iter().position(|a| a == "--session-id").unwrap();
                let id = argv[i + 1].clone();
                let parsed = uuid::Uuid::parse_str(&id).expect("a uuid");
                assert_eq!(parsed.get_version_num(), 4, "{id}");
                id
            })
            .collect();
        assert_ne!(ids[0], ids[1]);
    }
}
