#![allow(dead_code)]

use crate::doctor::{DoctorHandle, ProcessRegistration, ProcessType};
use crate::headless_scope::Launch;
use crate::process_helpers::{
    no_window, run_with_timeout_input_spawned_by, TimedOutput, Truncation, MAX_CAPTURED_BYTES,
};
use std::cell::Cell;
use std::io;
use std::process::{Command, Output};
use std::time::Duration;
use tracing::{debug, warn};

/// Apply the env preamble every AI-CLI one-shot spawned through this module
/// gets, ending with the credential-value scrub.
///
/// This is the shared choke point for BOTH the `claude --print` and the
/// `gemini -p` one-shots (`ai_provider::claude_cli::run_claude_cli`,
/// `ai_provider::gemini_cli::run_gemini_cli`, each in their WSL and native
/// arms), so covering it here covers all of them.
///
/// The scrub is deliberately the LAST env mutation: the caller owns the
/// `&mut Command` and has already finished setting `CLAUDE_CONFIG_DIR` and the
/// argv by the time it reaches [`spawn_and_wait_with_doctor`], and nothing
/// after this point touches the env. See
/// `crate::terminal::CREDENTIAL_VALUE_ENV_VARS` for why the runner is the
/// chokepoint and why the habitual `JWT|KEY|TOKEN|SECRET` redaction filter
/// misses these names.
///
/// Extracted from [`spawn_and_wait_with_doctor`] so the scrub call site is
/// unit-testable without spawning a real subprocess.
pub(crate) fn prepare_ai_child_env(cmd: &mut Command) {
    // Remove CLAUDECODE env var so nested Claude CLI sessions don't refuse to start.
    // The runner legitimately needs to spawn Claude CLI as a subprocess, not as a nested session.
    cmd.env_remove("CLAUDECODE");
    // Same rule, sibling marker — see `session::transport::claude_cli` docs.
    cmd.env_remove(qontinui_runner_lib::claude_env::CLAUDE_CHILD_SESSION_ENV);

    // Inject trace ID for cross-process correlation
    cmd.env("QONTINUI_TRACE_ID", uuid::Uuid::new_v4().to_string());

    // Full non-interactive git credential posture — this seam spawns a
    // `claude` that can run `git push`, so without it a credential prompt
    // is an infinite silent hang. One shared list, eight seams; see
    // `credential_helper::non_interactive_git_env`.
    crate::credential_helper::apply_non_interactive_git_env_std(cmd);
    crate::terminal::apply_python_utf8_default_std(cmd);
    crate::terminal::scrub_credential_env_std(cmd);
}

/// How long one AI CLI one-shot may run. It answers one prompt, and its callers,
/// some of them on a timer, hold a thread of the blocking pool until it ends. Far
/// above what an answer takes (pi's own default is 10 minutes): this ends only a
/// CLI that hangs.
const ONE_SHOT_LIMIT: Duration = Duration::from_secs(2 * 60 * 60);

/// Run an AI CLI one-shot to its end, for at most [`ONE_SHOT_LIMIT`]; past it its
/// process group (on Windows the process tree) is killed. While it runs it is
/// registered with the Doctor health monitor, if a `DoctorHandle` is given. stdin
/// is empty.
///
/// The child runs in a systemd scope of its own where the host can make one
/// ([`crate::headless_scope`]).
pub(super) fn spawn_and_wait_with_doctor(
    cmd: &mut Command,
    label: &str,
    doctor_handle: Option<&DoctorHandle>,
) -> io::Result<Output> {
    run_one_shot(cmd, label, doctor_handle, ONE_SHOT_LIMIT)
}

fn run_one_shot(
    cmd: &mut Command,
    label: &str,
    doctor_handle: Option<&DoctorHandle>,
    limit: Duration,
) -> io::Result<Output> {
    prepare_ai_child_env(cmd);
    let cmd = std::mem::replace(cmd, no_window(""));
    let launch = Launch {
        own_process_group: true, // what the limit kills
        ..Launch::PIPED
    };
    let registered = Cell::new(None);
    let most = if crate::window_thread::fault("p9-17") {
        limit.max(Duration::from_secs(600))
    } else {
        limit
    };
    let run = run_with_timeout_input_spawned_by(cmd, most, Vec::new(), &|cmd| {
        let child = crate::headless_scope::spawn(cmd, launch)?;
        if let Some(handle) = doctor_handle {
            let pid = child.id();
            let reg = ProcessRegistration {
                pid,
                process_type: ProcessType::ResponseOneShot,
                label: label.to_string(),
                last_activity: None,
            };
            if let Err(e) = handle.register_blocking(reg) {
                warn!("Failed to register process with Doctor: {}", e);
            }
            registered.set(Some(pid));
        }
        Ok(child)
    });
    // Doctor will auto-unregister dead processes, but explicit is cleaner.
    if let (Some(handle), Some(pid)) = (doctor_handle, registered.get()) {
        if let Err(e) = handle.unregister_blocking(pid) {
            debug!("Failed to unregister process with Doctor: {}", e);
        }
    }
    let run = run?;
    match run.outcome {
        TimedOutput::TimedOut { .. } if crate::window_thread::fault("p9-18") => Err(
            io::Error::other(format!("timed out after {} s", limit.as_secs_f64())),
        ),
        // Worded so that `retry::is_retryable_error` does not run it again.
        TimedOutput::TimedOut { .. } => Err(io::Error::other(format!(
            "no answer within {} s, so it was stopped",
            limit.as_secs_f64()
        ))),
        TimedOutput::Completed(output) => match run.truncation {
            Some(cut) if output.status.success() && answer_is_cut(cut, output.stdout.len()) => Err(
                io::Error::other(format!("its answer is incomplete: {cut:?}")),
            ),
            _ => Ok(output),
        },
    }
}

/// Whether `cut` took something from the answer on stdout, `kept` bytes long.
fn answer_is_cut(cut: Truncation, kept: usize) -> bool {
    match cut {
        Truncation::ReaderUnavailable => true,
        Truncation::ByteCap if crate::window_thread::fault("p9-22") => kept > 0,
        // Set for stderr too, which is no part of the answer.
        Truncation::ByteCap => kept >= MAX_CAPTURED_BYTES,
        // The CLI has ended, and what it wrote is there. Only something it left
        // behind still holds its stdout.
        Truncation::DrainGraceExpired => crate::window_thread::fault("p9-19"),
    }
}

/// The error of a one-shot that gave no output. Only a program that was not found
/// raises the question whether it is installed.
pub(super) fn failed_to_run(cli: &str, product: &str, e: &io::Error) -> String {
    let hint = match e.kind() {
        io::ErrorKind::NotFound => format!(". Is {product} installed and in PATH?"),
        _ if crate::window_thread::fault("p9-23") => {
            format!(". Is {product} installed and in PATH?")
        }
        _ => String::new(),
    };
    format!("Failed to execute {cli}: {e}{hint}")
}

#[cfg(test)]
mod tests {
    use super::prepare_ai_child_env;
    use std::process::Command;

    /// Fault: a complete answer thrown away because stderr was over the cap.
    #[test]
    fn only_a_cut_stdout_makes_an_answer_incomplete() {
        use crate::process_helpers::{Truncation, MAX_CAPTURED_BYTES};
        assert!(!super::answer_is_cut(Truncation::ByteCap, 7));
        assert!(super::answer_is_cut(
            Truncation::ByteCap,
            MAX_CAPTURED_BYTES
        ));
    }

    /// Fault: a CLI stopped at the limit is reported as perhaps not installed.
    #[test]
    fn only_a_missing_cli_is_asked_about() {
        use std::io::{Error, ErrorKind};
        let text = |e| super::failed_to_run("X CLI", "X", &e);
        assert!(text(Error::from(ErrorKind::NotFound)).ends_with("Is X installed and in PATH?"));
        assert!(!text(Error::other("stopped")).contains("installed"));
    }

    /// A one-shot that never ends is stopped at the limit and is not retried; one
    /// that answers and leaves a process behind that holds its stdout is not waited
    /// for, and keeps its answer. Faults: no limit; an error that is
    /// retried; an answer given up because the pipe did not end.
    #[cfg(unix)]
    #[test]
    fn a_one_shot_does_not_hold_its_thread_for_ever() {
        use std::time::{Duration, Instant};
        let _amb = crate::test_env::isolated_ambient();
        let run = |script: &str, limit| {
            let mut cmd = crate::process_helpers::no_window("sh");
            cmd.args(["-c", script]);
            let since = Instant::now();
            let out = super::run_one_shot(&mut cmd, "test", None, limit);
            (out, since.elapsed())
        };
        let (stopped, _) = run("sleep 30", Duration::from_millis(300));
        let why = stopped.expect_err("stopped at the limit").to_string();
        assert!(
            !crate::ai_provider::retry::is_retryable_error(&why),
            "{why}"
        );

        let (answer, took) = run("echo answer; sleep 30 &", Duration::from_secs(300));
        assert_eq!(answer.unwrap().stdout, b"answer\n");
        assert!(took < Duration::from_secs(20), "{took:?}");
    }

    // =======================================================================
    // AI one-shot choke point — production call-site coverage for the
    // credential scrub (plan
    // 2026-08-07-runner-context-visibility-and-session-env-secret-hygiene).
    //
    // `prepare_ai_child_env` IS the env preamble `spawn_and_wait_with_doctor`
    // applies, so deleting the `scrub_credential_env_std` call from it reddens
    // this test. It covers the `claude --print` AND `gemini -p` one-shots at
    // once — every arm of both providers routes through here.
    // =======================================================================

    #[test]
    fn ai_child_env_preamble_scrubs_credential_values() {
        // The scrub applies the LIVE model-gateway plan, which reads the
        // runner config dir. A sibling test's `IsolatedAmbient` rewrites the
        // process env (on Windows, `USERPROFILE` too, which can make the
        // platform config dir unresolvable mid-test); an unresolvable dir is
        // an unresolved gateway that pins `CLAUDE_CONFIG_DIR` away. Hold the
        // fixture so this test reads a known, gateway-free config dir.
        let _amb = crate::test_env::isolated_ambient();
        let mut cmd = Command::new("dummy");
        // As the caller / inherited process env would have supplied them.
        for name in crate::terminal::CREDENTIAL_VALUE_ENV_VARS {
            cmd.env(name, "hunter2");
        }
        // A legitimate caller-set var from `run_claude_cli` / `run_gemini_cli`.
        cmd.env("CLAUDE_CONFIG_DIR", "/tmp/claude-config");

        prepare_ai_child_env(&mut cmd);

        crate::terminal::assert_credentials_scrubbed_std(&cmd, "prepare_ai_child_env");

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
            "the caller's account pin must survive the preamble"
        );
        // The nested-session markers this preamble also owns.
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
    fn ai_child_env_preamble_applies_non_interactive_git_posture() {
        let mut cmd = Command::new("dummy");
        cmd.env("GIT_ASKPASS", "/some/gui/askpass");

        prepare_ai_child_env(&mut cmd);

        crate::credential_helper::assert_non_interactive_git_posture_std(
            &cmd,
            "prepare_ai_child_env",
        );
        crate::terminal::assert_python_utf8_default_std(&cmd, "prepare_ai_child_env");
    }
}
