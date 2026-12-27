//! Embedded terminal system — PTY-backed terminal sessions.
//!
//! Provides full terminal emulation inside the runner via `portable-pty`.
//! Each session spawns a native shell (PowerShell on Windows, $SHELL on Unix)
//! with proper environment for running Claude CLI and other dev tools.
//!
//! Spawn-path contract: [`runner_context`] renders with zero I/O; the one
//! bounded I/O a spawn seam performs for it is the served-corpus measurement
//! ([`crate::served_corpus::probe`], or [`crate::served_corpus::probe_start`]
//! joined later), whose result the seam passes in beside the per-session
//! `CoordMcpDelivery`.

pub mod account_migration;
pub mod agent_metrics; // How full each terminal's context is and what its account has left (same plan, Phase 6)
pub mod agent_state; // What the agent in each terminal is doing and how the runner knows (plan 2026-09-20-terminal-session-state-comes-from-events-not-screen-scraping, Phases 3 and 4)
pub mod agent_status_sideband;
pub mod auto_response;
pub mod auto_response_fleet;
pub mod child_path; // The base PATH every hosted-session child is composed from (plan 2026-11-12-runner-hosted-linux-session-has-no-cargo-on-path)
pub(crate) mod cli_availability; // An account migration holds for a stably launchable `claude` (plan 2026-11-10-migration-holds-for-missing-claude-cli, Phase 4)
pub mod close_authority;
pub mod commit_report;
pub mod context_watcher;
pub mod coord_warn;
pub mod daemon_pane_io;
pub mod exit_notice;
pub mod focus_coalescer;
pub mod graceful_exit;
pub mod grid;
mod headroom; // Which sessions should leave their account before its limit (same plan, Phase 8)
pub mod holder_boot_sweep;
pub mod holder_census;
pub mod holder_relaunch; // Tier 2: a lost PTY holder's session handed to the restore for a `--resume` relaunch (plan 2026-09-12-out-of-process-pty-owner-for-terminal-hosted-sessions, Phase 6)
#[cfg(test)]
mod idle_census; // #[ignore]d replay census for the turn-complete recognizer
#[cfg(test)]
mod idle_chrome_replay;
pub mod input_funnel; // The pane's input funnel exposed: draft state + writer-tagged input history (plan 2026-10-28-one-session-lifecycle-authority, Phase 80)
pub mod interceptor;
pub mod launch_failure; // The identity shim's launch-failure reports (plan 2026-11-10-migration-holds-for-missing-claude-cli)
pub mod layout; // The terminal↔confirmed-session join + registered tab labels behind terminal_list, GET /terminal-pages and GET /terminal-layout
pub(crate) mod limit_hint; // the usage-limit hint's decision path behind an injectable env (plan 2026-11-05-runner-terminal-pages-collide-crowd-and-overfill-and-limit-stalled-sessions-never-resume, Phase 2)
pub(crate) mod limit_reentry; // re-enter parked usage-limit stops at their reset, and the first-sight transcript check (plan 2026-11-05-runner-terminal-pages-collide-crowd-and-overfill-and-limit-stalled-sessions-never-resume, Phase 3)
pub(crate) mod limit_reset; // continue-in-place / park a session stopped at a usage limit (plan 2026-11-05-runner-terminal-pages-collide-crowd-and-overfill-and-limit-stalled-sessions-never-resume, Phase 2)
pub(crate) mod limit_stop; // transcript-read usage-limit stop classifier and the park list (plan 2026-11-05-runner-terminal-pages-collide-crowd-and-overfill-and-limit-stalled-sessions-never-resume, Phases 1-2)
pub mod manager;
pub mod migration_handoff; // The migration's recent respawns, read by session::duplicate_hosts (plan 2026-10-21-account-migration-strands-subagent-transcripts-and-forks-live-sessions, Phase 5)
pub mod migration_identity; // Which session a pane PROVABLY runs, from the provider registry — the account migration's identity check (plan 2026-10-21-account-migration-strands-subagent-transcripts-and-forks-live-sessions, Phase 3)
pub mod operator_input; // Operator-input emitter: one event per (terminal, channel, 60s bucket) of human/ambiguous-door PTY input, never the bytes (plan 2026-09-20-agents-sustained-per-operator-hour-needs-an-operator-touch-record, Phase 2)
pub mod operator_touch_watch; // Trigger 1 (idle_at_prompt, riding the context_watcher grid-scan tick) + the Notification-hook landing pad for triggers 2/3 (permission_prompt) (plan 2026-08-27-operator-touch-observation-runner-emitter, Phase B2)
pub mod output_scan;
pub mod page_placement;
pub mod pane_io;
pub mod pane_output;
pub mod phantom_turn;
pub mod remote_pane_io;
pub(crate) mod respawn_launch; // Did a respawn attempt ever launch the CLI? The cap-refund evidence (plan 2026-11-10-migration-holds-for-missing-claude-cli, Phase 5)
pub mod respawn_liveness; // Is the resumed CLI alive? The proof + retry-then-rollback every `--resume` respawn passes (plan 2026-10-20-account-migration-respawn-dies-during-cli-reinstall-churn, Phase 4)
mod scan_gate;
pub mod scan_interval;
pub mod session;
pub mod session_carry;
pub mod session_start_sideband; // OSC 9999 `session_start` report: the SessionStart hook's id and source over the PTY (never the argv) (plan 2026-09-12-out-of-process-pty-owner-for-terminal-hosted-sessions, Phase 6 / D11)
pub(crate) mod spawn_pages;
pub mod spawn_refusal;
pub mod transcript;
pub mod transcript_watcher;
#[cfg(test)]
mod transport_cost;
pub mod transport_stats;
pub mod typed_resume_sniff;
pub mod types;
pub mod usage_limit;
pub mod visibility;
pub mod vt_sanitize;
pub mod write_source; // Who wrote through the Tauri `terminal_write` command: the frontend's declared source mapped onto a `PtyWriteCaller` (plan 2026-09-20-agents-sustained-per-operator-hour-needs-an-operator-touch-record, Phase 2 review)

pub use manager::{CloseMode, HandoffSummary, PendingCloseMode, TerminalManager, TrustArm};

/// Environment variables that carry a credential VALUE and must never be
/// inherited by a runner-spawned session.
///
/// **Why the runner is the chokepoint.** All three reach an agent session ONLY
/// by being inherited through the runner process:
/// `QONTINUI_OPERATOR2_PASSWORD` and `QONTINUI_TEST_LOGIN_PASSWORD` are Windows
/// USER-scope variables the runner picks up at launch;
/// `QONTINUI_TEST_AUTO_LOGIN_PASSWORD` is stamped onto the runner process by the
/// supervisor (`qontinui-supervisor/src/process/env_forwarders.rs:209-210`).
/// There is no other route in, so every fix belongs at a runner spawn seam.
///
/// **Which seams are covered.** Every seam in this crate that starts a Claude
/// or Gemini CLI *session* — i.e. one that carries a prompt and can therefore
/// put an `env` dump into a model context or an on-disk transcript. The crate's
/// own marker for such a seam is the paired
/// `env_remove("CLAUDECODE")` + `env_remove(CLAUDE_CHILD_SESSION_ENV)` strip
/// documented at `session/transport/claude_cli.rs:23-50`; `grep -rn env_remove
/// src-tauri/src` enumerates them. The eight covered seams, each scrubbing as
/// its LAST env mutation before spawn:
///
/// | seam | `Command` type | wrapper |
/// |---|---|---|
/// | `session::TerminalSession::finalize_child_env` (PTY panes; re-sealed by `pane_io::ScrubbedCommand::seal`, the only way into `LocalPty::spawn`) | `portable_pty::CommandBuilder` | [`scrub_credential_env_pty`] |
/// | `agent_runtime::finalize_headless_child_env` (headless `claude -p`) | `tokio::process::Command` | [`scrub_credential_env_tokio`] |
/// | `claude_session::session::finalize_child_env` (bidirectional stream-json, bypassPermissions, on-disk transcript) | `std::process::Command` | [`scrub_credential_env_std`] |
/// | `claude_session::runner::build_inline_child_command` | `std::process::Command` | [`scrub_credential_env_std`] |
/// | `ai_provider::process::prepare_ai_child_env` (choke point for the `claude --print` **and** `gemini -p` one-shots) | `std::process::Command` | [`scrub_credential_env_std`] |
/// | `ai_provider::claude_cli::build_scorer_command` (auto-response option scorer) | `std::process::Command` | [`scrub_credential_env_std`] |
/// | `orchestration_loop::fix_agent::build_fix_agent_command` | `tokio::process::Command` | [`scrub_credential_env_tokio`] |
/// | `commands::command_interpreter::build_interpret_command` | `tokio::process::Command` | [`scrub_credential_env_tokio`] |
///
/// Every one of those is an extracted, unit-tested env-construction function
/// (plan `2026-08-07-runner-context-visibility-and-session-env-secret-hygiene`
/// Phase 1 + follow-up), so deleting a `scrub_*` call reddens a test rather
/// than silently reopening the leak.
///
/// **All eight are `pub(crate)`** so `config_report_cmd::seam_reports` can
/// OBSERVE them (plan
/// `2026-08-20-effective-config-provenance-and-env-generation` Phase 3): the
/// report calls each one on a throwaway `Command` and reads the overrides back,
/// rather than restating in a second place what each seam does to a child env.
/// A second copy of that knowledge is the exact defect class a provenance
/// report exists to expose, so the report is not allowed to contain one. None
/// of the eight spawns, and the spawn path itself is untouched — the widened
/// visibility is the whole change.
///
/// **Which spawn sites deliberately do NOT scrub, and why.** Three `claude`
/// spawn sites carry the `CLAUDECODE` marker or a claude/gemini program name
/// but are not session seams, so a scrub there would buy nothing:
///
/// - `instance_manager.rs` launches a SECONDARY qontinui-runner, not a CLI
///   session. That runner is a legitimate holder of these values (see
///   "Consumers that still work" below) and every session IT spawns comes back
///   through the seams above. Scrubbing here would gain nothing.
/// - `commands/ai_settings.rs` (`claude --version` / `gemini --version`
///   connection tests) and `fleet.rs::detect_claude_code_now`
///   (`claude --version` availability probe) pass no prompt, load no model and
///   write no transcript. There is no context for an `env` dump to land in.
///
/// If you add a spawn site that passes a prompt to a CLI, it belongs in the
/// table above, not in this list.
///
/// **Why plaintext in a session env is not benign.** The habitual redaction
/// idiom `env | sed 's/\(JWT\|KEY\|TOKEN\|SECRET\)=.*/\1=<redacted>/'` does NOT
/// match `PASSWORD`, so an `env` dump prints these verbatim into a transcript
/// that then travels to a model provider and into coord's session mirror. A
/// filter nobody remembers to widen is not a control; removing the value is.
///
/// **Identifiers are deliberately NOT listed.** The matching `*_EMAIL` /
/// `*_USERNAME` variables name an account, they do not authenticate one, and
/// skills legitimately read them (e.g. `commands/setup_wizard.rs`
/// `setup_bypassed_by_env` reads `QONTINUI_TEST_AUTO_LOGIN_EMAIL`). Adding them here would break working
/// consumers for no security gain.
///
/// **Consumers that still work.** `commands/setup_wizard.rs` reads the RUNNER's
/// own process env, which is untouched — only the CHILD's env is scrubbed. And
/// `mcp/headless_browser.rs` re-supplies `QONTINUI_TEST_AUTO_LOGIN_EMAIL` /
/// `_PASSWORD` to its own launcher child from `AppCredentials`, which are
/// fetched from AWS SSM (`spec_api::auth_injection`), not from any env.
///
/// Do not put a password-bearing variable into a session env; put its name here.
pub(crate) const CREDENTIAL_VALUE_ENV_VARS: &[&str] = &[
    "QONTINUI_OPERATOR2_PASSWORD",
    "QONTINUI_TEST_LOGIN_PASSWORD",
    "QONTINUI_TEST_AUTO_LOGIN_PASSWORD",
];

/// The runner API port a spawn seam advertises to the session it launches: the
/// ACTUALLY-BOUND one, never the port this runner merely *wanted*.
///
/// # Why this exists as a shared function
///
/// This is a DIFFERENT, smaller set than the eight-seam scrub table above —
/// only the seams that hand their child a runner ADDRESS. Five do, via one or
/// both of `QONTINUI_RUNNER_API_PORT` and the [`runner_context`] briefing
/// (whose `Runner HTTP API:` line and `:{api_port}/…` endpoints render from the
/// same number): the PTY pane seam, which sets both; the headless
/// `finalize_headless_child_env`, which sets both; and the three
/// `build_continuation_claude_command` argv renders (two in `agent_runtime`,
/// one in `looping_agent_supervisor`), which carry the briefing alone. The
/// other six scrub-table seams set neither and are not callers here.
///
/// For those five the number is the session's ONLY answer to "where do I reach
/// the runner". Each computed it itself, and every one reached for
/// [`crate::mcp::types::get_mcp_api_port`] — whose own doc says it is "only
/// safe to use for **bootstrap**", because it reads `QONTINUI_PORT` (or the
/// `9876` default) and `mcp_api`'s bind loop falls back across
/// `[port, port+1, port+2]` when a port is blocked. On a secondary or temp
/// runner that number is the DESIRED port, and the session is told to talk to a
/// socket this runner does not own.
///
/// That is the same class of defect
/// `plans/2026-08-19-autonomous-spawn-coord-identity.md` Phase 2 closed for the
/// coord-mcp proxy config: it made the headless continuation resolve the real
/// bound port for `.mcp.json`, while the briefing and env var that ship to the
/// SAME child two frames later kept the bootstrap default. One session, two
/// disagreeing ports.
///
/// # Bound-or-bootstrap, deliberately — this is not the fail-closed resolver
///
/// [`crate::coord_mcp::resolve_bound_api_port`] returns `Option<u16>` and
/// callers must refuse to write on `None`: a `.mcp.json` naming a dead port is
/// worse than an absent one. A briefing is the opposite case — it is prose that
/// must always render, and withholding the port would delete the session's only
/// pointer at the runner. So this reads
/// [`crate::mcp::types::bound_port`], the process-global
/// recorded in `mcp_api.rs` at the instant the listener binds, which already
/// carries exactly this bound-else-bootstrap contract and already serves the two
/// identity/install seams in `session.rs`. It was built for "the terminal
/// env-seam (which has no `app_state`)" and the env seam is the one caller it
/// never acquired.
///
/// The bootstrap fallback is only reachable before the bind records a port — a
/// window no session spawn can be inside, since the API server binds during
/// startup and every seam here runs on a live runner.
pub(crate) fn spawn_seam_api_port() -> u16 {
    crate::mcp::types::bound_port()
}

/// Strip [`CREDENTIAL_VALUE_ENV_VARS`] from a PTY child's environment.
///
/// `CommandBuilder` seeds its env map at construction (`get_base_env`) from
/// `std::env::vars_os()` **plus, on Windows, a fresh read of the HKLM and HKCU
/// `Environment` registry keys, which are inserted OVER the process-env
/// entries**. So `env_remove` here genuinely drops the inherited value rather
/// than merely declining to add one — and it also drops a USER-scope value the
/// runner process itself never held, which is exactly the shape of
/// `QONTINUI_OPERATOR2_PASSWORD` and `QONTINUI_TEST_LOGIN_PASSWORD`. That
/// registry re-read is unique to this seam; the tokio seam inherits the process
/// env only.
pub(crate) fn scrub_credential_env_pty(cmd: &mut portable_pty::CommandBuilder) {
    for name in CREDENTIAL_VALUE_ENV_VARS {
        cmd.env_remove(name);
    }
    apply_model_gateway_env_pty(cmd);
}

/// Twin of [`apply_model_gateway_env_std`] for this seam's `Command` type.
fn apply_model_gateway_env_pty(cmd: &mut portable_pty::CommandBuilder) {
    let plan = crate::model_gateway::live_child_env_plan();
    for name in &plan.remove {
        cmd.env_remove(name);
    }
    for (k, v) in &plan.set {
        cmd.env(k, v);
    }
}

/// Strip [`CREDENTIAL_VALUE_ENV_VARS`] from a tokio child's environment.
///
/// Twin of [`scrub_credential_env_pty`] over one of the other two `Command`
/// types the spawn seams use. All three wrappers read the SAME name list so the
/// seams cannot drift.
pub(crate) fn scrub_credential_env_tokio(cmd: &mut tokio::process::Command) {
    for name in CREDENTIAL_VALUE_ENV_VARS {
        cmd.env_remove(name);
    }
    apply_model_gateway_env_tokio(cmd);
}

/// Twin of [`apply_model_gateway_env_std`] for this seam's `Command` type.
fn apply_model_gateway_env_tokio(cmd: &mut tokio::process::Command) {
    let plan = crate::model_gateway::live_child_env_plan();
    for name in &plan.remove {
        cmd.env_remove(name);
    }
    for (k, v) in &plan.set {
        cmd.env(k, v);
    }
}

/// Strip [`CREDENTIAL_VALUE_ENV_VARS`] from a `std::process::Command` child's
/// environment.
///
/// Third and last of the wrappers, for the blocking seams
/// (`claude_session::{session, runner}`, `ai_provider::{process, claude_cli}`).
/// Takes `&mut` rather than a builder-style `Command` so it also fits the
/// `&mut std::process::Command` call site in
/// `ai_provider::process::spawn_and_wait_with_doctor`, which never owns the
/// command it prepares.
///
/// `std::process::Command::env_remove` records the name as *cleared* in the
/// child's env override map, which suppresses the value the child would
/// otherwise inherit from this process — it is not merely "decline to set".
/// `tokio::process::Command` is a wrapper over this same type and inherits the
/// behaviour, which is why the two functions are one-liners over one const.
pub(crate) fn scrub_credential_env_std(cmd: &mut std::process::Command) {
    for name in CREDENTIAL_VALUE_ENV_VARS {
        cmd.env_remove(name);
    }
    apply_model_gateway_env_std(cmd);
}

/// The variable that turns on Python UTF-8 mode; see
/// [`session::TerminalSession::apply_python_utf8_default`] (the PTY seam) and
/// [`apply_python_utf8_default_std`] (the headless seams).
pub(crate) const PYTHONUTF8_ENV: &str = "PYTHONUTF8";

/// Whether a headless spawn seam must set `PYTHONUTF8=1`: on Windows only,
/// and only when neither the caller (an explicit `env` / `env_remove` on the
/// command) nor the runner's own environment already decided it.
///
/// The same rule as the PTY seam's
/// [`session::TerminalSession::apply_python_utf8_default`] (plan
/// `2026-11-08-plan-stamp-and-pr-body-publish-doors-trust-a-corrupted-input-file`
/// Phase 3). A `std::process::Command`, unlike a PTY `CommandBuilder`, does not
/// seed its env map from the process, so "already set" has two halves here: the
/// command's own explicit entries and the inherited process env. Pure, so it is
/// testable on every host.
pub(crate) fn python_utf8_default_needed(
    is_windows: bool,
    caller_decided: bool,
    inherited: Option<&std::ffi::OsStr>,
) -> bool {
    is_windows && !caller_decided && inherited.is_none()
}

/// Whether `cmd` carries an explicit `PYTHONUTF8` entry (set or removed).
/// Windows env names are case-insensitive, so the match ignores case.
fn caller_decided_python_utf8(cmd: &std::process::Command) -> bool {
    cmd.get_envs()
        .any(|(k, _)| k.eq_ignore_ascii_case(PYTHONUTF8_ENV))
}

/// Apply the Windows `PYTHONUTF8=1` default to a headless `std` spawn seam —
/// every seam that also carries the non-interactive git posture, because each
/// spawns a `claude` whose helpers run Python. Order-independent: it never
/// overwrites a value the caller set, before or after this call.
pub(crate) fn apply_python_utf8_default_std(cmd: &mut std::process::Command) {
    let inherited = std::env::var_os(PYTHONUTF8_ENV);
    if python_utf8_default_needed(
        cfg!(windows),
        caller_decided_python_utf8(cmd),
        inherited.as_deref(),
    ) {
        cmd.env(PYTHONUTF8_ENV, "1");
    }
}

/// Twin of [`apply_python_utf8_default_std`] for the tokio seams.
pub(crate) fn apply_python_utf8_default_tokio(cmd: &mut tokio::process::Command) {
    let inherited = std::env::var_os(PYTHONUTF8_ENV);
    if python_utf8_default_needed(
        cfg!(windows),
        caller_decided_python_utf8(cmd.as_std()),
        inherited.as_deref(),
    ) {
        cmd.env(PYTHONUTF8_ENV, "1");
    }
}

/// Test-only assertion: a headless spawn seam applied the Windows
/// `PYTHONUTF8=1` default — set on Windows when the test process inherits no
/// value, absent otherwise. Shared by the per-seam tests so dropping the call
/// from any seam reddens that seam's test on the Windows CI leg.
#[cfg(test)]
pub(crate) fn assert_python_utf8_default_std(cmd: &std::process::Command, seam: &str) {
    let got = cmd
        .get_envs()
        .find(|(k, _)| k.eq_ignore_ascii_case(PYTHONUTF8_ENV))
        .and_then(|(_, v)| v.map(|v| v.to_string_lossy().to_string()));
    let expected =
        (cfg!(windows) && std::env::var_os(PYTHONUTF8_ENV).is_none()).then(|| "1".to_string());
    assert_eq!(
        got, expected,
        "{seam}: the Windows PYTHONUTF8=1 default is not applied as expected"
    );
}

/// [`assert_python_utf8_default_std`] over a `tokio::process::Command`.
#[cfg(test)]
pub(crate) fn assert_python_utf8_default_tokio(cmd: &tokio::process::Command, seam: &str) {
    assert_python_utf8_default_std(cmd.as_std(), seam);
}

/// The model-gateway half of the child env posture
/// ([`crate::model_gateway::live_child_env_plan`]): on an install that declares
/// a gateway, the child runs under the gateway config dir with
/// `ANTHROPIC_BASE_URL` set and env-borne vendor credentials removed. It runs
/// inside the scrub, which every seam calls LAST, so it overrides any
/// subscription-account `CLAUDE_CONFIG_DIR` pin set earlier in the seam. A
/// no-op without a gateway.
fn apply_model_gateway_env_std(cmd: &mut std::process::Command) {
    let plan = crate::model_gateway::live_child_env_plan();
    for name in &plan.remove {
        cmd.env_remove(name);
    }
    for (k, v) in &plan.set {
        cmd.env(k, v);
    }
}

/// Test-only assertion: every [`CREDENTIAL_VALUE_ENV_VARS`] name is marked for
/// removal on a `std::process::Command` built by a production seam.
///
/// Shared by the per-seam call-site tests so each seam asserts the SAME
/// property against the SAME name list — a name added to the const is
/// immediately required at every seam rather than at whichever ones someone
/// remembered to update.
#[cfg(test)]
pub(crate) fn assert_credentials_scrubbed_std(cmd: &std::process::Command, seam: &str) {
    let envs: Vec<(String, bool)> = cmd
        .get_envs()
        .map(|(k, v)| (k.to_string_lossy().to_string(), v.is_none()))
        .collect();
    for name in CREDENTIAL_VALUE_ENV_VARS {
        assert!(
            envs.iter().any(|(k, cleared)| k == *name && *cleared),
            "{seam}: {name} is not marked for removal — the credential scrub \
             is missing from this spawn seam's env construction"
        );
    }
}

/// Test-only twin of [`assert_credentials_scrubbed_std`] for the tokio seams.
#[cfg(test)]
pub(crate) fn assert_credentials_scrubbed_tokio(cmd: &tokio::process::Command, seam: &str) {
    assert_credentials_scrubbed_std(cmd.as_std(), seam);
}

/// Test-only twin of [`assert_credentials_scrubbed_std`] for the PTY seam.
///
/// `CommandBuilder` keeps base env and overrides in ONE map, so a scrubbed name
/// is simply ABSENT rather than present-and-cleared. Seed the values before
/// calling the seam under test, or this assertion passes vacuously.
#[cfg(test)]
pub(crate) fn assert_credentials_scrubbed_pty(cmd: &portable_pty::CommandBuilder, seam: &str) {
    for name in CREDENTIAL_VALUE_ENV_VARS {
        assert!(
            cmd.get_env(name).is_none(),
            "{seam}: {name} survived — the credential scrub is missing from \
             this spawn seam's env construction"
        );
    }
}

/// The attributable source marker prefixed to [`runner_context`]'s briefing.
///
/// Shape: `[source: <package>/runner_context@<version>+<git-sha>]`. The git SHA
/// comes from `QONTINUI_GIT_SHA` (baked by `build.rs`, the same stamp `/health`
/// and the fleet drift check report) because `CARGO_PKG_VERSION` alone moves
/// only once per release — every locally-built runner on the fleet would
/// otherwise claim the same version. On a source-tarball build with no git the
/// SHA component is the literal `unknown`.
///
/// Exposed so consumers can recognize the marker without retyping the literal.
pub const RUNNER_CONTEXT_SOURCE_MARKER: &str = concat!(
    "[source: ",
    env!("CARGO_PKG_NAME"),
    "/runner_context@",
    env!("CARGO_PKG_VERSION"),
    "+",
    env!("QONTINUI_GIT_SHA"),
    "]"
);

/// Render the "you are inside the Qontinui Runner" briefing appended to the
/// system prompt of every `claude` session the runner hosts.
///
/// # This function is a RENDERER, not the text
///
/// The briefing's source of truth is a coord prompt document —
/// `session_briefing/runner-session` — which an operator edits at
/// `/admin/coord/prompt-documents` with a version log, a diff and a
/// restore-to-default (plan
/// `2026-08-20-runner-session-briefing-versioned-and-operator-editable`). The
/// compiled-in text in [`builtin_briefing_body`] is a labelled **FALLBACK**,
/// deliberately allowed to age and drift; it is NOT a mirror of the document
/// and must never be read as the authority on what a session was told.
///
/// What this function does, synchronously and with **zero I/O** (it runs on the
/// spawn path):
///
/// 1. line 1 — [`RUNNER_CONTEXT_SOURCE_MARKER`], byte-identical, always;
/// 2. line 2 — the provenance label, e.g.
///    `[briefing: coord session_briefing/runner-session v7]` or
///    `[briefing: builtin-fallback]`;
/// 3. the key-addressed header lines: `[coord-credential: …]` when the
///    runner's credential is not live, then `[served-corpus: …]`, always —
///    see [`crate::served_corpus`];
/// 4. the base body: the cached coord document with the closed placeholder
///    vocabulary substituted, or the builtin;
/// 5. the fleet-gated plan-capture clause, on the same condition as before.
///
/// The spawn-path I/O this render needs is done by the SEAM, not here: each
/// seam measures its workdir with the bounded [`crate::served_corpus::probe`]
/// (the terminal spawn starts [`crate::served_corpus::probe_start`] early and
/// joins it) and passes the result in as `served`, exactly as it passes
/// `coord_mcp`.
///
/// Every degradation — coord unreachable, unpaired runner, absent document, a
/// body that fails the render-time guard — falls back to the builtin and SAYS
/// so on line 2. The one thing that must never happen is claiming a coord
/// version while serving the builtin.
///
/// Both launch paths render from here so they can never drift:
///   - Interactive panes (a human types `claude`) read it via the
///     `QONTINUI_RUNNER_CONTEXT` env var that [`session`] injects at spawn; the
///     `shell-integration.{ps1,bash,zsh}` wrapper passes it to
///     `--append-system-prompt`.
///   - Autonomous direct-exec spawns (gate continuations, fleet/batch, the
///     looping-agent supervisor) never source shell integration, so they
///     inject it into the argv directly via
///     `agent_runtime::build_continuation_claude_command`.
///
/// On BOTH paths the text may instead reach `claude` inside a composed
/// `--append-system-prompt-file` that appends the tenant's cached policy body
/// after it ([`crate::session::spawn_prompt`]). That composition happens in the
/// CARRIER, never here: this function's output is unchanged and still carries
/// no policy content.
///
/// Pull-first lean protocol (session-autonomy-fabric Phase 5): this briefing
/// carries PROTOCOL + LINKS, never policy content. Policy/playbook bodies live
/// in coord's versioned prompt documents and are fetched on demand, so editing
/// a policy never requires a runner release. It also carries NO narration
/// instructions — transparency is structural (tool calls land in the
/// transcript). Making the briefing itself an editable document is NOT licence
/// to grow it: the 16 KiB render-time ceiling is a bound on the damage, never a
/// target.
///
/// It carries NO tenant/agent identity — an RCE-class invariant (a prompt must
/// never cross tenants). **Be precise about what kind of guarantee that now
/// is.** While the text was a static format string the invariant was
/// STRUCTURAL: there was no way to interpolate an identity. With an editable
/// body it is ENFORCED — by coord's write-time validator and again by this
/// crate's render-time guard, which refuses a body carrying a named identity
/// key or a UUID-shaped literal. That is a weaker class of guarantee,
/// deliberately accepted, and it is the reason enforcement lives at BOTH ends
/// rather than one. Tenant scoping comes from the device JWT the fetch is made
/// with and from `(tenant_id, kind, name)` — never from the text.
///
/// Attributable source marker (part of the contract): the FIRST line of the
/// appended briefing is always [`RUNNER_CONTEXT_SOURCE_MARKER`]. An instruction
/// with no attributable source cannot mandate or forbid agent behavior (e.g.
/// spawns — incident coord #1242), so every consumer of this briefing can trace
/// it back to this function and the build that emitted it. Both delivery paths
/// above inherit the marker automatically because they render from this single
/// function. Note this is the first line of the text the runner *appends* — the
/// harness's own system prompt still precedes it.
///
/// The marker line is **equality**, not a prefix, and the provenance label is
/// therefore its own SECOND line rather than a same-line suffix: several tests
/// in this crate assert line-1 equality, and `/whereami` parses line 1 for the
/// spawn SHA with no hex shape-guard, so a suffix would silently corrupt an
/// external parser instead of failing loudly. The marker is also runner-owned:
/// an editable body that opens with a `[source: …]` line is refused by the
/// render-time guard, so it can never be forged from a document.
///
/// # Conditional clauses
///
/// TWO trailing clauses are gated, on different things, and neither gate is
/// the document that supplies its text:
///
/// 1. **plan capture** — a FLEET dial (below). The dial is the authorization;
///    the coord document is only the content, so creating a row must never by
///    itself turn an instruction on for a whole tenant.
/// 2. **coord memory** — a PER-SESSION PROVISIONING OUTCOME, supplied by the
///    caller as [`crate::coord_mcp::CoordMcpDelivery`] and never re-derived
///    here. The seam that decides what a session is given is the only place
///    that knows; a runner-level property (the old
///    `coord_mcp_deliverable()`, `resolve_bound_api_port().is_some()`) is true
///    on every healthy runner and so told sessions holding NO reachable
///    coord-mcp that "the tools are live" — measured 2026-08-21, plan
///    `2026-08-21-memory-clause-liveness-gate-is-coarser-than-the-session`.
///    The outcome is passed IN rather than probed precisely because the honest
///    per-session answer needs `workdir_declares_coord_mcp`, which reads a
///    file, and this function must do no I/O. Three renderings:
///    `Provisioned` gets the assertive [`memory_clause`]; `WorkdirDeclared`
///    and `Unknown` get [`memory_clause_conditional`], which asserts no
///    liveness; `Unprovisioned` gets nothing. Unlike everything else here both
///    clauses are compiled-in ONLY, deliberately: see the note at their call
///    site.
///
/// The first, in full: the plan/prompt **capture** protocol is
/// appended only when [`crate::mcp::fleet_policy_poller::effective_plan_capture_level`]
/// reads `record` (plan `2026-08-10-plan-and-prompt-library-in-web` Phase 4).
/// `record` is the domain default — the resting value, the value after a
/// no-row answer, and the value on an unpaired or offline runner that has
/// never polled (operator decision 2026-09-24, matching coord's
/// `PLAN_CAPTURE_DEFAULT`). At `off` — an explicit tenant row, or an
/// unrecognised level — the clause is ABSENT. The read is a synchronous lock
/// read, never I/O: this function runs on the spawn path.
///
/// The clause obeys the same protocol-and-links-only contract as the rest of
/// this briefing — endpoints and a pointer to the coord prompt document, with
/// the long form (what counts as which kind, how to phrase a title, the worked
/// selection example) living in that document, not here.
///
/// ## Ordering constraint the toggle does NOT enforce
///
/// The clause names `:{api_port}/plan-library/*`, which are served by the same
/// plan's Phase 3 (`mcp::plan_library`). The fleet dial is a coord-side data
/// row, so an operator CAN set `plan_capture=record` against a runner build
/// that predates those routes, and every session on it would then be told to
/// POST to a 404. Nothing in this function can detect that — the level says the
/// tenant wants capture, not that this binary can serve it. Two things bound
/// the blast radius rather than remove it: the level is `off` everywhere until
/// an operator deliberately flips it, and Phase 3's write routes are themselves
/// behind an off-by-default capability flag, so turning the instruction on and
/// opening the door are two separate operator acts. **Flip the dial only for a
/// fleet whose runners carry the routes.**
///
/// The SECOND of those acts is no longer a dead end for the session: the clause
/// names the qontinui-web door the loopback route forwards to
/// (`{{web_api_base}}`), and says what a 403 naming
/// `QONTINUI_PLAN_LIBRARY_WRITE` means — use the backend door, and record any
/// refusal as DEFERRED-WITH-CAUSE rather than as "capture is impossible" (plan
/// `2026-09-02-plan-capture-briefing-names-a-door-that-is-off`).
pub fn runner_context(
    api_port: u16,
    coord_mcp: crate::coord_mcp::CoordMcpDelivery,
    served: &crate::served_corpus::ServedCorpus,
) -> String {
    use crate::coord_mcp::CoordMcpDelivery;
    use crate::mcp::fleet_policy_poller::{BRIEFING_PLAN_CAPTURE_CLAUSE, BRIEFING_RUNNER_SESSION};
    use crate::mcp::session_briefing;

    // Coord HTTP base for the tool-less fallback links. Resolved the same way
    // every coord proxy route resolves it (COORD_HTTP_URL env → active
    // profile → localhost fallback) so the prompt never disagrees with the
    // runner's own coord client.
    let (coord_url, _coord_base_source) = crate::coord_mcp::coord_base_url_with_source();
    let api_base = session_briefing::runner_api_base(api_port);
    // The qontinui-web backend base for `{{web_api_base}}` — the door the
    // capture clause sends a session to when the runner's own write door is
    // switched off. Resolved ONCE here, by the same resolver the runner's
    // plan-library forwarder dials, so `resolve` below stays a pure cache
    // read + substitution.
    let web_base = session_briefing::web_api_base();

    // The base body: the cached coord document, or the compiled-in fallback.
    // Pure cache read + string substitution — no I/O, no await.
    let base = session_briefing::resolve(
        BRIEFING_RUNNER_SESSION,
        &builtin_briefing_body(api_port, &coord_url),
        &api_base,
        &coord_url,
        &web_base,
    );

    // Line 2 collects the provenance of every DOCUMENT-BACKED block in this
    // render, so `head -2` answers "which text am I running under". The
    // plan-capture clause is a separate document with its own version, and a
    // render that named only the base would leave half the injected text
    // unattributed.
    //
    // The memory clause below is deliberately absent from line 2: it is
    // compiled-in only, so a token for it would read `builtin` on every render
    // forever — noise on the one line that has to stay worth reading.
    let mut provenance = base.provenance.line();

    let mut briefing = String::new();

    // Fleet-gated clause. Read synchronously from the poller's process-global
    // cache — the domain default `record` before the first successful poll, on
    // a no-row answer, on an unpaired runner and on a poisoned lock (a 401/404
    // keeps last-good), so the default is "clause present"; only an explicit
    // `off` row or an unrecognised level omits it. Unlike the data write paths
    // this does NOT wait for coord's first answer — it is an instruction, not
    // a publish.
    if crate::mcp::fleet_policy_poller::effective_plan_capture_level()
        == crate::mcp::fleet_policy_poller::PLAN_CAPTURE_RECORD
    {
        let clause = session_briefing::resolve(
            BRIEFING_PLAN_CAPTURE_CLAUSE,
            &plan_capture_clause_body(api_port, &coord_url, &web_base),
            &api_base,
            &coord_url,
            &web_base,
        );
        provenance.push_str(&format!(" [clause: {}]", clause.provenance.describe()));
        briefing.push_str("\n\n");
        briefing.push_str(&clause.text);
    }

    // Provisioning-gated clause, on the PER-SESSION outcome the caller hands
    // in. No I/O and no re-derivation here — this function runs on the spawn
    // path, and the seam that provisions a session is the only place that knows
    // what it got.
    //
    // Deliberately NOT a `session_briefing` document, and therefore carrying no
    // provenance token: its wording is load-bearing EVIDENCE, not an editorial
    // choice. `memory_clause`'s own docs record that it is the winning arm of a
    // measured two-arm A/B, verbatim — "reword it and the evidence no longer
    // applies to what ships". Making it operator-editable would hand that
    // guarantee away for the one clause whose entire justification IS the
    // measurement. Moving it to coord is a separate decision with its own
    // evidence bar, and it is not this plan.
    match coord_mcp {
        // The runner materialized coord-mcp for THIS session: the measured
        // assertive arm, byte-identical to what the A/B shipped.
        CoordMcpDelivery::Provisioned => briefing.push_str(&memory_clause()),
        // Liveness is genuinely unknown — the workdir declares a coord-mcp the
        // runner neither wrote nor probed, or this call site has no session at
        // all. Say so instead of asserting either way; silence here would
        // re-strand memory on what is, on this fleet, the common path.
        CoordMcpDelivery::WorkdirDeclared | CoordMcpDelivery::Unknown => {
            briefing.push_str(&memory_clause_conditional())
        }
        // Nothing was provisioned: a session that cannot reach the tools is
        // never told to use them, and keeps the local-file fallback.
        CoordMcpDelivery::Unprovisioned => {}
    }

    // Line 3, when and only when there is something to say: the runner's own
    // coord-credential posture (plan `2026-09-12-runner-loads-with-an-expired-
    // coord-credential-and-tells-nobody`, Phase 3b).
    let credential = coord_credential_briefing_line()
        .map(|l| format!("{l}\n"))
        .unwrap_or_default();

    // The served-corpus header line, ALWAYS present: which `.claude/` this
    // session was served, its drift as of the last fetch, and whether its files
    // are this build's bundle (plan `2026-09-03-served-corpus-provenance-at-spawn`).
    // Measured by the SEAM and handed in, like `coord_mcp`; rendering it is a
    // pure format. It follows the conditional credential line, so it is line 3
    // or line 4 — readers address it by its `[served-corpus: ` key, never by
    // position.
    let served = served.render_line();

    format!(
        "{RUNNER_CONTEXT_SOURCE_MARKER}\n{provenance}\n{credential}{served}\n{}{briefing}",
        base.text
    )
}

/// The session briefing's `[coord-credential: <posture> since <ts>]` line, or
/// `None` when there is nothing to report.
///
/// **Why the session is told at all.** In the incident every session the runner
/// spawned worked normally and had no coord access, and nothing anywhere said
/// so: `.mcp.json` was valid, the MCP server started, and the first `coord_*`
/// call came back as a credential error the client latched for the session's
/// lifetime. A session that reads this line knows, at birth, that the fault is
/// the RUNNER's credential and not its own transport — so it routes to a
/// credential-free door instead of re-provisioning something that was never
/// broken.
///
/// Two silences, and they are different:
///
/// * **`live` — nothing to say.** The common case, and a line on every healthy
///   spawn would train every reader to skip it.
/// * **UNKNOWN (no refresher pass has concluded yet) — nothing KNOWN to say.**
///   Emitting a posture here would be inventing one; the absent line means
///   "unknown", exactly as the absent `.coord-mcp-status` breadcrumb does.
///
/// `expiring` DOES print, unlike the breadcrumb and the local 401, which fire
/// on `!can_answer()`. Those two are refusals and must not fire on a credential
/// that still works; this is one line of information, and "your runner is
/// mid-rotation" is worth a session knowing when its next call is the one that
/// lands in the gap.
///
/// Zero I/O, per this module's spawn-path contract: one uncontended mutex read.
fn coord_credential_briefing_line() -> Option<String> {
    use crate::mcp::device_jwt_refresher::CoordCredentialPosture;
    let status = crate::mcp::device_jwt_refresher::coord_credential_posture()?;
    if status.posture == CoordCredentialPosture::Live {
        return None;
    }
    let since = chrono::DateTime::<chrono::Utc>::from_timestamp(status.since, 0)
        .map(|t| t.to_rfc3339_opts(chrono::SecondsFormat::Secs, true))
        .unwrap_or_else(|| status.since.to_string());
    Some(format!(
        "[coord-credential: {} since {since}]",
        status.posture.as_str()
    ))
}

/// The compiled-in FALLBACK briefing body — everything after the marker and
/// provenance lines.
///
/// Not the source of truth (see [`runner_context`]): it is what the runner
/// injects when coord has never been reached, when the document is absent or
/// unauthorized, or when the served body fails the render-time guard. It is
/// allowed to age relative to `session_briefing/runner-session`; that drift is
/// harmless precisely because line 2 always says which one was used.
///
/// Kept as a `format!` over `api_port` + `coord_url` rather than moved to the
/// placeholder vocabulary: this text never travels over the wire, so it has no
/// reason to carry `{{tokens}}` a human would then have to mentally expand.
pub(crate) fn builtin_briefing_body(api_port: u16, coord_url: &str) -> String {
    // The HTTP fallbacks below name `/coord/agent-prompt-documents`, coord's
    // device/agent (`require_jwt`) door — NOT the sibling
    // `/coord/prompt-documents`, which is the OPERATOR door and 403s a device
    // JWT (documented at length on `mcp::continuation_verdict`'s rules URL and
    // in `prompt_library`'s module docs). The briefing named the operator door
    // until 2026-08-19, which meant the one WRITTEN escape hatch for a session
    // whose coord MCP tools are masked was dead on arrival — it 403s exactly
    // when it is needed. `policy/session-protocol` Step 0 names the agent door
    // for this reason; the briefing now agrees with it.
    // (plan `2026-08-08-runner-enforced-policy-pull.md` Phase 1.8)
    format!(
        "You are running inside the Qontinui Runner — an autonomous multi-agent \
development environment. Runner HTTP API: http://127.0.0.1:{api_port}.

You work autonomously. No human is watching this session; do not wait for \
human replies or pause for approval you can resolve yourself.

Policies and playbooks are pull-first documents, not baked into this prompt. \
Discover them via the coord MCP tools: coord_list_prompt_documents (names + \
descriptions, cheap) and coord_get_prompt_document (full body on demand). \
HTTP fallback if those tools are unavailable: \
GET {coord_url}/coord/agent-prompt-documents (list, optional ?kind= filter) and \
GET {coord_url}/coord/agent-prompt-documents/{{kind}}/{{name}}.

When you would ask the user a question: fetch the relevant policy and DECIDE, \
recording it via coord_request_policy / coord_record_decision. Only a \
question a human must answer goes to coord_ask_question — after asking, you \
will be left alone until it is answered.

When no policy clause covers a decision and you apply a category-default tier \
to proceed, report the gap so a clause can be authored: \
coord_ask_question(policy_gap={{category, proposed_clause, tier_applied}}). \
With tier_applied set it records non-blocking (pre-answered) — you do not wait.

Report status transitions via coord_report_status \
(working | blocked | waiting_human | finished), always passing \
claude_code_session_id = $CLAUDE_CODE_SESSION_ID. Set finished only after \
cleanup (worktrees, branches) is done; to mark yourself finished, run \
/finish-session.

Before starting new work, check the communal work ledger so you do not \
duplicate a peer: coord_who_is_working_on, then coord_declare_intent to \
record your own scope.

If context runs low, act BEFORE exhaustion: request a handoff \
(coord_request_handoff) or spawn a continuation session seeded with a \
summary via POST http://127.0.0.1:{api_port}/sessions/spawn."
    )
}

/// The plan/prompt capture clause — PROTOCOL + LINKS ONLY — as coord stores it,
/// placeholders and all.
///
/// This template IS the seed text of `session_briefing/plan-capture-clause`:
/// the compiled-in fallback below renders it through the same
/// [`crate::mcp::session_briefing::substitute`] the coord body goes through, so
/// the two can differ ONLY in placeholder-vs-literal, by construction. Reword
/// it here and re-seed coord in the same change.
///
/// What it may contain: what to save (the closed `kind` vocabulary — the API
/// accepts `investigation_report`, never "findings report"), when to save it,
/// BOTH doors that reach the store, HOW THE LOOPBACK DOOR IS AUTHORIZED (the
/// coord-mcp proxy nonce, as `Authorization: Bearer <nonce>`, and the
/// `401 COORD_MCP_PROXY_UNAUTHORIZED` a request without one takes), what each
/// refusal from it means, and the instruction to record the provenance edge.
/// What it may NOT contain: policy prose, rationale, kind-selection heuristics,
/// or any tenant/agent identity. The long form is the
/// `agent_playbook/plan-capture` coord prompt
/// document this clause links to, so editing it never requires a runner
/// release (the pull-first lean protocol this whole briefing follows).
///
/// Plan: `2026-09-02-plan-capture-briefing-names-a-door-that-is-off`.
pub(crate) const PLAN_CAPTURE_CLAUSE_TEMPLATE: &str =
    "Plan-library capture is ON for this fleet. Save the work artifacts you \
author to the plan library: investigation prompts, plan-authoring \
prompts, implementation prompts, investigation reports, diagnostics, \
handoffs and plans — `kind` is exactly one of `investigation_prompt | \
plan_authoring_prompt | implementation_prompt | investigation_report | \
diagnostic | handoff | plan`; nothing else is accepted. Write each one \
when you author it, and again when its status changes; record the \
provenance edge every time, not only the artifact. The runner's loopback \
door is the PRIMARY route: `POST \
{{runner_api_base}}/plan-library/artifacts` records an artifact (edges \
may ride inline), `POST {{runner_api_base}}/plan-library/links` records \
an edge between two existing artifacts. The proxy nonce is that door's \
authorization — send this session's coord-mcp proxy nonce from its \
`.mcp.json` as `Authorization: Bearer <nonce>`. A request without a \
registered nonce answers `401 COORD_MCP_PROXY_UNAUTHORIZED`, which means \
the header is missing or stale, NOT that capture is off. The door \
publishes its own live contract on the ungated read `GET \
{{runner_api_base}}/plan-library/search` — `writeEnabled`, \
`writeRequiresNonce`, `writeKillSwitchEngaged`, `writeDialLevel`, \
`writeInstruction`, `writeContract` — so every refusal below can be \
diagnosed without taking one, and when that block and this clause \
disagree, it is current and this clause is stale. A `403` naming \
`QONTINUI_PLAN_LIBRARY_WRITE` is this machine's kill switch; a `403` \
pointing at `/admin/coord/plan-library` is the tenant dial. Never set \
the flag yourself. If no runner door is reachable at all, the backend \
door it forwards to takes the same writes with the device JWT the runner \
holds (`~/.qontinui/coord-device-jwt`, or minted from the runner's UI \
Bridge): `POST {{web_api_base}}/api/v1/plan-library` (the artifact text \
field is `body`; upsert on kind+slug+source_repo; the artifact comes \
back nested under `artifact`) and `POST \
{{web_api_base}}/api/v1/plan-library/<artifact id>/edges` (the far end \
is `to_id`). Do NOT carry the runner's `/plan-library/artifacts` and \
`/plan-library/links` paths across to that host — neither exists there, \
both answer `405`, and reading that `405` as \"capture is impossible\" is \
the exact false conclusion this clause exists to stop. A refusal from \
both doors is DEFERRED-WITH-CAUSE, recorded in a finding [policy: \
coordination `briefing-mandated-door-that-answers-disabled`] — never a \
sentence in a PR body saying capture is impossible. The write contract, \
what each refusal means, and the silent-failure traps: \
`coord_get_prompt_document(kind=\"agent_playbook\", name=\"plan-capture\")`, \
or `GET \
{{coord_http_base}}/coord/agent-prompt-documents/agent_playbook/plan-capture`.";

/// The compiled-in FALLBACK render of [`PLAN_CAPTURE_CLAUSE_TEMPLATE`]:
/// `{{runner_api_base}}` → `http://127.0.0.1:{api_port}`, `{{coord_http_base}}`
/// → `coord_url`, `{{web_api_base}}` → `web_api_base`.
///
/// Returned as a BARE paragraph with no leading blank line: [`runner_context`]
/// owns the paragraph separator, so the coord document and this fallback
/// compose identically and neither can disturb the source marker on line 1.
///
/// Like [`builtin_briefing_body`], this is the FALLBACK for
/// `session_briefing/plan-capture-clause`, not its source of truth. The fleet
/// dial stays the AUTHORIZATION (see the ordering note on [`runner_context`]);
/// the document is only the content.
pub(crate) fn plan_capture_clause_body(
    api_port: u16,
    coord_url: &str,
    web_api_base: &str,
) -> String {
    crate::mcp::session_briefing::substitute(
        PLAN_CAPTURE_CLAUSE_TEMPLATE,
        &crate::mcp::session_briefing::runner_api_base(api_port),
        coord_url,
        web_api_base,
    )
}

/// The coord-memory clause — PROTOCOL + LINKS ONLY.
///
/// Plan: `2026-08-05-runner-memory-injection-and-tenant-fail-closed` Phase 4.
///
/// ## Why this exists
///
/// Coord-backed session memory is provisioned into every runner-spawned session
/// (the per-session `.mcp.json` / `QONTINUI_MCP_CONFIG` seam, with
/// `coord_memory_record` + `coord_memory_search` allowlisted) but nothing ever
/// told a session to USE it. Claude Code's built-in file-memory directive won
/// uncontested, so sessions wrote local topic files that — since the memory
/// cutover retired the runner's up-federation — now reach coord by nothing.
///
/// ## Why an appended system prompt is enough
///
/// Measured, not assumed (plan Phase 1, 2026-08-18): a two-arm A/B differing
/// ONLY in the presence of this text. With it, the session recorded to coord
/// (`memory_id 889da044-…`) and wrote **zero** local `.md` files; without it,
/// the same prompt in the same shape wrote a topic file plus the `MEMORY.md`
/// index line and never reached coord. The wording below is the arm that won,
/// verbatim — reword it and the evidence no longer applies to what ships.
///
/// ## Contracts inherited from [`runner_context`]
///
/// - **Protocol + links only.** No policy prose; bodies live in coord.
/// - **No tenant/agent identity.** Tenant rides the CREDENTIAL (the proxy injects
///   the session's device JWT and coord binds `tenant_id` from the token claim,
///   never from a request argument), so naming a tenant here would be both
///   inert and an invitation for the model to try to set one. That omission is
///   deliberate — do not "helpfully" add it.
/// - **Leading blank line** so it appends as a new paragraph and can never
///   disturb [`RUNNER_CONTEXT_SOURCE_MARKER`] on line 1.
fn memory_clause() -> String {
    "

Session memory is coord-backed in this session, and the tools are live. Author \
memories with the coord_memory_record MCP tool INSTEAD of writing local memory \
files, and recall with coord_memory_search INSTEAD of reading a local memory \
directory. Search is full-text: query it with the target record's own literal \
words rather than a paraphrase, and note the argument is query_text."
        .to_string()
}

/// The coord-memory clause for a session whose coord-mcp LIVENESS IS UNKNOWN —
/// same protocol + links, but asserting nothing about whether the tools answer.
///
/// Plan: `2026-08-21-memory-clause-liveness-gate-is-coarser-than-the-session`.
///
/// Rendered for [`crate::coord_mcp::CoordMcpDelivery::WorkdirDeclared`] (the
/// working directory declares its own coord-mcp, so the runner deliberately
/// injected nothing and never probed what is there) and for
/// [`crate::coord_mcp::CoordMcpDelivery::Unknown`] (no session exists at this
/// call site, or the outcome is settled downstream).
///
/// ## This is NOT the A/B-measured string, and does not claim to be
///
/// [`memory_clause`] is the winning arm of a measured two-arm A/B and ships
/// UNCHANGED on the `Provisioned` path — that evidence is untouched by this
/// function's existence. This variant has no measurement behind its wording,
/// and it does not need one, because the comparison it wins is against
/// SILENCE, not against the measured arm: suppressing the directive entirely
/// whenever the runner did not provision would kill it on the COMMON path
/// here (a workspace root that declares coord-mcp is the ordinary case), which
/// re-strands session memory in local files exactly as the parent plan
/// measured. A conditional instruction on that path is strictly more than
/// nothing; an assertive one would be a claim the runner cannot support.
///
/// Every contract [`memory_clause`] inherits from [`runner_context`] applies
/// here identically: protocol + links only, NO tenant/agent identity, and a
/// leading blank line so the clause appends as a new paragraph and can never
/// disturb [`RUNNER_CONTEXT_SOURCE_MARKER`] on line 1.
fn memory_clause_conditional() -> String {
    "

Session memory may be coord-backed in this session: this runner did not \
provision the memory tools for you, and the working directory declares its own \
coord-mcp server whose liveness the runner has not checked. If the \
coord_memory_record and coord_memory_search MCP tools are available, author and \
recall memories with them INSTEAD of writing and reading local memory files; if \
they are not, fall back to local memory files. Search is full-text: query it \
with the target record's own literal words rather than a paraphrase, and note \
the argument is query_text."
        .to_string()
}

/// Strip ANSI escape sequences from text for readable scrollback previews.
///
/// This is the runner's ONE **outbound** ANSI stripper: the Tauri command
/// surface (`commands::terminal`), the MCP HTTP API (`mcp::terminals`), title
/// sanitization (`transcript::sanitize_title`) and the Playwright reporter
/// parser (`playwright::parser`) all call it. It is deliberately NOT the
/// inbound neutralizer ([`session::sanitize_submit_body`], which must PRESERVE
/// escapes so a pasted build log survives) and NOT the PTY-boundary
/// interceptor ([`vt_sanitize`], which classifies and mostly passes through).
/// Three different contracts, three functions — do not "unify" them.
///
/// ## What is consumed
///
/// - **CSI** — `ESC [ <params/intermediates> <final>`, where the final byte is
///   the ECMA-48 range `0x40..=0x7E`. Terminating on `is_ascii_alphabetic()`
///   instead (the pre-2026-08-28 behaviour) ran straight past a
///   bracketed-paste marker — `ESC [ 200 ~`, whose final byte `~` is 0x7E and
///   not a letter — and ate the pasted body up to the next letter anywhere in
///   the buffer.
/// - **String sequences** — OSC (`ESC ]`), DCS (`ESC P`), SOS (`ESC X`),
///   PM (`ESC ^`) and APC (`ESC _`), each running to BEL or ST (`ESC \`) via
///   [`vt_sanitize::find_string_terminator`]. Accepting only BEL made an
///   ST-terminated OSC swallow the entire rest of the buffer; treating the
///   other four as two-byte escapes leaked their payloads as literal text.
/// - **Two-byte escapes** — `ESC <one byte>`.
///
/// ## What an UNTERMINATED sequence does
///
/// Nothing is consumed beyond the `ESC` byte itself, so the remainder of the
/// buffer is emitted as ordinary text (its own control bytes still filtered).
/// This is a READ path over a buffer that is routinely cut mid-sequence:
/// leaking one escape's literal characters is strictly better than silently
/// deleting everything after it, which is what a scan-to-end-of-buffer does.
///
/// ## Everything else
///
/// Printable characters and `\n` / `\r` / `\t` survive; other control bytes are
/// dropped. Scanning is byte-oriented, which is sound because escape sequences
/// are ASCII-only: no byte of a multi-byte UTF-8 character (all `>= 0x80`) can
/// match a CSI final byte, a BEL or an `ESC`, so a sequence boundary never
/// lands inside a character and non-ASCII text outside sequences round-trips
/// byte-identically.
pub fn strip_ansi(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut result = String::with_capacity(text.len());
    // Start of the current run of ordinary (non-escape) bytes. Runs are flushed
    // lazily so each is copied in one go rather than a character at a time.
    let mut run_start = 0usize;
    let mut i = 0usize;

    while i < bytes.len() {
        if bytes[i] != ESC_BYTE {
            i += 1;
            continue;
        }
        push_visible_run(&mut result, &bytes[run_start..i]);
        i += match scan_escape_sequence(&bytes[i..]) {
            Some(len) => len,
            // Unterminated: consume the ESC alone and let the rest be text.
            None => 1,
        };
        run_start = i;
    }
    push_visible_run(&mut result, &bytes[run_start..]);

    result
}

/// `ESC`, the introducer every sequence [`strip_ansi`] recognizes starts with.
const ESC_BYTE: u8 = 0x1b;

/// Length of the escape sequence starting at `s[0]` (which must be `ESC`), or
/// `None` when that sequence is not terminated anywhere in `s`.
fn scan_escape_sequence(s: &[u8]) -> Option<usize> {
    debug_assert_eq!(s.first(), Some(&ESC_BYTE));
    match s.get(1) {
        // CSI: parameter/intermediate bytes, then a final byte in 0x40..=0x7E.
        Some(b'[') => (2..s.len())
            .find(|&i| (0x40..=0x7e).contains(&s[i]))
            .map(|i| i + 1),
        // OSC / DCS / SOS / PM / APC — string sequences, terminated by BEL or
        // ST. `find_string_terminator` also recovers from a malformed bare ESC
        // inside the payload by ending the sequence there, so a stray ESC can
        // never make this run off into the rest of the stream.
        Some(b']' | b'P' | b'X' | b'^' | b'_') => vt_sanitize::find_string_terminator(s, 2),
        // Two-byte escape: ESC + one final byte.
        Some(_) => Some(2),
        // A bare trailing ESC — there is nothing after it to consume.
        None => Some(1),
    }
}

/// Append `run` — a slice of the source string lying between escape sequences —
/// to `out`, dropping control bytes other than `\n`, `\r` and `\t`.
///
/// Every byte of a multi-byte UTF-8 character is `>= 0x80` and so is never
/// dropped, and the slice boundaries are `ESC` bytes, so every copied segment
/// is valid UTF-8 and `from_utf8_lossy` borrows instead of allocating.
fn push_visible_run(out: &mut String, run: &[u8]) {
    let mut seg_start = 0usize;
    for (idx, &b) in run.iter().enumerate() {
        if b >= b' ' || b == b'\n' || b == b'\r' || b == b'\t' {
            continue;
        }
        out.push_str(&String::from_utf8_lossy(&run[seg_start..idx]));
        seg_start = idx + 1;
    }
    out.push_str(&String::from_utf8_lossy(&run[seg_start..]));
}

#[cfg(test)]
mod tests {
    use super::{
        apply_python_utf8_default_std, apply_python_utf8_default_tokio, python_utf8_default_needed,
        PYTHONUTF8_ENV,
    };
    use super::{
        memory_clause, memory_clause_conditional, plan_capture_clause_body, runner_context,
        scrub_credential_env_pty, scrub_credential_env_std, scrub_credential_env_tokio,
        spawn_seam_api_port, strip_ansi, CREDENTIAL_VALUE_ENV_VARS, PLAN_CAPTURE_CLAUSE_TEMPLATE,
        RUNNER_CONTEXT_SOURCE_MARKER,
    };
    use crate::coord_mcp::CoordMcpDelivery;

    /// The headless seams' `PYTHONUTF8` rule (plan
    /// `2026-11-08-plan-stamp-and-pr-body-publish-doors-trust-a-corrupted-input-file`
    /// Phase 3, extended past the PTY seam): set only on Windows, and never
    /// over a caller's explicit entry or an inherited value.
    #[test]
    fn python_utf8_default_needed_only_on_windows_when_undecided() {
        let zero = std::ffi::OsStr::new("0");
        assert!(python_utf8_default_needed(true, false, None));
        assert!(!python_utf8_default_needed(true, true, None), "caller wins");
        assert!(
            !python_utf8_default_needed(true, false, Some(zero)),
            "an inherited PYTHONUTF8=0 wins"
        );
        assert!(
            !python_utf8_default_needed(false, false, None),
            "not off Windows"
        );
    }

    /// A caller's explicit entry — in any case, and a removal too — is never
    /// overwritten by the headless seam helper.
    #[test]
    fn apply_python_utf8_default_std_keeps_a_caller_entry() {
        let mut cmd = std::process::Command::new("dummy");
        cmd.env("pythonutf8", "0");
        apply_python_utf8_default_std(&mut cmd);
        let entries: Vec<_> = cmd
            .get_envs()
            .filter(|(k, _)| k.eq_ignore_ascii_case(PYTHONUTF8_ENV))
            .map(|(k, v)| (k.to_os_string(), v.map(|v| v.to_os_string())))
            .collect();
        assert_eq!(
            entries,
            vec![("pythonutf8".into(), Some("0".into()))],
            "the caller's entry must be the only one"
        );

        let mut removed = tokio::process::Command::new("dummy");
        removed.env_remove(PYTHONUTF8_ENV);
        apply_python_utf8_default_tokio(&mut removed);
        assert!(
            removed
                .as_std()
                .get_envs()
                .all(|(k, v)| !k.eq_ignore_ascii_case(PYTHONUTF8_ENV) || v.is_none()),
            "an explicit removal must stay a removal"
        );
    }
    use crate::mcp::fleet_policy_poller::{
        briefing_for_test, pin_plan_capture_level_for_test, BriefingProvenance,
        BRIEFING_PLAN_CAPTURE_CLAUSE, BRIEFING_RUNNER_SESSION, PLAN_CAPTURE_RECORD,
    };
    use crate::served_corpus::ServedCorpus;

    /// Hold the coord-credential posture at UNKNOWN for the life of the guard.
    ///
    /// [`runner_context`] renders a `[coord-credential: …]` line from a
    /// PROCESS-GLOBAL cell, and `cargo test` runs this binary's tests on
    /// parallel threads — so any test that asserts on the render's SHAPE (line
    /// 2, a byte-identical body, the absence of a clause) is racing every test
    /// that publishes a posture unless both take this lock. The two
    /// byte-identical anchors below are the ones that would actually break.
    fn quiet_credential_posture() -> crate::test_env::TestLockGuard {
        let guard = crate::mcp::device_jwt_refresher::posture_test_lock();
        crate::mcp::device_jwt_refresher::reset_coord_credential_posture_for_test();
        guard
    }

    // =======================================================================
    // Session credential-env scrub (plan
    // 2026-08-07-runner-context-visibility-and-session-env-secret-hygiene)
    // =======================================================================

    /// The list is the contract. Assert membership by name so removing an entry
    /// is a deliberate, reviewed act rather than a silent regression that only
    /// shows up as a password in someone's transcript.
    #[test]
    fn credential_env_list_covers_the_three_known_plaintext_passwords() {
        for expected in [
            "QONTINUI_OPERATOR2_PASSWORD",
            "QONTINUI_TEST_LOGIN_PASSWORD",
            "QONTINUI_TEST_AUTO_LOGIN_PASSWORD",
        ] {
            assert!(
                CREDENTIAL_VALUE_ENV_VARS.contains(&expected),
                "{expected} must be scrubbed from every session env"
            );
        }
    }

    /// Identifiers must NOT be scrubbed: `*_EMAIL` / `*_USERNAME` name an
    /// account rather than authenticating one, and in-crate + skill consumers
    /// read them (`commands/setup_wizard.rs:52`). Guards against someone
    /// "hardening" the list into a breakage.
    #[test]
    fn credential_env_list_excludes_identifier_variables() {
        for name in CREDENTIAL_VALUE_ENV_VARS {
            assert!(
                !name.ends_with("_EMAIL") && !name.ends_with("_USERNAME"),
                "{name} is an identifier, not a credential value — do not scrub it"
            );
        }
    }

    /// Every listed name must actually look like a credential VALUE. Cheap
    /// tripwire against the list drifting into a general-purpose env denylist.
    #[test]
    fn credential_env_list_entries_are_credential_values() {
        for name in CREDENTIAL_VALUE_ENV_VARS {
            assert!(
                name.contains("PASSWORD")
                    || name.contains("SECRET")
                    || name.contains("TOKEN")
                    || name.contains("_KEY"),
                "{name} does not read as a credential value"
            );
        }
    }

    /// Behavioural: on the PTY seam the scrub must remove an INHERITED value,
    /// not merely decline to set one. `CommandBuilder` seeds its env map from
    /// the process env at construction, so seeding then scrubbing exercises
    /// exactly the production case.
    #[test]
    fn scrub_removes_inherited_values_from_a_pty_command() {
        // Premise guard. Seeding below uses `cmd.env(...)` rather than mutating
        // the process env (racy, and `unsafe` on newer editions), which is only
        // equivalent to the production case because `CommandBuilder` keeps base
        // env and overrides in ONE map. If a future portable-pty stopped seeding
        // in `new()`, the child would inherit the parent env directly at spawn,
        // `env_remove` would become a no-op, and the rest of this test would
        // still pass — a silent security regression. Assert the premise.
        assert!(
            portable_pty::CommandBuilder::new("dummy")
                .get_env("PATH")
                .is_some()
                || portable_pty::CommandBuilder::new("dummy")
                    .get_env("Path")
                    .is_some(),
            "portable-pty no longer seeds the base env in new() — \
             env_remove is now a no-op at the PTY seam"
        );

        let mut cmd = portable_pty::CommandBuilder::new("dummy");
        for name in CREDENTIAL_VALUE_ENV_VARS {
            cmd.env(name, "hunter2");
        }
        cmd.env("QONTINUI_TEST_AUTO_LOGIN_EMAIL", "operator@example.com");

        scrub_credential_env_pty(&mut cmd);

        for name in CREDENTIAL_VALUE_ENV_VARS {
            assert!(cmd.get_env(name).is_none(), "{name} survived the PTY scrub");
        }
        assert_eq!(
            cmd.get_env("QONTINUI_TEST_AUTO_LOGIN_EMAIL")
                .and_then(|v| v.to_str()),
            Some("operator@example.com"),
            "the identifier must survive — skills read it"
        );
    }

    /// Behavioural twin on the tokio seam. `tokio::process::Command` records a
    /// removal as `(key, None)` in its env overrides, which is what suppresses
    /// the inherited value at spawn.
    #[test]
    fn scrub_records_removals_on_a_tokio_command() {
        let mut cmd = tokio::process::Command::new("dummy");
        cmd.env("QONTINUI_TEST_AUTO_LOGIN_EMAIL", "operator@example.com");

        scrub_credential_env_tokio(&mut cmd);

        let envs: Vec<(String, Option<String>)> = cmd
            .as_std()
            .get_envs()
            .map(|(k, v)| {
                (
                    k.to_string_lossy().to_string(),
                    v.map(|v| v.to_string_lossy().to_string()),
                )
            })
            .collect();

        for name in CREDENTIAL_VALUE_ENV_VARS {
            assert!(
                envs.iter().any(|(k, v)| k == *name && v.is_none()),
                "{name} is not marked for removal on the tokio seam"
            );
        }
        assert!(
            envs.iter()
                .any(|(k, v)| k == "QONTINUI_TEST_AUTO_LOGIN_EMAIL"
                    && v.as_deref() == Some("operator@example.com")),
            "the identifier must survive — skills read it"
        );
    }

    /// Behavioural twin on the blocking `std::process::Command` seam. A prior
    /// `env(name, …)` must be REPLACED by the cleared marker, not left standing:
    /// that is what proves the wrapper suppresses an inherited value rather than
    /// merely declining to add one.
    #[test]
    fn scrub_records_removals_on_a_std_command() {
        let mut cmd = std::process::Command::new("dummy");
        for name in CREDENTIAL_VALUE_ENV_VARS {
            cmd.env(name, "hunter2");
        }
        cmd.env("QONTINUI_TEST_AUTO_LOGIN_EMAIL", "operator@example.com");

        scrub_credential_env_std(&mut cmd);

        let envs: Vec<(String, Option<String>)> = cmd
            .get_envs()
            .map(|(k, v)| {
                (
                    k.to_string_lossy().to_string(),
                    v.map(|v| v.to_string_lossy().to_string()),
                )
            })
            .collect();

        for name in CREDENTIAL_VALUE_ENV_VARS {
            assert!(
                envs.iter().any(|(k, v)| k == *name && v.is_none()),
                "{name} is not marked for removal on the std seam"
            );
            assert!(
                !envs
                    .iter()
                    .any(|(k, v)| k == *name && v.as_deref() == Some("hunter2")),
                "{name} still carries its value on the std seam"
            );
        }
        assert!(
            envs.iter()
                .any(|(k, v)| k == "QONTINUI_TEST_AUTO_LOGIN_EMAIL"
                    && v.as_deref() == Some("operator@example.com")),
            "the identifier must survive — skills read it"
        );
    }

    /// A distinctive fragment of the capture clause. Deliberately an ENDPOINT,
    /// not a prose phrase: prose gets reworded, the route is the contract.
    const CLAUSE_MARKER: &str = "/plan-library/artifacts";

    /// The attributability contract: the briefing's FIRST line is always the
    /// source marker naming this package, its version and the build's git SHA,
    /// so any consumer of the injected system prompt can trace the instruction
    /// back to its origin (incident coord #1242).
    #[test]
    fn runner_context_starts_with_attributable_source_marker() {
        // `runner_context` renders line 3 from the PROCESS-GLOBAL coord
        // credential posture, which a sibling test may publish at any moment;
        // this pins it quiet so that line is absent for this render.
        let _cred_quiet = quiet_credential_posture();
        // Pinned even though the assertion holds at either level: this test
        // renders the same process-global-dependent string as the clause tests,
        // and running it in an undefined level state is the kind of latent race
        // that only shows up once someone strengthens the assertion.
        let _pin = pin_plan_capture_level_for_test("off");
        let briefing = runner_context(
            9876,
            CoordMcpDelivery::Unprovisioned,
            &ServedCorpus::unknown("test"),
        );
        assert_eq!(
            briefing.lines().next(),
            Some(RUNNER_CONTEXT_SOURCE_MARKER),
            "the source marker must be the first line of the briefing"
        );
    }

    /// The briefing's advertised HTTP fallback must name coord's DEVICE/AGENT
    /// door. `/coord/prompt-documents/*` is the operator door: it resolves
    /// tenancy from a verified Cognito operator context and 403s the device JWT
    /// a runner session carries. Naming it made the one written escape hatch
    /// for a masked-tools session dead on arrival — it fails exactly when it is
    /// needed, and fails with an auth error that looks like a permissions
    /// problem rather than a wrong-URL one.
    /// (plan `2026-08-08-runner-enforced-policy-pull.md` Phase 1.8)
    #[test]
    fn briefing_http_fallback_names_the_agent_door_not_the_operator_door() {
        // `runner_context` renders line 3 from the PROCESS-GLOBAL coord
        // credential posture, which a sibling test may publish at any moment;
        // this pins it quiet so that line is absent for this render.
        let _cred_quiet = quiet_credential_posture();
        let _pin = pin_plan_capture_level_for_test("off");
        let briefing = runner_context(
            9876,
            CoordMcpDelivery::Unprovisioned,
            &ServedCorpus::unknown("test"),
        );
        assert!(
            briefing.contains("/coord/agent-prompt-documents (list, optional ?kind= filter)"),
            "the list fallback must be the agent door: {briefing}"
        );
        assert!(
            briefing.contains("/coord/agent-prompt-documents/{kind}/{name}"),
            "the single-document fallback must be the agent door: {briefing}"
        );
        // The negative is the load-bearing half: `agent-prompt-documents`
        // CONTAINS `prompt-documents`, so match on the full path segment.
        assert!(
            !briefing.contains("/coord/prompt-documents"),
            "the operator door 403s a device JWT and must never be advertised: {briefing}"
        );
    }

    /// The same invariant, for the arm the three assertions above can no longer
    /// reach. Once the body is a coord document those assertions only prove the
    /// BUILTIN is clean — an operator edit could re-open the bug
    /// `2026-08-08` Phase 1.8 fixed and every one of them would still pass. So
    /// the guarantee moved into the render-time guard: an edited body naming
    /// the operator door is REFUSED and the builtin renders instead.
    ///
    /// Coord rejects the same body at write time (Phase 2 step 6). Both ends,
    /// deliberately: coord has more than one write door, and a runner that
    /// renders whatever it is handed has no structural guarantee left at the
    /// point where the prompt is actually built.
    #[test]
    fn an_edited_body_naming_the_operator_door_is_refused_at_render() {
        // `runner_context` renders line 3 from the PROCESS-GLOBAL coord
        // credential posture, which a sibling test may publish at any moment;
        // this pins it quiet so that line is absent for this render.
        let _cred_quiet = quiet_credential_posture();
        let pin = pin_plan_capture_level_for_test("off");
        pin.set_briefing(
            BRIEFING_RUNNER_SESSION,
            briefing_for_test(
                "Fetch policy over GET https://coord.example.com/coord/prompt-documents",
                12,
                BriefingProvenance::Coord,
            ),
        );

        let briefing = runner_context(
            9876,
            CoordMcpDelivery::Unprovisioned,
            &ServedCorpus::unknown("test"),
        );
        assert!(
            !briefing.contains("/coord/prompt-documents"),
            "an edited body must not be able to advertise the operator door: {briefing}"
        );
        assert!(
            briefing.contains("[briefing: builtin-fallback (rejected coord v12)]"),
            "the refusal must be visible on line 2: {briefing}"
        );
    }

    /// The marker must actually discriminate builds — a bare package/version
    /// stamp moves only once per release, so every locally-built runner on the
    /// fleet would attribute to the same string. Guards the `+<git-sha>`
    /// component against being dropped back to `CARGO_PKG_VERSION` alone.
    #[test]
    fn source_marker_carries_build_identity() {
        let expected = format!(
            "[source: {}/runner_context@{}+{}]",
            env!("CARGO_PKG_NAME"),
            env!("CARGO_PKG_VERSION"),
            env!("QONTINUI_GIT_SHA"),
        );
        assert_eq!(RUNNER_CONTEXT_SOURCE_MARKER, expected);
    }

    // =======================================================================
    // The fleet-gated plan-capture clause (plan
    // 2026-08-10-plan-and-prompt-library-in-web, Phase 4)
    // =======================================================================

    /// At `off` the clause must be ABSENT. `off` is the resting value, the
    /// value after a coord 404/401, and the value on an unpaired or offline
    /// runner — so this is the arm that runs on every runner until an operator
    /// deliberately turns the fleet dial. An instruction with no live
    /// authorization must not appear in a system prompt.
    #[test]
    fn plan_capture_clause_is_absent_at_level_off() {
        // `runner_context` renders line 3 from the PROCESS-GLOBAL coord
        // credential posture, which a sibling test may publish at any moment;
        // this pins it quiet so that line is absent for this render.
        let _cred_quiet = quiet_credential_posture();
        let _pin = pin_plan_capture_level_for_test("off");

        let briefing = runner_context(
            9876,
            CoordMcpDelivery::Unprovisioned,
            &ServedCorpus::unknown("test"),
        );
        assert!(
            !briefing.contains(CLAUSE_MARKER),
            "the capture clause must not appear at level off"
        );
        assert!(!briefing.contains("/plan-library/links"));
        assert!(!briefing
            .to_lowercase()
            .contains("plan-library capture is on"));
        // The rest of the briefing is unaffected — this is an APPENDED clause,
        // not a replacement.
        assert!(briefing.contains("Qontinui Runner"));
        // …and the attributability contract still holds with the clause off.
        assert_eq!(
            briefing.lines().next(),
            Some(RUNNER_CONTEXT_SOURCE_MARKER),
            "the source marker must remain the first line at level off"
        );
    }

    /// At `record` the clause is present, and carries the things it is
    /// contracted to carry: what to save (the API's own kind vocabulary), when,
    /// BOTH doors with the exact endpoints, what a 403 from the loopback door
    /// means, and the provenance edge. Everything else stays in the linked
    /// coord document.
    ///
    /// Scope note since the clause became editable: these literal phrases pin
    /// the BUILTIN fallback, which is what this test renders (nothing is cached
    /// under the pin). They are no longer a statement about whatever a tenant
    /// has edited `session_briefing/plan-capture-clause` to say — that body is
    /// bounded by the render-time guard, not by this list. What did NOT change
    /// is the authorization: the fleet dial still decides whether ANY clause
    /// appears, so `plan_capture_clause_is_absent_at_level_off` below remains a
    /// statement about every render.
    #[test]
    fn plan_capture_clause_is_present_at_level_record() {
        // `runner_context` renders line 3 from the PROCESS-GLOBAL coord
        // credential posture, which a sibling test may publish at any moment;
        // this pins it quiet so that line is absent for this render.
        let _cred_quiet = quiet_credential_posture();
        let _pin = pin_plan_capture_level_for_test(PLAN_CAPTURE_RECORD);

        let briefing = runner_context(
            9876,
            CoordMcpDelivery::Unprovisioned,
            &ServedCorpus::unknown("test"),
        );

        // The runner door, on the loopback API port the caller passed.
        assert!(briefing.contains("http://127.0.0.1:9876/plan-library/artifacts"));
        assert!(briefing.contains("http://127.0.0.1:9876/plan-library/links"));
        // The backend door the runner forwards to, on the base the runner
        // itself resolves — never a bare literal.
        let web = crate::mcp::session_briefing::web_api_base();
        assert!(!web.is_empty() && !web.ends_with('/'), "web base: {web:?}");
        assert!(briefing.contains(&format!("{web}/api/v1/plan-library")));
        assert!(briefing.contains(&format!("{web}/api/v1/plan-library/<artifact id>/edges")));
        // The loopback door is the PRIMARY route, and its authorization is
        // stated: without the nonce header a session takes a 401 the old
        // wording never described, and reported as a shut door.
        assert!(briefing.contains("PRIMARY route"));
        assert!(briefing.contains("Authorization: Bearer <nonce>"));
        assert!(briefing.contains("401 COORD_MCP_PROXY_UNAUTHORIZED"));
        // Both 403s, by name, so neither is guessed at.
        assert!(briefing.contains("QONTINUI_PLAN_LIBRARY_WRITE"));
        assert!(briefing.contains("/admin/coord/plan-library"));
        // And the warning that keeps the backend fallback from manufacturing a
        // false "capture is impossible" out of a 405.
        assert!(briefing.contains("405"));
        // WHAT to save — every kind, in prose AND as the API's own `kind`
        // vocabulary. "findings report" was never a kind the API accepted.
        for kind in [
            "investigation prompts",
            "plan-authoring prompts",
            "implementation prompts",
            "investigation reports",
            "diagnostics",
            "handoffs",
            "plans",
        ] {
            assert!(briefing.contains(kind), "clause must name `{kind}`");
        }
        assert!(briefing.contains(
            "`investigation_prompt | plan_authoring_prompt | implementation_prompt \
             | investigation_report | diagnostic | handoff | plan`"
        ));
        assert!(!briefing.contains("findings report"));
        // WHEN — on authoring and on status change.
        assert!(briefing.contains("when you author it"));
        assert!(briefing.contains("status changes"));
        // The provenance edge back to the source artifact.
        assert!(briefing.contains("provenance edge"));
        // A refusal is a recorded finding, never a PR-body shrug.
        assert!(briefing.contains("DEFERRED-WITH-CAUSE"));
        // LINKS, not policy prose: the long form is a coord prompt document.
        assert!(briefing.contains("coord_get_prompt_document"));
        // The AGENT door — the operator door 403s a device JWT, so a link to it
        // is a link a session cannot follow.
        assert!(briefing.contains("/coord/agent-prompt-documents/agent_playbook/plan-capture"));
        // Every placeholder rendered.
        assert!(
            !briefing.contains("{{"),
            "a placeholder survived: {briefing}"
        );

        // The marker contract survives an appended clause.
        assert_eq!(
            briefing.lines().next(),
            Some(RUNNER_CONTEXT_SOURCE_MARKER),
            "the source marker must remain the first line at level record"
        );
    }

    /// The compiled-in fallback clause on its own, with every base a distinct
    /// literal so each placeholder is provably rendered from ITS argument: no
    /// stale "findings report" kind, both doors, the playbook link, no
    /// surviving `{{`.
    #[test]
    fn plan_capture_fallback_clause_names_both_doors_and_the_playbook() {
        let clause =
            plan_capture_clause_body(9876, "https://coord.example.com", "https://web.example.com");
        assert!(!clause.contains("findings report"), "{clause}");
        assert!(clause.contains("`POST http://127.0.0.1:9876/plan-library/artifacts`"));
        assert!(clause.contains("`POST http://127.0.0.1:9876/plan-library/links`"));
        assert!(clause.contains("`POST https://web.example.com/api/v1/plan-library`"));
        assert!(clause
            .contains("`POST https://web.example.com/api/v1/plan-library/<artifact id>/edges`"));
        assert!(clause.contains("QONTINUI_PLAN_LIBRARY_WRITE"));
        assert!(clause
            .contains("coord_get_prompt_document(kind=\"agent_playbook\", name=\"plan-capture\")"));
        assert!(clause.contains(
            "`GET https://coord.example.com/coord/agent-prompt-documents/agent_playbook/plan-capture`"
        ));
        assert!(!clause.contains("{{"), "a placeholder survived: {clause}");
        assert!(!clause.contains('\n'), "the clause is one bare paragraph");
        // The fallback is the template with the placeholders swapped for the
        // three arguments and nothing else — the lockstep contract with the
        // coord seed, stated from this side.
        assert_eq!(
            clause,
            PLAN_CAPTURE_CLAUSE_TEMPLATE
                .replace("{{runner_api_base}}", "http://127.0.0.1:9876")
                .replace("{{coord_http_base}}", "https://coord.example.com")
                .replace("{{web_api_base}}", "https://web.example.com")
        );
    }

    /// A level that is neither `off` nor `record` is not an authorization.
    /// Guards against the other fleet-policy domain's vocabulary (`observe` /
    /// `gate`) or a typo being read as "on-ish, close enough".
    #[test]
    fn an_unrecognised_level_does_not_inject_the_clause() {
        // `runner_context` renders line 3 from the PROCESS-GLOBAL coord
        // credential posture, which a sibling test may publish at any moment;
        // this pins it quiet so that line is absent for this render.
        let _cred_quiet = quiet_credential_posture();
        let pin = pin_plan_capture_level_for_test("off");
        for level in ["observe", "gate", "recording", "RECORD ", "", "on"] {
            pin.set(level);
            let briefing = runner_context(
                9876,
                CoordMcpDelivery::Unprovisioned,
                &ServedCorpus::unknown("test"),
            );
            assert!(
                !briefing.contains(CLAUSE_MARKER),
                "level `{level}` must not inject the clause"
            );
        }
    }

    /// The clause carries NO tenant or agent identity — an RCE-class invariant
    /// of this briefing (a prompt must never cross tenants). The clause names
    /// routes and a document, and the org comes from the device JWT the runner
    /// attaches to the write, never from the prompt.
    ///
    /// Scope note, REWRITTEN now that the clause is an editable document. This
    /// test used to lean on an upstream structural guarantee — "the clause is a
    /// static format string whose only inputs are `api_port` and the coord base
    /// URL" — and moving the body into coord DESTROYS that guarantee. It is a
    /// weaker class of assurance, deliberately accepted, and it is the single
    /// strongest argument for enforcing at both ends.
    ///
    /// So this test now pins the BUILTIN (nothing is cached under the pin), and
    /// `an_edited_body_carrying_identity_is_refused_at_render` below covers the
    /// arm it can no longer reach. Coord rejects the same shapes at write time.
    #[test]
    fn the_clause_carries_no_tenant_or_agent_identity() {
        // `runner_context` renders line 3 from the PROCESS-GLOBAL coord
        // credential posture, which a sibling test may publish at any moment;
        // this pins it quiet so that line is absent for this render.
        let _cred_quiet = quiet_credential_posture();
        let _pin = pin_plan_capture_level_for_test(PLAN_CAPTURE_RECORD);

        let briefing = runner_context(
            9876,
            CoordMcpDelivery::Unprovisioned,
            &ServedCorpus::unknown("test"),
        );
        for forbidden in [
            "tenant_id",
            "organization_id",
            "agent_id",
            "device_id",
            "scope_key",
        ] {
            assert!(
                !briefing.contains(forbidden),
                "the briefing must not carry `{forbidden}`"
            );
        }
    }

    // ---- Phase 4: the coord-memory clause ----

    #[test]
    fn memory_clause_starts_with_a_blank_line_so_it_never_touches_line_one() {
        // The source-marker contract: the clause appends as a NEW paragraph.
        // If this regresses, the marker stops being the first line of the
        // briefing and the attribution contract (incident coord #1242) breaks.
        assert!(
            memory_clause().starts_with(
                "

"
            ),
            "clause must open with a blank line, got: {:?}",
            crate::str_utils::truncate_str(&memory_clause(), 20)
        );
    }

    #[test]
    fn memory_clause_names_both_tools_and_the_search_argument() {
        let c = memory_clause();
        assert!(
            c.contains("coord_memory_record"),
            "authoring tool must be named"
        );
        assert!(
            c.contains("coord_memory_search"),
            "recall tool must be named"
        );
        // Phase 1 found `query` silently errors; the clause must say `query_text`.
        assert!(
            c.contains("query_text"),
            "the search argument must be named"
        );
    }

    #[test]
    fn memory_clause_has_no_collapsed_whitespace_runs() {
        // Regression guard for a real defect caught in review: a multi-line Rust
        // string literal whose `\` line-continuations go missing silently keeps
        // compiling, but ships the source indentation INSIDE the string — the
        // model then receives "resolve its          tenant". Substring assertions
        // do not catch it, because the words are all still there.
        let c = memory_clause();
        let body = c.trim_start_matches('\n');
        assert!(
            !body.contains("  "),
            "clause carries a collapsed whitespace run (lost line continuation): {body:?}"
        );
        assert!(
            !body.contains('\n'),
            "clause body must be one paragraph — a raw newline means a continuation was dropped"
        );
    }

    #[test]
    fn memory_clause_carries_no_tenant_identity() {
        // RCE-class invariant inherited from `runner_context`: tenant rides the
        // credential, never the prompt.
        let c = memory_clause().to_lowercase();
        assert!(
            !c.contains("tenant"),
            "clause must not mention tenancy: {c}"
        );
        assert!(
            !c.contains("tenant_id"),
            "clause must not carry a tenant id"
        );
    }

    #[test]
    fn memory_clause_conditional_carries_no_tenant_identity() {
        // The same RCE-class invariant, on the variant that ships on the common
        // path. A second string is a second place for identity to leak.
        let c = memory_clause_conditional().to_lowercase();
        assert!(
            !c.contains("tenant"),
            "conditional clause must not mention tenancy: {c}"
        );
        assert!(
            !c.contains("tenant_id"),
            "conditional clause must not carry a tenant id"
        );
    }

    #[test]
    fn memory_clause_conditional_starts_with_a_blank_line_so_it_never_touches_line_one() {
        // Same source-marker contract as `memory_clause`: the clause appends as
        // a NEW paragraph, so it can never become line 1 of the briefing.
        assert!(
            memory_clause_conditional().starts_with(
                "

"
            ),
            "conditional clause must open with a blank line, got: {:?}",
            crate::str_utils::truncate_str(&memory_clause_conditional(), 20)
        );
    }

    #[test]
    fn memory_clause_conditional_names_both_tools_and_the_search_argument() {
        let c = memory_clause_conditional();
        assert!(
            c.contains("coord_memory_record"),
            "authoring tool must be named"
        );
        assert!(
            c.contains("coord_memory_search"),
            "recall tool must be named"
        );
        assert!(
            c.contains("query_text"),
            "the search argument must be named"
        );
    }

    #[test]
    fn memory_clause_conditional_has_no_collapsed_whitespace_runs() {
        // Same lost-line-continuation guard as `memory_clause`: a dropped `\`
        // still compiles and ships the source indentation inside the string.
        let c = memory_clause_conditional();
        let body = c.trim_start_matches('\n');
        assert!(
            !body.contains("  "),
            "conditional clause carries a collapsed whitespace run: {body:?}"
        );
        assert!(
            !body.contains('\n'),
            "conditional clause body must be one paragraph"
        );
    }

    /// The MEASURED sentence, spelled out here rather than derived from
    /// `memory_clause()`. A test that renders through the function it checks
    /// cannot see that function being reworded, and this literal is the whole
    /// evidentiary claim — the winning arm of the two-arm A/B, verbatim.
    const MEASURED_LIVENESS_SENTENCE: &str =
        "Session memory is coord-backed in this session, and the tools are live.";

    /// `Provisioned` — the runner materialized coord-mcp for THIS session, so
    /// the assertive measured arm ships, byte-for-byte.
    #[test]
    fn provisioned_renders_the_measured_assertive_memory_clause() {
        // `runner_context` renders line 3 from the PROCESS-GLOBAL coord
        // credential posture, which a sibling test may publish at any moment;
        // this pins it quiet so that line is absent for this render.
        let _cred_quiet = quiet_credential_posture();
        let _pin = pin_plan_capture_level_for_test("off");
        let briefing = runner_context(
            9876,
            CoordMcpDelivery::Provisioned,
            &ServedCorpus::unknown("test"),
        );
        assert!(
            briefing.contains("coord_memory_record"),
            "a provisioned session must be told to author with the tool: {briefing}"
        );
        assert!(
            briefing.contains(MEASURED_LIVENESS_SENTENCE),
            "the measured arm must ship verbatim on the provisioned path: {briefing}"
        );
    }

    /// `WorkdirDeclared` — the cwd declares a coord-mcp the runner neither
    /// wrote nor probed. THE POINT OF THE WHOLE PLAN: the directive still
    /// appears (silence here re-strands memory on the common path), but the
    /// runner must not assert a liveness it never checked. Measured 2026-08-21:
    /// a session on exactly this arm was told "the tools are live" while its
    /// cwd's `.mcp.json` answered 401.
    #[test]
    fn workdir_declared_renders_the_conditional_clause_and_asserts_no_liveness() {
        // `runner_context` renders line 3 from the PROCESS-GLOBAL coord
        // credential posture, which a sibling test may publish at any moment;
        // this pins it quiet so that line is absent for this render.
        let _cred_quiet = quiet_credential_posture();
        let _pin = pin_plan_capture_level_for_test("off");
        let briefing = runner_context(
            9876,
            CoordMcpDelivery::WorkdirDeclared,
            &ServedCorpus::unknown("test"),
        );
        assert!(
            briefing.contains("coord_memory_record"),
            "the directive must still reach a workdir-declared session: {briefing}"
        );
        assert!(
            !briefing.contains("and the tools are live"),
            "an unprobed session must never be told the tools are live: {briefing}"
        );
        assert!(
            !briefing.contains(MEASURED_LIVENESS_SENTENCE),
            "the assertive sentence must be absent on the unprobed arm: {briefing}"
        );
    }

    /// `Unprovisioned` — this session was given nothing, so it is never told
    /// the tools exist and keeps the local-file fallback (fail to ABSENT).
    #[test]
    fn unprovisioned_renders_no_memory_clause_at_all() {
        // `runner_context` renders line 3 from the PROCESS-GLOBAL coord
        // credential posture, which a sibling test may publish at any moment;
        // this pins it quiet so that line is absent for this render.
        let _cred_quiet = quiet_credential_posture();
        let _pin = pin_plan_capture_level_for_test("off");
        let briefing = runner_context(
            9876,
            CoordMcpDelivery::Unprovisioned,
            &ServedCorpus::unknown("test"),
        );
        assert!(
            !briefing.contains("coord_memory_record"),
            "ungated briefing leaked the memory directive: {briefing}"
        );
        assert!(
            !briefing.contains("coord_memory_search"),
            "ungated briefing leaked the recall tool: {briefing}"
        );
    }

    /// `Unknown` — no per-session outcome is available (the operator panel, a
    /// render upstream of the seam that decides). Same rendering as
    /// `WorkdirDeclared`: say what is true, which is that liveness is unknown.
    #[test]
    fn unknown_renders_the_conditional_clause() {
        // `runner_context` renders line 3 from the PROCESS-GLOBAL coord
        // credential posture, which a sibling test may publish at any moment;
        // this pins it quiet so that line is absent for this render.
        let _cred_quiet = quiet_credential_posture();
        let _pin = pin_plan_capture_level_for_test("off");
        let briefing = runner_context(
            9876,
            CoordMcpDelivery::Unknown,
            &ServedCorpus::unknown("test"),
        );
        assert!(
            briefing.ends_with(&memory_clause_conditional()),
            "Unknown must render the conditional variant: {briefing}"
        );
        assert!(
            !briefing.contains(MEASURED_LIVENESS_SENTENCE),
            "Unknown must not assert liveness: {briefing}"
        );
    }

    #[test]
    fn memory_clause_appends_cleanly_onto_a_briefing() {
        // `runner_context` renders line 3 from the PROCESS-GLOBAL coord
        // credential posture, which a sibling test may publish at any moment;
        // this pins it quiet so that line is absent for this render.
        let _cred_quiet = quiet_credential_posture();
        // Composition check: the marker survives, and the clause lands whole.
        let _pin = pin_plan_capture_level_for_test("off");
        let composed = format!(
            "{}{}",
            runner_context(
                9876,
                CoordMcpDelivery::Unprovisioned,
                &ServedCorpus::unknown("test")
            ),
            memory_clause()
        );
        assert!(
            composed.starts_with(RUNNER_CONTEXT_SOURCE_MARKER),
            "source marker must still open the composed briefing"
        );
        assert!(composed.contains("coord_memory_search"));
    }

    /// The RCE-class invariant, rebuilt as an explicit render-time scan for the
    /// editable arm: a body carrying a named identity key OR a bare UUID-shaped
    /// literal is refused, and the builtin renders. The UUID half is what the
    /// old named-field scan admitted it could not see.
    #[test]
    fn an_edited_body_carrying_identity_is_refused_at_render() {
        // `runner_context` renders line 3 from the PROCESS-GLOBAL coord
        // credential posture, which a sibling test may publish at any moment;
        // this pins it quiet so that line is absent for this render.
        let _cred_quiet = quiet_credential_posture();
        let pin = pin_plan_capture_level_for_test(PLAN_CAPTURE_RECORD);
        for (label, bad) in [
            ("named key", "your agent_id is attached to every write"),
            (
                "bare uuid",
                "you are agent 01a01eb4-718a-7303-825a-94ec0d0ade91",
            ),
        ] {
            pin.set_briefing(
                BRIEFING_PLAN_CAPTURE_CLAUSE,
                briefing_for_test(bad, 5, BriefingProvenance::Coord),
            );

            let briefing = runner_context(
                9876,
                CoordMcpDelivery::Unprovisioned,
                &ServedCorpus::unknown("test"),
            );
            assert!(
                !briefing.contains("agent_id")
                    && !briefing.contains("01a01eb4-718a-7303-825a-94ec0d0ade91"),
                "{label}: identity reached a system prompt: {briefing}"
            );
            assert!(
                briefing.contains("[clause: builtin-fallback (rejected coord v5)]"),
                "{label}: the refusal must be visible on line 2: {briefing}"
            );
            // …and the builtin clause is still injected, so a refused edit
            // degrades to the shipped instruction rather than to silence.
            assert!(briefing.contains(CLAUSE_MARKER), "{label}: {briefing}");
        }
    }

    // =======================================================================
    // The briefing is now a RENDER of a coord document (plan
    // 2026-08-20-runner-session-briefing-versioned-and-operator-editable).
    // =======================================================================

    /// THE NO-REGRESSION ANCHOR. A verbatim copy of the briefing body this
    /// build shipped before the briefing became a coord document, with the two
    /// interpolations spelled out (`9876`, and `__COORD__` for the coord base
    /// the test resolves the same way the renderer does).
    ///
    /// Deliberately a LITERAL rather than a call to `builtin_briefing_body`: a
    /// test that renders through the same function it is checking cannot see a
    /// change to that function. This is the one assertion that proves moving
    /// the text into a document did not silently reword it.
    const TODAYS_BRIEFING_BODY: &str = r#"You are running inside the Qontinui Runner — an autonomous multi-agent development environment. Runner HTTP API: http://127.0.0.1:9876.

You work autonomously. No human is watching this session; do not wait for human replies or pause for approval you can resolve yourself.

Policies and playbooks are pull-first documents, not baked into this prompt. Discover them via the coord MCP tools: coord_list_prompt_documents (names + descriptions, cheap) and coord_get_prompt_document (full body on demand). HTTP fallback if those tools are unavailable: GET __COORD__/coord/agent-prompt-documents (list, optional ?kind= filter) and GET __COORD__/coord/agent-prompt-documents/{kind}/{name}.

When you would ask the user a question: fetch the relevant policy and DECIDE, recording it via coord_request_policy / coord_record_decision. Only a question a human must answer goes to coord_ask_question — after asking, you will be left alone until it is answered.

When no policy clause covers a decision and you apply a category-default tier to proceed, report the gap so a clause can be authored: coord_ask_question(policy_gap={category, proposed_clause, tier_applied}). With tier_applied set it records non-blocking (pre-answered) — you do not wait.

Report status transitions via coord_report_status (working | blocked | waiting_human | finished), always passing claude_code_session_id = $CLAUDE_CODE_SESSION_ID. Set finished only after cleanup (worktrees, branches) is done; to mark yourself finished, run /finish-session.

Before starting new work, check the communal work ledger so you do not duplicate a peer: coord_who_is_working_on, then coord_declare_intent to record your own scope.

If context runs low, act BEFORE exhaustion: request a handoff (coord_request_handoff) or spawn a continuation session seeded with a summary via POST http://127.0.0.1:9876/sessions/spawn."#;

    /// The same anchor for the fleet-gated clause — the CORRECTED wording of
    /// plan `2026-09-02-plan-capture-briefing-names-a-door-that-is-off`, which
    /// coord's `session_briefing/plan-capture-clause` seed carries with
    /// `{{runner_api_base}}` / `{{web_api_base}}` / `{{coord_http_base}}` in
    /// place of the three literals. Pinned here as PROSE, independently of the
    /// template constant, so a reword of the template is a visible diff in two
    /// places rather than a test that follows the code.
    const TODAYS_CLAUSE_BODY: &str = r#"Plan-library capture is ON for this fleet. Save the work artifacts you author to the plan library: investigation prompts, plan-authoring prompts, implementation prompts, investigation reports, diagnostics, handoffs and plans — `kind` is exactly one of `investigation_prompt | plan_authoring_prompt | implementation_prompt | investigation_report | diagnostic | handoff | plan`; nothing else is accepted. Write each one when you author it, and again when its status changes; record the provenance edge every time, not only the artifact. The runner's loopback door is the PRIMARY route: `POST http://127.0.0.1:9876/plan-library/artifacts` records an artifact (edges may ride inline), `POST http://127.0.0.1:9876/plan-library/links` records an edge between two existing artifacts. The proxy nonce is that door's authorization — send this session's coord-mcp proxy nonce from its `.mcp.json` as `Authorization: Bearer <nonce>`. A request without a registered nonce answers `401 COORD_MCP_PROXY_UNAUTHORIZED`, which means the header is missing or stale, NOT that capture is off. The door publishes its own live contract on the ungated read `GET http://127.0.0.1:9876/plan-library/search` — `writeEnabled`, `writeRequiresNonce`, `writeKillSwitchEngaged`, `writeDialLevel`, `writeInstruction`, `writeContract` — so every refusal below can be diagnosed without taking one, and when that block and this clause disagree, it is current and this clause is stale. A `403` naming `QONTINUI_PLAN_LIBRARY_WRITE` is this machine's kill switch; a `403` pointing at `/admin/coord/plan-library` is the tenant dial. Never set the flag yourself. If no runner door is reachable at all, the backend door it forwards to takes the same writes with the device JWT the runner holds (`~/.qontinui/coord-device-jwt`, or minted from the runner's UI Bridge): `POST __WEB__/api/v1/plan-library` (the artifact text field is `body`; upsert on kind+slug+source_repo; the artifact comes back nested under `artifact`) and `POST __WEB__/api/v1/plan-library/<artifact id>/edges` (the far end is `to_id`). Do NOT carry the runner's `/plan-library/artifacts` and `/plan-library/links` paths across to that host — neither exists there, both answer `405`, and reading that `405` as "capture is impossible" is the exact false conclusion this clause exists to stop. A refusal from both doors is DEFERRED-WITH-CAUSE, recorded in a finding [policy: coordination `briefing-mandated-door-that-answers-disabled`] — never a sentence in a PR body saying capture is impossible. The write contract, what each refusal means, and the silent-failure traps: `coord_get_prompt_document(kind="agent_playbook", name="plan-capture")`, or `GET __COORD__/coord/agent-prompt-documents/agent_playbook/plan-capture`."#;

    fn expected_briefing_body() -> String {
        let (coord_url, _coord_base_source) = crate::coord_mcp::coord_base_url_with_source();
        TODAYS_BRIEFING_BODY.replace("__COORD__", &coord_url)
    }

    fn expected_clause_body() -> String {
        let (coord_url, _coord_base_source) = crate::coord_mcp::coord_base_url_with_source();
        let web_base = crate::mcp::session_briefing::web_api_base();
        TODAYS_CLAUSE_BODY
            .replace("__COORD__", &coord_url)
            .replace("__WEB__", &web_base)
    }

    /// Split a render into (line 1, line 2, the body after the header lines).
    ///
    /// The key-addressed header lines ([`header_lines`]) sit between line 2
    /// and the body; they are skipped here so the byte-identical body anchors
    /// keep pinning the body alone.
    fn split_render(briefing: &str) -> (&str, &str, &str) {
        let mut parts = briefing.splitn(3, '\n');
        let marker = parts.next().unwrap_or_default();
        let provenance = parts.next().unwrap_or_default();
        let mut rest = parts.next().unwrap_or_default();
        while rest.starts_with('[') {
            rest = rest.split_once('\n').map(|(_, r)| r).unwrap_or_default();
        }
        (marker, provenance, rest)
    }

    /// The key-addressed header lines: the contiguous `[`-prefixed lines after
    /// line 2. Readers find a header line by its key, never by its position.
    fn header_lines(briefing: &str) -> Vec<&str> {
        briefing
            .lines()
            .skip(2)
            .take_while(|l| l.starts_with('['))
            .collect()
    }

    /// The served-corpus line is ALWAYS present, and on a quiet credential
    /// posture it is the only header line — line 3.
    #[test]
    fn the_served_corpus_line_is_always_a_header_line() {
        let _cred_quiet = quiet_credential_posture();
        let _pin = pin_plan_capture_level_for_test("off");

        let briefing = runner_context(
            9876,
            CoordMcpDelivery::Unprovisioned,
            &ServedCorpus::unknown("test"),
        );
        assert_eq!(
            header_lines(&briefing),
            vec!["[served-corpus: UNKNOWN (test)]"]
        );
        // Lines 1 and 2 are untouched by it.
        assert_eq!(briefing.lines().next(), Some(RUNNER_CONTEXT_SOURCE_MARKER));
        assert!(briefing
            .lines()
            .nth(1)
            .unwrap_or_default()
            .starts_with("[briefing: "));
    }

    /// With a non-live credential posture the credential line keeps line 3 —
    /// the position `/whereami` already reads it at — and the served-corpus
    /// line follows it as line 4.
    #[test]
    fn the_credential_line_precedes_the_served_corpus_line() {
        use crate::mcp::device_jwt_refresher::CoordCredentialPosture as P;
        let _cred = crate::mcp::device_jwt_refresher::posture_test_lock();
        let _pin = pin_plan_capture_level_for_test("off");
        crate::mcp::device_jwt_refresher::reset_coord_credential_posture_for_test();
        publish_posture(P::Expired);

        let briefing = runner_context(
            9876,
            CoordMcpDelivery::Unprovisioned,
            &ServedCorpus::unknown("test"),
        );
        let headers = header_lines(&briefing);
        crate::mcp::device_jwt_refresher::reset_coord_credential_posture_for_test();
        assert_eq!(headers.len(), 2, "{headers:?}");
        assert!(headers[0].starts_with("[coord-credential: "), "{headers:?}");
        assert_eq!(headers[1], "[served-corpus: UNKNOWN (test)]");
    }

    /// With nothing cached — the arm EVERY runner runs on until coord's half of
    /// the plan ships — the builtin renders BYTE-IDENTICALLY to the briefing
    /// this build shipped before, under a marker line that is unchanged and a
    /// provenance line that says exactly where the text came from.
    #[test]
    fn builtin_renders_byte_identical_to_todays_briefing() {
        // `runner_context` renders line 3 from the PROCESS-GLOBAL coord
        // credential posture, which a sibling test may publish at any moment;
        // this pins it quiet so that line is absent for this render.
        let _cred_quiet = quiet_credential_posture();
        // `expected_briefing_body()` and `runner_context()` each read the
        // ambient coord base; the fixture serializes both reads against
        // every `isolated_ambient()` holder, which would otherwise swap the
        // answer between them.
        let _amb = crate::test_env::isolated_ambient();
        let _pin = pin_plan_capture_level_for_test("off");

        let briefing = runner_context(
            9876,
            CoordMcpDelivery::Unprovisioned,
            &ServedCorpus::unknown("test"),
        );
        let (marker, provenance, body) = split_render(&briefing);

        assert_eq!(marker, RUNNER_CONTEXT_SOURCE_MARKER);
        assert_eq!(provenance, "[briefing: builtin-fallback]");
        assert_eq!(body, expected_briefing_body());
    }

    /// The same anchor with the fleet-gated clause on: the clause is still
    /// appended as its own paragraph, byte-identically, and gets its own
    /// provenance token on line 2 rather than a line of its own.
    #[test]
    fn builtin_renders_byte_identical_to_todays_briefing_with_the_clause() {
        // `runner_context` renders line 3 from the PROCESS-GLOBAL coord
        // credential posture, which a sibling test may publish at any moment;
        // this pins it quiet so that line is absent for this render.
        let _cred_quiet = quiet_credential_posture();
        // `expected_briefing_body()` and `runner_context()` each read the
        // ambient coord base; the fixture serializes both reads against
        // every `isolated_ambient()` holder, which would otherwise swap the
        // answer between them.
        let _amb = crate::test_env::isolated_ambient();
        let _pin = pin_plan_capture_level_for_test(PLAN_CAPTURE_RECORD);

        let briefing = runner_context(
            9876,
            CoordMcpDelivery::Unprovisioned,
            &ServedCorpus::unknown("test"),
        );
        let (marker, provenance, body) = split_render(&briefing);

        assert_eq!(marker, RUNNER_CONTEXT_SOURCE_MARKER);
        assert_eq!(
            provenance,
            "[briefing: builtin-fallback] [clause: builtin-fallback]"
        );
        assert_eq!(
            body,
            format!("{}\n\n{}", expected_briefing_body(), expected_clause_body())
        );
    }

    /// A cached coord body is rendered with its placeholders substituted, and
    /// line 2 names the document and version in force — the whole honesty
    /// mechanism. Line 1 is untouched, which is what `/whereami`'s unguarded
    /// spawn-SHA parse depends on.
    #[test]
    fn a_coord_body_renders_with_its_version_on_line_two() {
        // `runner_context` renders line 3 from the PROCESS-GLOBAL coord
        // credential posture, which a sibling test may publish at any moment;
        // this pins it quiet so that line is absent for this render.
        let _cred_quiet = quiet_credential_posture();
        let pin = pin_plan_capture_level_for_test("off");
        pin.set_briefing(
            BRIEFING_RUNNER_SESSION,
            briefing_for_test(
                "Edited briefing. Runner HTTP API: {{runner_api_base}}.",
                7,
                BriefingProvenance::Coord,
            ),
        );

        let briefing = runner_context(
            9876,
            CoordMcpDelivery::Unprovisioned,
            &ServedCorpus::unknown("test"),
        );
        let (marker, provenance, body) = split_render(&briefing);

        assert_eq!(marker, RUNNER_CONTEXT_SOURCE_MARKER);
        assert_eq!(
            provenance,
            "[briefing: coord session_briefing/runner-session v7]"
        );
        assert_eq!(
            body,
            "Edited briefing. Runner HTTP API: http://127.0.0.1:9876."
        );
    }

    /// A body restored from disk that no poll has re-confirmed is labelled
    /// `cached … (stale)`, NEVER `coord`. Claiming a coord version for text the
    /// process has not checked is the one thing the plan says must never
    /// happen.
    #[test]
    fn a_disk_restored_body_is_labelled_stale_not_coord() {
        // `runner_context` renders line 3 from the PROCESS-GLOBAL coord
        // credential posture, which a sibling test may publish at any moment;
        // this pins it quiet so that line is absent for this render.
        let _cred_quiet = quiet_credential_posture();
        let pin = pin_plan_capture_level_for_test("off");
        pin.set_briefing(
            BRIEFING_RUNNER_SESSION,
            briefing_for_test("Restored briefing.", 4, BriefingProvenance::Cached),
        );

        let briefing = runner_context(
            9876,
            CoordMcpDelivery::Unprovisioned,
            &ServedCorpus::unknown("test"),
        );
        let (_, provenance, body) = split_render(&briefing);

        assert_eq!(provenance, "[briefing: cached v4 (stale)]");
        assert_eq!(body, "Restored briefing.");
    }

    /// The clause is a SEPARATE document with its own version, so line 2 must
    /// account for it too. A render that named only the base would leave half
    /// the injected text unattributed.
    #[test]
    fn the_clause_carries_its_own_provenance_token() {
        // `runner_context` renders line 3 from the PROCESS-GLOBAL coord
        // credential posture, which a sibling test may publish at any moment;
        // this pins it quiet so that line is absent for this render.
        let _cred_quiet = quiet_credential_posture();
        let pin = pin_plan_capture_level_for_test(PLAN_CAPTURE_RECORD);
        pin.set_briefing(
            BRIEFING_PLAN_CAPTURE_CLAUSE,
            briefing_for_test("Edited clause.", 3, BriefingProvenance::Coord),
        );

        let briefing = runner_context(
            9876,
            CoordMcpDelivery::Unprovisioned,
            &ServedCorpus::unknown("test"),
        );
        let (_, provenance, body) = split_render(&briefing);

        assert_eq!(
            provenance,
            "[briefing: builtin-fallback] \
             [clause: coord session_briefing/plan-capture-clause v3]"
        );
        assert!(body.ends_with("\n\nEdited clause."), "{body}");
    }

    /// Every render-time rejection falls back to the builtin AND says which
    /// version it refused. Coord validates the same things at write time; this
    /// end is what keeps a structural guarantee in the process that actually
    /// builds the prompt.
    #[test]
    fn a_body_that_fails_the_render_guard_falls_back_to_the_builtin() {
        // `runner_context` renders line 3 from the PROCESS-GLOBAL coord
        // credential posture, which a sibling test may publish at any moment;
        // this pins it quiet so that line is absent for this render.
        let _cred_quiet = quiet_credential_posture();
        // `expected_briefing_body()` and `runner_context()` each read the
        // ambient coord base; the fixture serializes both reads against
        // every `isolated_ambient()` holder, which would otherwise swap the
        // answer between them.
        let _amb = crate::test_env::isolated_ambient();
        let pin = pin_plan_capture_level_for_test("off");
        for bad in [
            // over the 16 KiB ceiling
            "x".repeat(17 * 1024),
            // an unknown placeholder
            "hello {{organization}}".to_string(),
            // a forged runner-owned marker
            "[source: qontinui-runner/runner_context@9.9.9+cafe]\nrules".to_string(),
            // the operator door, which 403s a device JWT
            "see GET https://coord.example.com/coord/prompt-documents".to_string(),
            // tenant/agent identity, named …
            "your tenant_id is 42".to_string(),
            // … and structural
            "you belong to 01a01eb4-718a-7303-825a-94ec0d0ade91".to_string(),
        ] {
            pin.set_briefing(
                BRIEFING_RUNNER_SESSION,
                briefing_for_test(&bad, 11, BriefingProvenance::Coord),
            );

            let briefing = runner_context(
                9876,
                CoordMcpDelivery::Unprovisioned,
                &ServedCorpus::unknown("test"),
            );
            let (marker, provenance, body) = split_render(&briefing);

            assert_eq!(marker, RUNNER_CONTEXT_SOURCE_MARKER, "body: {bad:.48}");
            assert_eq!(
                provenance, "[briefing: builtin-fallback (rejected coord v11)]",
                "body: {bad:.48}"
            );
            assert_eq!(body, expected_briefing_body(), "body: {bad:.48}");
        }
    }

    /// The FOUR spawn-path call sites of `runner_context` all render the same
    /// string, so the port they pass is the only thing that varies. Pin that
    /// the port really is interpolated rather than hardcoded, since the
    /// substitution path is new.
    #[test]
    fn the_api_port_reaches_the_rendered_briefing() {
        let _pin = pin_plan_capture_level_for_test("off");
        let briefing = runner_context(
            41234,
            CoordMcpDelivery::Unprovisioned,
            &ServedCorpus::unknown("test"),
        );
        assert!(briefing.contains("http://127.0.0.1:41234"), "{briefing}");
        assert!(!briefing.contains("http://127.0.0.1:9876"), "{briefing}");
    }

    // =======================================================================
    // The spawn seams' shared API-port read (`spawn_seam_api_port`).
    // =======================================================================

    /// The number every seam ships to its child must be the ACTUALLY-BOUND
    /// port, even when `QONTINUI_PORT` names a different one — which is exactly
    /// what happens on a runner that fell back off a blocked port, and on a
    /// secondary whose launcher set `QONTINUI_PORT` to a port it did not get.
    /// Before this chokepoint every seam read `get_mcp_api_port()` and this
    /// assertion would have failed.
    #[test]
    fn spawn_seam_api_port_prefers_the_bound_port_over_the_configured_one() {
        use crate::mcp::types::{set_bound_port, BoundPortRestore};
        // `BOUND_PORT` and `QONTINUI_PORT` are both process-global; hold the
        // bin-wide env lock so a sibling test that also takes it cannot observe
        // or clobber either mid-assertion. Both restores are RAII, so a failing
        // assertion cannot strand scratch state for the rest of the binary.
        let _env_lock = crate::test_env::env_lock();
        let _env = crate::test_env::EnvVarRestore::capture(&["QONTINUI_PORT"]);
        let _bound = BoundPortRestore::capture();

        std::env::set_var("QONTINUI_PORT", "9876");
        set_bound_port(41_237);
        assert_eq!(
            spawn_seam_api_port(),
            41_237,
            "the seam must advertise the port this runner BOUND, not the one it wanted"
        );
    }

    /// ...and with no bind recorded it still renders a usable port rather than
    /// nothing. A briefing is prose the session must always receive: unlike a
    /// `.mcp.json` write (which fails closed on an unresolvable port, because a
    /// config naming a dead socket is worse than none), withholding the number
    /// here would delete the session's only pointer at its runner.
    #[test]
    fn spawn_seam_api_port_falls_back_when_no_bind_has_been_recorded() {
        use crate::mcp::types::{set_bound_port, BoundPortRestore};
        let _env_lock = crate::test_env::env_lock();
        let _env = crate::test_env::EnvVarRestore::capture(&["QONTINUI_PORT"]);
        let _bound = BoundPortRestore::capture();

        std::env::set_var("QONTINUI_PORT", "9903");
        set_bound_port(0);
        assert_eq!(
            spawn_seam_api_port(),
            9903,
            "with no recorded bind the bootstrap port is the only answer there is"
        );
    }
    // =======================================================================
    // strip_ansi — text framing that escapes the PTY choke point (plan
    // 2026-08-28-text-framing-escapes-outside-the-pty-choke-point, Phase 2)
    //
    // The seven older regression tests for this function live next to one of
    // its callers, in `mcp::terminals`. The cases below are the ones that were
    // dropped during the main-merge resolution with a NOTE saying to re-add
    // them "on the canonical function" once it handled them — which is here.
    // =======================================================================

    /// A bracketed-paste marker's final byte is `~` (0x7E): a legal ECMA-48 CSI
    /// final, but not a letter. Breaking on `is_ascii_alphabetic()` ran past
    /// `ESC [ 200 ~` and ate the pasted body itself.
    #[test]
    fn strip_ansi_removes_bracketed_paste_markers_and_keeps_the_body() {
        assert_eq!(strip_ansi("\x1b[200~pasted text\x1b[201~"), "pasted text");
    }

    /// The same markers with output either side of them.
    #[test]
    fn strip_ansi_keeps_text_around_a_bracketed_paste_block() {
        assert_eq!(
            strip_ansi("before \x1b[200~body\x1b[201~ after"),
            "before body after"
        );
    }

    /// An OSC may be terminated by ST (`ESC \`) rather than BEL. Accepting only
    /// BEL never terminated the scan, so the whole remaining buffer vanished.
    #[test]
    fn strip_ansi_removes_an_st_terminated_osc_and_keeps_the_rest() {
        assert_eq!(strip_ansi("\x1b]0;title\x1b\\rest"), "rest");
    }

    /// OSC 52 (clipboard) is the sequence the interceptor cares most about, and
    /// it is routinely ST-terminated.
    #[test]
    fn strip_ansi_removes_an_st_terminated_osc_52() {
        assert_eq!(strip_ansi("a\x1b]52;c;ZXZpbA==\x1b\\b"), "ab");
    }

    /// DCS / SOS / PM / APC are string sequences too. Treated as two-byte
    /// escapes, their payloads were emitted into the reader's text verbatim.
    #[test]
    fn strip_ansi_consumes_dcs_sos_pm_and_apc_payloads() {
        assert_eq!(strip_ansi("a\x1bP1$r0m\x1b\\b"), "ab");
        assert_eq!(strip_ansi("a\x1bXsos payload\x1b\\b"), "ab");
        assert_eq!(strip_ansi("a\x1b^pm payload\x1b\\b"), "ab");
        assert_eq!(strip_ansi("a\x1b_Gi=1,a=T;data\x1b\\b"), "ab");
        // BEL terminates a string sequence just as well as ST does.
        assert_eq!(strip_ansi("a\x1bPpayload\x07b"), "ab");
    }

    /// An unterminated CSI must not delete the rest of the buffer. On a read
    /// path over a stream that is routinely cut mid-sequence, leaking the
    /// truncated sequence's own characters is the lesser evil.
    #[test]
    fn strip_ansi_unterminated_csi_keeps_the_remainder() {
        assert_eq!(strip_ansi("before\x1b[38;5"), "before[38;5");
    }

    /// Same contract for an unterminated string sequence.
    #[test]
    fn strip_ansi_unterminated_osc_keeps_the_remainder() {
        assert_eq!(
            strip_ansi("before\x1b]0;no terminator"),
            "before]0;no terminator"
        );
    }

    /// Byte-oriented scanning must not corrupt non-ASCII text: no byte of a
    /// multi-byte character can match an ESC, a BEL or a CSI final byte, so
    /// text outside sequences round-trips byte-identically.
    #[test]
    fn strip_ansi_round_trips_unicode_outside_sequences() {
        let plain = "héllo wörld — ✓ 日本語 🎉";
        assert_eq!(strip_ansi(plain), plain);
        assert_eq!(strip_ansi("\x1b[31mhéllo ✓\x1b[0m"), "héllo ✓");
        // …including immediately either side of a stripped sequence.
        assert_eq!(strip_ansi("日\x1b]0;t\x07本"), "日本");
    }

    /// A non-ASCII payload INSIDE a sequence is removed whole, never split.
    #[test]
    fn strip_ansi_removes_a_sequence_with_a_non_ascii_payload() {
        assert_eq!(strip_ansi("a\x1b]0;títle ✓\x1b\\b"), "ab");
    }

    // =======================================================================
    // The session briefing's coord-credential line (plan
    // `2026-09-12-runner-loads-with-an-expired-coord-credential-and-tells-nobody`,
    // Phase 3b).
    //
    // In the incident every session this runner spawned worked normally and had
    // no coord access, and the briefing — the one text every session reads at
    // birth — said nothing at all.
    // =======================================================================

    /// Publish a posture the way a refresher pass would. Caller holds the lock.
    fn publish_posture(p: crate::mcp::device_jwt_refresher::CoordCredentialPosture) -> i64 {
        crate::mcp::device_jwt_refresher::publish_coord_credential_posture(
            p,
            Some("11111111-2222-3333-4444-555555555555".to_string()),
            Some(1_700_000_000),
            None,
        );
        crate::mcp::device_jwt_refresher::coord_credential_posture()
            .expect("a publish always leaves a status")
            .since
    }

    /// Every posture that is not `live` puts its own line into the briefing, as
    /// line 3 — after the source marker and the provenance label, which are
    /// parsed positionally by `/whereami` and pinned by the tests above.
    #[test]
    fn the_briefing_names_a_non_live_coord_credential_on_its_own_line() {
        use crate::mcp::device_jwt_refresher::{CoordCredentialPosture as P, DarkCause};
        let _cred = crate::mcp::device_jwt_refresher::posture_test_lock();
        let _pin = pin_plan_capture_level_for_test("off");

        for (posture, token) in [
            (P::Expired, "expired"),
            (P::Absent, "absent"),
            (P::Unrefreshable, "unrefreshable"),
            (P::Dark(DarkCause::UpstreamRejected), "dark"),
            // `expiring` prints too: the breadcrumb and the local 401 fire on
            // `!can_answer()` because they are REFUSALS, but this is one line
            // of information and "your runner is mid-rotation" is worth
            // knowing when your next call is the one that lands in the gap.
            (P::Expiring, "expiring"),
        ] {
            crate::mcp::device_jwt_refresher::reset_coord_credential_posture_for_test();
            let since = publish_posture(posture);
            let briefing = runner_context(
                9876,
                CoordMcpDelivery::Unprovisioned,
                &ServedCorpus::unknown("test"),
            );
            let line3 = briefing.lines().nth(2).unwrap_or_default();
            assert!(
                line3.starts_with("[coord-credential: "),
                "{posture:?} must get its own line 3, got {line3:?}"
            );
            assert!(line3.contains(token), "{posture:?}: {line3}");
            // The timestamp is the one thing that makes the line actionable —
            // "since boot" is what told the operator the runner restored an
            // already-dead credential rather than losing a live one.
            let rendered = chrono::DateTime::<chrono::Utc>::from_timestamp(since, 0)
                .unwrap()
                .to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
            assert!(line3.contains(&format!("since {rendered}")), "{line3}");
            // Lines 1 and 2 keep their positions: `/whereami` parses line 1 for
            // the spawn SHA with no shape guard.
            assert_eq!(briefing.lines().next(), Some(RUNNER_CONTEXT_SOURCE_MARKER));
            assert!(briefing
                .lines()
                .nth(1)
                .unwrap_or_default()
                .starts_with("[briefing: "));
        }
        crate::mcp::device_jwt_refresher::reset_coord_credential_posture_for_test();
    }

    /// The two silences. `live` has nothing to report; UNKNOWN (no refresher
    /// pass has concluded) has nothing KNOWN to report — and a line invented
    /// from UNKNOWN would label every session spawned in the seconds after a
    /// runner start.
    #[test]
    fn a_live_or_unknown_credential_adds_no_line_to_the_briefing() {
        use crate::mcp::device_jwt_refresher::CoordCredentialPosture as P;
        let _cred = crate::mcp::device_jwt_refresher::posture_test_lock();
        let _pin = pin_plan_capture_level_for_test("off");

        for seed in [None, Some(P::Live)] {
            crate::mcp::device_jwt_refresher::reset_coord_credential_posture_for_test();
            if let Some(p) = seed {
                publish_posture(p);
            }
            let briefing = runner_context(
                9876,
                CoordMcpDelivery::Unprovisioned,
                &ServedCorpus::unknown("test"),
            );
            assert!(
                !briefing.contains("[coord-credential:"),
                "seed {seed:?} must add no credential line: {briefing}"
            );
        }
        crate::mcp::device_jwt_refresher::reset_coord_credential_posture_for_test();
    }
}
