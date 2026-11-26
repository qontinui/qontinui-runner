//! Parity of the identity shim scripts with
//! `claude_env::claude_argv_chooses_session` (plan
//! `2026-11-22-runner-one-shot-claude-spawns-carry-a-session-id-and-the-identity-shims-share-one-token-list`,
//! Phase 1).
//!
//! Every row of `claude_env::SESSION_CHOICE_ARGV_CASES` is run through the
//! RENDERED shim against a fake `claude` that prints its argv. The shim runs in
//! a runner-terminal environment with a pinned id, so it appends
//! `--session-id pin-1` exactly when the user's argv did NOT already choose a
//! session. The rows' expected answers are literals in `claude_env`, never
//! computed from the token list the scripts are generated from.

use qontinui_runner_lib::claude_env::SESSION_CHOICE_ARGV_CASES;

/// The id the runner pinned for the terminal under test.
const PIN: &str = "pin-1";

/// Did `observed` (the fake `claude`'s argv) get `--session-id pin-1` appended?
fn pin_appended(observed: &[String]) -> bool {
    observed
        .windows(2)
        .any(|w| w[0] == "--session-id" && w[1] == PIN)
}

/// One row's verdict: the shim must append the pin exactly when the Rust
/// function says the argv had not chosen a session. `Some(description)` on a
/// disagreement.
fn row_disagreement(shim: &str, argv: &[&str], chose: bool, observed: &[String]) -> Option<String> {
    (pin_appended(observed) == chose).then(|| {
        let verb = if chose { "NOT be" } else { "be" };
        format!(
            "{shim} shim, user argv {argv:?}: claude_argv_chooses_session says chose={chose}, so the pin must {verb} appended; the real claude saw {observed:?}"
        )
    })
}

/// Fail with EVERY disagreement, not just the first.
fn assert_no_disagreements(disagreements: Vec<String>) {
    assert!(
        disagreements.is_empty(),
        "{} row(s) disagree with claude_argv_chooses_session:\n{}",
        disagreements.len(),
        disagreements.join("\n")
    );
}

#[cfg(unix)]
mod bash {
    use super::*;
    use crate::install_effects_producer::intercept::shim_test_support::{
        exe_guard, identity_shim_cmd, install_settled_stat, write_exe,
    };
    use std::time::Duration;

    const BUDGET: Duration = Duration::from_secs(40);

    /// `claude <argv>` through the rendered bash shim with the pin set; returns
    /// the argv the fake real `claude` received, one entry per line.
    fn observed_argv(argv: &[&str]) -> Vec<String> {
        let _serial = exe_guard();
        let tmp = tempfile::tempdir().unwrap();
        let (shim_dir, real_dir, bin) = (
            tmp.path().join("shim"),
            tmp.path().join("real"),
            tmp.path().join("bin"),
        );
        for d in [&shim_dir, &real_dir, &bin] {
            std::fs::create_dir_all(d).unwrap();
        }
        write_exe(
            &real_dir.join("claude"),
            "#!/bin/sh\nfor a in \"$@\"; do printf '%s\\n' \"$a\"; done\n",
        );
        install_settled_stat(&bin);
        let path = format!(
            "{}:{}:{}",
            shim_dir.display(),
            bin.display(),
            real_dir.display()
        );
        let mut cmd = identity_shim_cmd(&shim_dir, argv, &path, "0");
        cmd.current_dir(tmp.path())
            .env("QONTINUI_PINNED_SESSION_ID", PIN);
        let out = crate::process_helpers::output_with_timeout(cmd, BUDGET).unwrap();
        assert_eq!(
            out.status.code(),
            Some(0),
            "shim failed for {argv:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout)
            .lines()
            .map(str::to_string)
            .collect()
    }

    #[test]
    fn bash_shim_matches_claude_argv_chooses_session_on_every_row() {
        assert!(SESSION_CHOICE_ARGV_CASES.len() >= 30, "the table shrank");
        assert_no_disagreements(
            SESSION_CHOICE_ARGV_CASES
                .iter()
                .filter_map(|(argv, chose)| {
                    row_disagreement("bash", argv, *chose, &observed_argv(argv))
                })
                .collect(),
        );
    }

    /// The pin lands BEFORE a `--`, never inside the positional tail.
    #[test]
    fn bash_shim_appends_the_pin_before_a_double_dash() {
        assert_eq!(
            observed_argv(&["-p", "hi", "--", "-c"]),
            ["-p", "hi", "--session-id", PIN, "--", "-c"]
        );
    }
}

#[cfg(windows)]
mod cmd {
    use super::*;
    use crate::install_effects_producer::intercept::shim_materializer::{
        render_identity_body_for_test, render_identity_cmd_for_test,
    };
    use std::os::windows::process::CommandExt;
    use std::path::Path;
    use std::process::Command;
    use std::time::Duration;

    const BUDGET: Duration = Duration::from_secs(60);

    /// Names a `.cmd` template file to run INSTEAD of the compiled-in one, so a
    /// mutation check (break a token, watch the test go red) needs no rebuild.
    /// Unset, the test runs the template the runner ships.
    const TEMPLATE_OVERRIDE_ENV: &str = "QONTINUI_TEST_IDENTITY_CMD_TEMPLATE";

    /// Every env var the `.cmd` template reads that would change the dispatch
    /// under test; a Windows dev box running this inside a runner pane
    /// carries them all.
    const AMBIENT: &[&str] = &[
        "QONTINUI_INSTALL_INTERCEPT_GUARD",
        "QONTINUI_INSTALL_INTERCEPT_PORT",
        "QONTINUI_CLAUDE_HOOK_SETTINGS",
        "QONTINUI_MCP_CONFIG",
        "QONTINUI_POLICY_DELIVERED_SHA",
        "QONTINUI_POLICY_DELIVERED_FILE",
        "QONTINUI_TERMINAL_ID",
    ];

    /// How the argv reaches the shim.
    #[derive(Clone, Copy)]
    enum Launch {
        /// As a program spawned with an argv array: Rust quotes a token that
        /// holds a batch metacharacter (`"--session-id=abc"`).
        Quoted,
        /// As typed at a cmd prompt: the tokens verbatim, space-joined.
        Typed,
    }

    /// `claude <argv>` through the rendered `.cmd` shim with the pin set;
    /// returns the whitespace-split, quote-stripped argv the fake real
    /// `claude.cmd` received (`%*`; the table has no spaced token).
    fn observed_argv(argv: &[&str], launch: Launch) -> Vec<String> {
        let tmp = tempfile::tempdir().unwrap();
        let (shim_dir, real_dir) = (tmp.path().join("shim"), tmp.path().join("real"));
        std::fs::create_dir_all(&shim_dir).unwrap();
        std::fs::create_dir_all(&real_dir).unwrap();
        let body = match std::env::var_os(TEMPLATE_OVERRIDE_ENV) {
            Some(path) => render_identity_body_for_test(
                &std::fs::read_to_string(&path).unwrap_or_else(|e| {
                    panic!(
                        "{TEMPLATE_OVERRIDE_ENV}={}: {e}",
                        Path::new(&path).display()
                    )
                }),
                "claude",
                &shim_dir,
            ),
            None => render_identity_cmd_for_test("claude", &shim_dir),
        };
        std::fs::write(shim_dir.join("claude.cmd"), body).unwrap();
        std::fs::write(
            real_dir.join("claude.cmd"),
            "@echo off\r\necho ARGS:%*\r\nexit /b 0\r\n",
        )
        .unwrap();
        let system32 = std::env::var("SystemRoot")
            .map(|root| format!("{root}\\System32"))
            .unwrap_or_else(|_| r"C:\Windows\System32".to_string());
        // console-ok: test-only harness, runs a rendered .cmd template under cmd.exe.
        let mut cmd = Command::new(shim_dir.join("claude.cmd"));
        match launch {
            Launch::Quoted => {
                cmd.args(argv);
            }
            Launch::Typed => {
                if !argv.is_empty() {
                    cmd.raw_arg(argv.join(" "));
                }
            }
        }
        cmd.current_dir(tmp.path())
            .env(
                "PATH",
                format!("{};{};{system32}", shim_dir.display(), real_dir.display()),
            )
            .env("QONTINUI_SHIM_RESOLVE_WAIT_SECS", "0")
            .env("QONTINUI_PINNED_SESSION_ID", PIN);
        for var in AMBIENT {
            cmd.env_remove(var);
        }
        let out = crate::process_helpers::output_with_timeout(cmd, BUDGET).unwrap();
        let stdout = String::from_utf8_lossy(&out.stdout).into_owned();
        let stderr = String::from_utf8_lossy(&out.stderr).into_owned();
        assert_eq!(
            out.status.code(),
            Some(0),
            "shim failed for {argv:?}: stdout {stdout} stderr {stderr}"
        );
        let line = stdout
            .lines()
            .find_map(|l| l.trim().strip_prefix("ARGS:"))
            .unwrap_or_else(|| panic!("real claude never ran for {argv:?}: {stdout} {stderr}"));
        line.split_whitespace()
            .map(|t| t.trim_matches('"').to_string())
            .collect()
    }

    fn assert_table(launch: Launch, label: &str) {
        assert!(SESSION_CHOICE_ARGV_CASES.len() >= 30, "the table shrank");
        assert_no_disagreements(
            SESSION_CHOICE_ARGV_CASES
                .iter()
                .filter_map(|(argv, chose)| {
                    row_disagreement(label, argv, *chose, &observed_argv(argv, launch))
                })
                .collect(),
        );
    }

    #[test]
    fn cmd_shim_matches_claude_argv_chooses_session_on_every_row() {
        assert_table(Launch::Quoted, "cmd (argv-array launch)");
    }

    #[test]
    fn cmd_shim_matches_claude_argv_chooses_session_on_a_typed_command_line() {
        assert_table(Launch::Typed, "cmd (typed command line)");
    }
}
