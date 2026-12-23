//! `qontinui-shim` — the compiled `.exe` install-interception shadow stub
//! (plan §6 Windows shadowing policy; deferred from Phase 2 to Phase 4).
//!
//! ## Why a compiled `.exe`
//! `cargo` / `pip` / `pip3` ship on Windows as `<name>.exe`. A `.cmd` shim
//! CANNOT shadow a `.exe` — `.EXE` precedes `.CMD` in `PATHEXT`, so under
//! PowerShell/cmd the real `cargo.exe` always wins over a `cargo.cmd`. To
//! intercept those three under PowerShell/cmd the shim MUST itself be a
//! `<name>.exe`. The materializer copies/hardlinks THIS built binary into the
//! per-terminal shim dir as `cargo.exe`, `pip.exe`, `pip3.exe`. The stub then
//! detects which tool it is impersonating from `argv[0]` and runs the same
//! classify → pre-call → gate → exec-real-tool → post-call straddle the bash
//! shim does, REUSING the lib-crate `intercept_core::{classify, gate}` (the
//! single source of truth — plan §4 Phase 4 option (a)).
//!
//! ## Hard invariants (mirrored from the bash shim / plan §6)
//! - **NEVER panic.** Every fallible step fails OPEN: on any error the stub
//!   execs the real tool unchanged. An agent's shell must never be bricked by
//!   interception. There is no `unwrap`/`expect` on a runtime path here.
//! - **Transparent stdio.** The real tool inherits this process's stdio, so its
//!   TTY detection / prompts / progress bars behave exactly as un-shimmed; the
//!   stub propagates the real exit code.
//! - **Recursion guard.** `QONTINUI_INSTALL_INTERCEPT_GUARD=1` already set ⇒
//!   pure passthrough (no runner contact); the guard is set on the real-tool
//!   child so an install script that re-invokes the tool does not re-enter.
//! - **Short connect timeout.** The pre-call uses a 3s connect timeout (plan §4
//!   Phase 4) via a dependency-free `std::net` HTTP/1.1 POST — no `reqwest`
//!   (heavy/async, wrong for a tiny synchronous stub) and no extra crates.
//! - **Real-tool resolution** scans `PATH` EXCLUDING the shim's own dir (so it
//!   never recurses), preferring `<name>.exe` then `<name>.cmd` then bare.
//! - **Bounded resolve wait.** A real tool momentarily ABSENT from `PATH` (a
//!   package manager mid-reinstall — npm's reify renames `bin/<tool>` aside for
//!   ~2 s), or still npm's placeholder stub, is re-scanned for at most
//!   `QONTINUI_SHIM_RESOLVE_WAIT_SECS` (default 10 s for claude/gemini, 3 s for
//!   install tools) before the fail-open fall-through, which then names the
//!   tool and the `PATH` searched on stderr. A resolved tool never waits; see
//!   [`resolve_real_waiting`].
//! - **Settle wait (identity only).** An identity launch also waits, inside the
//!   SAME bound, for a resolved `claude`/`gemini` whose target changed under
//!   [`SETTLE_MIN_AGE`] ago — an install may still be writing it — and launches
//!   it anyway at the bound, after one stderr line. A long-settled tool pays
//!   one `stat` and no wait; see [`resolve_real_settled_waiting`].
//!
//! Registry creds: like the rest of interception, the stub injects NO registry
//! secrets — the agent's shell already carries the operator's registry config.
//!
//! ## IDENTITY mode (claude / gemini)
//! When `argv[0]`'s stem is `claude` or `gemini` this binary runs the always-on
//! session-restore IDENTITY straddle instead of the install straddle, mirroring
//! `resources/intercept/identity_shim.cmd`: resolve the REAL provider outside
//! our own dir(s), honor the recursion guard, deliver the claude `--settings`
//! hook, best-effort POST `/control/session-open`, and append
//! `--session-id $QONTINUI_PINNED_SESSION_ID` unless the user already chose a
//! session. It exists as a NATIVE exe because a `.cmd` batch shim is launched
//! via cmd.exe, which CANNOT accept multi-line (or cmd-metachar) arguments —
//! the runner's shell integration passes a multi-line `--append-system-prompt`,
//! so the `.cmd`-only identity shim broke EVERY pane `claude` launch on
//! 2026-07-03 ("The syntax of the command is incorrect."). Native argv has no
//! such re-quoting layer; arguments pass through byte-exact.

use std::env;
use std::ffi::OsStr;
use std::io::{Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, SystemTime};

use qontinui_runner_lib::intercept_core::classify::{self, Classification, ShimTool};
use qontinui_runner_lib::intercept_core::gate::{should_block, InterceptMode};
use qontinui_runner_lib::intercept_core::npm_placeholder::is_npm_placeholder;
use qontinui_runner_lib::intercept_core::settled::{settle_of, Settle, SETTLE_MIN_AGE};
use qontinui_runner_lib::intercept_core::shim_dir::is_qontinui_shim_dir;
use qontinui_runner_lib::intercept_core::types::PackageSpecInput;

const GUARD_ENV: &str = "QONTINUI_INSTALL_INTERCEPT_GUARD";
const PORT_ENV: &str = "QONTINUI_INSTALL_INTERCEPT_PORT";
const MODE_ENV: &str = "QONTINUI_INSTALL_INTERCEPT_MODE";
const OVERRIDE_ENV: &str = "QONTINUI_INSTALL_OVERRIDE";
/// Own-dir hint the materializer sets so the real-tool PATH scan can skip this
/// stub's directory even if `current_exe` is unavailable. NOTE: the seam may
/// point this at EITHER the install shim dir or the identity shim dir (they are
/// injected independently), so [`own_shim_dirs`] excludes BOTH this env dir AND
/// `current_exe().parent()` — the copied identity exe physically lives in the
/// identity dir, and failing to exclude it would let the stub resolve ITSELF as
/// the "real" tool (self-spawn loop).
const SHIM_DIR_ENV: &str = "QONTINUI_INSTALL_INTERCEPT_SHIM_DIR";

/// Env var carrying this launch's argv, as a JSON array, to the `claude` the
/// identity straddle launches (plan
/// `2026-09-12-out-of-process-pty-owner-for-terminal-hosted-sessions`, Phase 6 /
/// D11). Mirrors `session::resume_argv::LAUNCH_ARGV_ENV` in the runner bin
/// crate, which this bin cannot import. See [`launch_argv_json`].
const LAUNCH_ARGV_ENV: &str = "QONTINUI_LAUNCH_ARGV";

/// Largest [`LAUNCH_ARGV_ENV`] value exported; a longer one is not exported at
/// all (the relaunch then uses the default resume command). Same bound as the
/// bash identity shim and the SessionStart hook's OSC check.
const LAUNCH_ARGV_MAX_BYTES: usize = 4096;

/// Override, in whole seconds, for how long a real-tool MISS is re-scanned
/// before falling through (`0` disables the wait). Shared with the bash and
/// `.cmd` shim templates. See [`resolve_real_waiting`].
const RESOLVE_WAIT_ENV: &str = "QONTINUI_SHIM_RESOLVE_WAIT_SECS";
/// Default resolve wait for the identity family (claude/gemini) — the 2026-10-01
/// loss was a `claude` that vanished for one npm reify.
const IDENTITY_RESOLVE_WAIT: Duration = Duration::from_secs(10);
/// Default resolve wait for the install family: shorter, because probing an
/// install tool that is simply not installed is common and pays the full wait.
const INSTALL_RESOLVE_WAIT: Duration = Duration::from_secs(3);
/// Re-scan cadence inside the resolve wait.
const RESOLVE_POLL: Duration = Duration::from_millis(250);

/// Env var carrying the runner-pre-generated session UUID the identity shim
/// pins via `--session-id` (identity mode only).
const PINNED_SESSION_ENV: &str = "QONTINUI_PINNED_SESSION_ID";
/// Env var carrying the per-PTY terminal id echoed back in the identity
/// confirmation POST.
const TERMINAL_ID_ENV: &str = "QONTINUI_TERMINAL_ID";
/// Env var carrying the absolute path of the runner-materialized claude
/// `--settings` hook file (identity mode, tool==claude only).
const CLAUDE_HOOK_SETTINGS_ENV: &str = "QONTINUI_CLAUDE_HOOK_SETTINGS";
/// Env var carrying the absolute path of the runner-materialized coord-mcp
/// `--mcp-config` file (identity mode, tool==claude only) — the universal
/// coord-mcp delivery seam. Empty/unset ⇒ the [`self_provision_mcp_config`]
/// fallback, then append nothing (fail-open).
const MCP_CONFIG_ENV: &str = "QONTINUI_MCP_CONFIG";

/// Env var carrying the sha256 of the policy body a `claude` received in its
/// system prompt at spawn (plan
/// `2026-09-15-runner-policy-injection-off-sessionstart-hook-channel`). Mirrors
/// `session::spawn_prompt::POLICY_DELIVERED_SHA_ENV` in the runner bin crate,
/// which this bin cannot import. See [`keeps_policy_delivered_sha`].
const POLICY_DELIVERED_SHA_ENV: &str = "QONTINUI_POLICY_DELIVERED_SHA";

/// Env var carrying the path of the composed system-prompt file that policy body
/// rode in. Mirrors `session::spawn_prompt::POLICY_DELIVERED_FILE_ENV`. The
/// marker survives only a launch that passes exactly this file.
const POLICY_DELIVERED_FILE_ENV: &str = "QONTINUI_POLICY_DELIVERED_FILE";

/// The runner's session coord-identity mint route (plan
/// `2026-07-17-universal-coord-device-identity-for-any-session` §1). POST
/// `{"cwd": "<abs dir>"}`; a 200's BODY IS the `.mcp.json` document.
const PROVISION_SESSION_PATH: &str = "/coord-mcp/provision-session";

fn main() -> std::process::ExitCode {
    // A subject runner's root (`QONTINUI_INSTANCE_ROOT`) is validated and its
    // defaults exported before anything here reads a path; no-op otherwise.
    // FAIL OPEN (the hard invariant above): a refused root never exits — it is
    // reported and the stub becomes a pure passthrough via the recursion guard,
    // so no runner is contacted and the real tool still runs. Single-threaded
    // here, so setting the guard cannot race a reader.
    if let Some(line) =
        qontinui_runner_lib::instance_env::apply_instance_root_env_fail_open("qontinui-shim")
    {
        let _ = writeln!(std::io::stderr(), "{line}");
        env::set_var(GUARD_ENV, "1");
    }
    // argv[0] → which tool we are impersonating. Fail-open to passthrough on
    // anything we don't recognize.
    let raw_args: Vec<String> = env::args().collect();
    let argv0 = raw_args.first().cloned();
    // Args after argv[0] — exactly what the bash shim sees in "$@".
    let args: Vec<String> = raw_args.into_iter().skip(1).collect();

    // IDENTITY mode (claude/gemini) is checked FIRST — the identity family is
    // disjoint from the install family, and its detection stays local to this
    // bin (install classification via `ShimTool` is a separate concern).
    if let Some(tool) = detect_identity_tool(argv0.as_deref()) {
        return std::process::ExitCode::from(code_to_u8(run_identity(tool, &args)));
    }

    let tool = match detect_tool(argv0.as_deref()) {
        Some(t) => t,
        None => {
            // Unknown invocation name: LOUD fail-open passthrough. This must
            // never be a silent exit 0 — on 2026-07-03 a stale stub (predating
            // identity mode) deployed as `claude.exe` silently no-opped every
            // pane claude launch, an invisible breakage. One stderr line, then
            // a TRUE passthrough to the real tool (resolved OUTSIDE our own
            // shim dirs); only when nothing resolves, exit 127 (not 0).
            return std::process::ExitCode::from(code_to_u8(run_unknown_passthrough(
                argv0.as_deref(),
                &args,
            )));
        }
    };

    let code = run(tool, &args);
    // Clamp to the u8 ExitCode space; preserve 0 vs non-zero faithfully.
    std::process::ExitCode::from(code_to_u8(code))
}

/// Map a possibly-out-of-range exit code into the `ExitCode` u8 space while
/// preserving the zero/non-zero distinction (a non-zero code never collapses to
/// 0). `None` (signal-killed child) → 1.
fn code_to_u8(code: Option<i32>) -> u8 {
    match code {
        Some(0) => 0,
        Some(c) => {
            let b = (c & 0xff) as u8;
            if b == 0 {
                1
            } else {
                b
            }
        }
        None => 1,
    }
}

/// Loud fail-open passthrough for an argv[0] this stub does not recognize
/// (neither an install [`ShimTool`] nor an [`IdentityTool`]). The stale-deploy
/// failure mode: a materializer copies THIS binary under tool names the
/// running stub build predates, so an old stub can find itself invoked under a
/// name it has never heard of. Behavior:
///
/// 1. ONE stderr line naming the unknown argv[0] — the breakage must be
///    visible, never a silent no-op.
/// 2. TRUE passthrough: resolve the real tool by the argv[0] stem via
///    [`resolve_real`] excluding [`own_shim_dirs`] (so the stub can never
///    resolve ITSELF — no self-spawn loop) and run it with the original args,
///    propagating the exit code.
/// 3. Only when nothing resolves, exit 127 (command-not-found surrogate) —
///    NOT 0: an unknown-name invocation that did nothing must not look like
///    success. There is deliberately NO blind `Command::new(name)` fallback
///    here (unlike the known-tool path): with an unknown name, PATH dispatch
///    could resolve straight back to this stub's own copy.
fn run_unknown_passthrough(argv0: Option<&str>, args: &[String]) -> Option<i32> {
    let _ = writeln!(
        std::io::stderr(),
        "qontinui-shim: unknown invocation name '{}' — this stub does not impersonate that tool (stale sidecar deploy?); attempting passthrough",
        argv0.unwrap_or("")
    );
    let name = match argv0.map(argv0_stem) {
        Some(n) if !n.is_empty() => n,
        _ => return Some(127), // no name to resolve — loud failure, not exit 0
    };
    match resolve_real(&name, &own_shim_dirs()) {
        Some(real) => exec_real(&Some(real), &name, args),
        None => Some(127),
    }
}

/// Lower-cased file stem of an argv[0] string: path components split on BOTH
/// separators, trailing extension stripped. Shared by [`detect_tool`] and
/// [`detect_identity_tool`].
fn argv0_stem(argv0: &str) -> String {
    // Hand-split on BOTH separators — `Path::file_stem` does not treat `\` as a
    // separator on unix, so a Windows-style argv0 (`C:\…\Cargo.EXE`) would be
    // read as one filename and the stem would carry the whole path. Cross-OS CI
    // (the ubuntu leg) catches this; mirror the `repo_basename` fix.
    let base = argv0.rsplit(['/', '\\']).next().unwrap_or(argv0);
    // Strip a trailing extension (`.exe`/`.cmd`/…) — everything before the last
    // `.`, or the whole base if there is no `.`.
    let stem = base.rsplit_once('.').map(|(s, _)| s).unwrap_or(base);
    stem.to_ascii_lowercase()
}

/// Detect the impersonated [`ShimTool`] from `argv[0]` (the file stem, lower-
/// cased, extension stripped). `cargo.exe` → `Cargo`, `pip3` → `Pip3`, etc.
/// Pure + total (returns `None` for an unknown stem) so it is unit-testable
/// without running the exe.
pub fn detect_tool(argv0: Option<&str>) -> Option<ShimTool> {
    ShimTool::from_program(&argv0_stem(argv0?))
}

// ===========================================================================
// IDENTITY mode (claude / gemini) — the always-on session-restore straddle.
// Kept LOCAL to this bin (not `intercept_core::classify::ShimTool`): install
// classification is a separate concern. Mirrors
// `resources/intercept/identity_shim.cmd` semantics, except that this exe
// passes non-session invocations through unpinned and the `.cmd` fallback
// pins them (see `non_session_invocation`), with the same fail-open
// invariants as the install straddle.
// ===========================================================================

/// The identity provider this exe impersonates (from `argv[0]`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IdentityTool {
    Claude,
    Gemini,
}

impl IdentityTool {
    /// The provider program name (also the wire `provider` string).
    pub fn program(self) -> &'static str {
        match self {
            IdentityTool::Claude => "claude",
            IdentityTool::Gemini => "gemini",
        }
    }
}

/// Detect an identity provider from `argv[0]` (stem, case-insensitive).
/// `None` ⇒ not an identity invocation (fall through to the install path).
pub fn detect_identity_tool(argv0: Option<&str>) -> Option<IdentityTool> {
    match argv0_stem(argv0?).as_str() {
        "claude" => Some(IdentityTool::Claude),
        "gemini" => Some(IdentityTool::Gemini),
        _ => None,
    }
}

/// Did the user's argv already choose a session? Then the shim must NOT
/// double-pin. The scan is
/// `qontinui_runner_lib::claude_env::claude_argv_chooses_session`, shared with
/// the runner's terminal seam: a session token (case-insensitive, plus the
/// `--flag=…` inline forms; `--from-pr` / `--teleport` / `--cloud` included,
/// a bare `resume` not) that is not the VALUE of a Claude Code option, before
/// a `--` that is not one either. A merely-prefixed token (`--session-id-ish`)
/// does NOT match. The `.bash` / `.cmd` script shims carry their own copies of
/// the scan, whose lists a `claude_env` test pins to the Rust ones (unifying
/// them: plan-library follow-up edge `2ce2a5a6-da43-4585-a372-d533fb50b7e7`).
pub fn user_chose_session(args: &[String]) -> bool {
    qontinui_runner_lib::claude_env::claude_argv_chooses_session(args)
}

/// Claude Code subcommands that manage the install/config and open no
/// conversation AT ALL — not in this process, not in a child it starts, not
/// in a session it dispatches — checked against the installed bundle
/// (2.1.334, 2026-12-05/06), subcommand tree included. `auto-mode critique`
/// makes one model request and prints its answer: no conversation, so
/// `auto-mode` stays.
/// EXCEPTIONS, kept on purpose: `mcp serve` runs Claude Code as an MCP
/// server, which may run model work for its client. It is passed through
/// bare anyway, because bare is the
/// only form of it that works: on main the appended `--settings` /
/// `--mcp-config` / `--session-id` reached `mcp serve`'s own parser, which
/// refused them as unknown options, so it never started. Whatever it runs
/// is UNPINNED (no session id, no hook settings, no coord-mcp config).
/// `agents`, `import` and `plugin` are listed although some subcommand of
/// theirs starts a conversation, for the same reason as `mcp serve`: the
/// pinned form does not start at all in 2.1.334, so bare is the only form
/// that works, and the conversations they start are UNPINNED (review 16 CX1):
///   * `agents` dispatches background sessions. It registers `--settings`
///     and `--mcp-config` but not `--session-id`, and allows no unknown
///     option, so the pinned run is refused ("unknown option
///     '--session-id'");
///   * `import` (`claude import [codex|gemini|cursor]`) becomes an
///     interactive `/import` conversation only through a pre-parse rewrite
///     that accepts nothing after the word but a source, `--dry-run` and
///     `--yes`, so the appended flags make it decline, and the `import`
///     command then refuses `--settings`. That rewrite does accept root
///     options BEFORE the word, so placing the flags ahead of `import`
///     would pin the conversation; this shim appends, so the `/import`
///     conversation runs unpinned (review 17 A7, a known gap);
///   * `plugin` (alias `plugins`): neither `plugin eval` nor `plugin
///     install` registers any of the three, so `claude plugin install foo`
///     failed in every pinned terminal and a pinned `plugin eval` never
///     started the children it runs.
///
/// Every word but four is a registered command or alias; `project` is hidden
/// but registered (2.1.334 prints that `claude project purge` is now
/// `claude purge`; both are listed). The four are `logs`, `rm`, `stop` and
/// `kill`: background-session commands that are NOT registered with the
/// option parser, but that the CLI dispatches before it parses anything.
/// At argv[0] (the FIRST token, the only position this list is read at)
/// they always dispatch, so they are listed. Behind root options the CLI
/// dispatches them only when an 8-hex session id follows the word
/// (`claude <root options> logs 1a2b3c4d`); this list does not read that
/// position, so such a run stays pinned (the miss direction described
/// below). The same holds for any listed word behind a root option:
/// `claude --verbose mcp list` is dispatched by Claude Code as `mcp list`,
/// but only the FIRST token is read here, so it is pinned, and `mcp list`
/// then refuses the appended options (review 16 A10; the safe direction).
/// Also absent: `resume` (neither a registered command nor an argv[0]
/// dispatch in 2.1.334, so `claude resume` is a PROMPT and is pinned), and
/// `ultrareview` / `gateway` / `remote-control` (`rc`), which open or run a
/// session or a long-lived process. `attach` and `respawn` (and the other
/// argv[0] verbs `daemon`, `remote`, `sync`, `bridge`, `self-hosted-runner`,
/// `self-hosted-agent-proxy`) dispatch before the option parser and read
/// only their own argument, so the appended flags are ignored there, but a
/// session-open is still posted for a pin no session takes (pre-existing,
/// review 17 A8; listing them is a separate change). `config` and
/// `migrate-installer` are not top-level subcommands — `claude config` is a
/// PROMPT — so they are out.
///
/// Which way each miss fails: a subcommand a later Claude Code adds and this
/// list lacks is PINNED, as every subcommand was before this list. Claude
/// Code parses options positionally, so the appended `--settings` /
/// `--mcp-config` / `--session-id` then reach that subcommand's own parser,
/// which most likely refuses them as unknown options (2.1.334 has hidden
/// commands this list lacks: `workspace-trust`, `edit-hook`, `worktree-hook`,
/// `sandbox`, `import-conversations`). A word wrongly listed here would leave
/// a real conversation UNPINNED. So add only words the CLI registers as
/// commands, or dispatches at argv[0] before parsing as it does the four
/// background-session words above.
const NON_SESSION_SUBCOMMANDS: &[&str] = &[
    "mcp",
    "doctor",
    "update",
    "upgrade",
    "install",
    "setup-token",
    "plugin",
    "plugins",
    "auth",
    "auto-mode",
    "agents",
    "logs",
    "rm",
    "stop",
    "kill",
    "purge",
    "import",
    "project",
];

/// Exact flags that make an invocation non-session wherever Claude Code reads
/// them as a flag: before `--`, and not as an option's value. Mirrored in
/// `identity_shim.bash` (NOT in `identity_shim.cmd`; see below).
const NON_SESSION_FLAGS: &[&str] = &["--version", "-v", "-V", "--help", "-h"];

/// Is this a NON-SESSION invocation (`claude --version`, `claude mcp list`)?
/// Then the identity shim must be a pure passthrough, exactly like the
/// recursion guard: no `--settings`, no `--mcp-config`, no `--session-id`, no
/// session-open POST, no beacon, no self-provision, no launch-failure report
/// (no session is being launched). Without this an info call had session
/// flags appended and was recorded as a session-open for the pinned id.
///
/// Narrow on purpose, so a real session is never mistaken for one: a token
/// EXACTLY `--version`/`-v`/`-V`/`--help`/`-h` among the tokens Claude Code reads
/// as options (`claude_env::claude_argv_scanned_tokens`: before any `--`, after which
/// every token is prompt text, and never the VALUE of a modelled option, so
/// `--model -v` / `--name -h` are sessions and are pinned), OR a FIRST token
/// in [`NON_SESSION_SUBCOMMANDS`]. EXACT CASE throughout, because Claude
/// Code's own lookup is exact: `claude Update the README` is a conversation.
/// `-p`/`--print` is a session. A prompt that merely contains `-h` is one
/// argv entry and does not match. A short-option cluster is expanded as
/// commander expands it, so `-ph` is `-p -h`, the help flag, as Claude Code
/// reads it (it prints help). Commander's rule for an option's value: a
/// REQUIRED option (variadic ones included) takes its FIRST value
/// unconditionally, whatever it looks like (`-v`, `--`, `-c`), and a
/// variadic one then goes on taking tokens while they are not option-looking
/// (longer than `-` and starting with it). So the case that can unpin a real
/// session is a required-value option that `CLAUDE_VALUE_FLAGS` /
/// `CLAUDE_VARIADIC_FLAGS` do not model, followed by exactly `-v`/`-V`/`-h`
/// (or `--version`/`--help`): commander consumes that token as the option's
/// value, but this scan reads it as the flag, so the session goes UNPINNED.
/// An option with an OPTIONAL value (`--debug [filter]`) is not that case:
/// commander gives it the next token only when that is not option-looking,
/// so `--debug -v` is the version flag here and there.
///
/// The `.cmd` fallback (used only when this exe could not be placed) mirrors
/// NEITHER half and pins every run, as the release before this function did.
/// cmd splits an argument on `=`, `,` and `;` as well as blanks, so a
/// cmd-side classifier read the prompts `claude install, then run the tests`,
/// `claude fix,-h`, `claude x=--version` or `claude --name a=-h` as
/// non-session and left those sessions unpinned. And a token that ends the
/// cmd scan (`!`, a lone caret, `!x!`) hid the rest of the list, so a second
/// dispatch route for non-session runs RAN a caret-escaped operator group
/// written after it (`claude --version ! a^&(echo X` from a batch file) on a
/// line the pinned dispatch aborts on. Failing toward pinned is the safe
/// direction for a fail-open fallback; this exe classifies from the CRT argv,
/// which has neither hazard.
///
/// SOURCE OF TRUTH for the mirrored checks in `identity_shim.bash` (both
/// lists); `non_session_lists_match_the_bash_mirror_and_not_the_cmd` pins them
/// to these and pins the `.cmd`'s ABSENCE of any such classifier.
pub fn non_session_invocation(args: &[String]) -> bool {
    let flag = qontinui_runner_lib::claude_env::claude_argv_scanned_tokens(args)
        .into_iter()
        .any(|a| NON_SESSION_FLAGS.contains(&a.as_str()));
    flag || args
        .first()
        .is_some_and(|first| NON_SESSION_SUBCOMMANDS.contains(&first.as_str()))
}

/// The claude SessionStart-hook `--settings` args: tool==claude AND the env
/// path is non-empty AND that file exists ⇒ `["--settings", <path>]` (two argv
/// entries — native args, no quoting games). Otherwise empty (fail-open).
pub fn identity_settings_args(tool: IdentityTool, settings_path: Option<&str>) -> Vec<String> {
    if tool != IdentityTool::Claude {
        return Vec::new();
    }
    match settings_path {
        Some(p) if !p.trim().is_empty() && Path::new(p).is_file() => {
            vec!["--settings".to_string(), p.to_string()]
        }
        _ => Vec::new(),
    }
}

/// Does this `claude` launch keep an inherited [`POLICY_DELIVERED_SHA_ENV`]?
///
/// Only when its own argv passes `delivered_file` (the inherited
/// [`POLICY_DELIVERED_FILE_ENV`]) to `--append-system-prompt-file`, in either
/// the `--flag path` or `--flag=path` spelling — that composed file is the
/// carrier the policy body rode. The marker tells the runner's SessionStart
/// policy hook that the body is already in this session's system prompt, so the
/// hook sends a short confirmation instead of the body. It is inherited by
/// every descendant process, and this shim is exactly what delivers the hook
/// (`--settings`) to a NESTED `claude` typed inside a session; keeping the
/// marker there would tell that nested session it holds a body it was never
/// given — including a nested `claude --append-system-prompt-file ./eval.md`,
/// whose file is not the composed one. So everything else drops it. No
/// inherited file, or Gemini (no such flag), never keeps it. The flag counts
/// only where Claude Code reads it as an option
/// (`claude_env::claude_argv_scanned_options`, commander's rules): never as
/// another option's value (`--name --append-system-prompt-file <f>` names the
/// session and reads no file, so it drops the marker), and past a `--` only
/// when that `--` is itself a value (`--name -- --append-system-prompt-file
/// <f>` reads the file, so it keeps it; [`identity_argv`] inserts the
/// shim's own flags past that `--`, before the terminator Claude Code reads).
/// The option is not variadic, so its LAST occurrence decides.
/// `identity_shim.bash` and the `.cmd` fallback read these argvs the same
/// way.
///
/// A launch whose argv also carries a REPLACEMENT prompt (`--system-prompt` /
/// `--system-prompt-file`, either spelling, ahead of `--`) never keeps it
/// either: whether Claude Code still applies the append file beside a
/// replacement is not behaviourally verified, so the conservative rule every
/// path shares (`session::spawn_prompt::argv_carries_replacement_prompt` in the
/// runner) withholds the marker and the hook serves the full body. A
/// replacement flag Claude Code reads past a `--` that is a value
/// (`--name -- --system-prompt x`) withholds it too.
pub fn keeps_policy_delivered_sha(
    tool: IdentityTool,
    args: &[String],
    delivered_file: Option<&str>,
) -> bool {
    const FLAG: &str = "--append-system-prompt-file";
    let Some(file) = delivered_file.filter(|f| !f.is_empty()) else {
        return false;
    };
    // The options Claude Code reads, each with its value: an option's VALUE is
    // never an option (`--name --append-system-prompt-file <f>` names the
    // session and reads no file), and only a `--` that is not a value ends the
    // options (`--name -- --append-system-prompt-file <f>` reads the file).
    let options = qontinui_runner_lib::claude_env::claude_argv_scanned_options(args);
    let is_replacement = |a: &str| {
        let name = a.split_once('=').map_or(a, |(name, _)| name);
        name == "--system-prompt" || name == "--system-prompt-file"
    };
    // A replacement prompt withholds the marker wherever either reading finds
    // one: as Claude Code reads the argv, or ahead of its first `--` (the
    // shared rule). Withholding is the safe direction.
    let replacement = options.iter().any(|(a, _)| is_replacement(a))
        || args
            .iter()
            .take_while(|a| a.as_str() != "--")
            .any(|a| is_replacement(a));
    // The flag is a plain (non-variadic) option, so commander keeps its LAST
    // value: `--append-system-prompt-file <f> --append-system-prompt-file
    // ./eval.md` reads only `./eval.md` (review 35 A7). A last occurrence
    // with no value reads no file.
    let last_value = options.iter().rev().find_map(|(a, value)| {
        if a == FLAG {
            Some(value.as_deref())
        } else {
            a.strip_prefix(FLAG)
                .and_then(|rest| rest.strip_prefix('='))
                .map(Some)
        }
    });
    tool == IdentityTool::Claude && !replacement && last_value == Some(Some(file))
}

/// The universal coord-mcp `--mcp-config` args: tool==claude AND the env path is
/// non-empty AND that file exists ⇒ `["--mcp-config", <path>]` (two argv entries).
/// Otherwise empty (fail-open). Symmetric with [`identity_settings_args`].
/// `--mcp-config` is VARIADIC in the claude CLI, so [`identity_argv`] places this
/// pair BEFORE the `--session-id` flag (which terminates the variadic) — never as
/// the trailing argv token.
pub fn identity_mcp_config_args(tool: IdentityTool, mcp_config_path: Option<&str>) -> Vec<String> {
    if tool != IdentityTool::Claude {
        return Vec::new();
    }
    match mcp_config_path {
        Some(p) if !p.trim().is_empty() && Path::new(p).is_file() => {
            vec!["--mcp-config".to_string(), p.to_string()]
        }
        _ => Vec::new(),
    }
}

/// The value to re-export as [`MCP_CONFIG_ENV`] after a self-provisioned mint,
/// or `None` to leave the inherited value untouched. Only a mint that
/// [`identity_mcp_config_args`] would actually pass to `claude` (claude, an
/// existing file, a UTF-8 path) is exported, so every consumer of the variable
/// in the child tree reads the config `claude` was given. `qontinui-pr` takes
/// the variable as authoritative and refuses a set-but-missing file rather than
/// walking up to an ancestor `.mcp.json`; without this export a self-provisioned
/// session would have a working coord-mcp while its `qontinui-pr` refused (or
/// read a stale value). A failed mint changes nothing.
fn minted_mcp_config_export(tool: IdentityTool, minted: Option<&Path>) -> Option<String> {
    let path = minted?.to_str()?;
    if identity_mcp_config_args(tool, Some(path)).is_empty() {
        return None;
    }
    Some(path.to_string())
}

/// Does the per-machine opt-in marker (`~/.qontinui/allow-session-coord-identity`)
/// exist? This is the SAME file the runner-side mint route's gate requires. The
/// runner-side gate (`coord_mcp::session_identity_gate`) lives in the runner BIN
/// crate and so is not importable here, so BOTH resolve the marker through the
/// ONE shared LIB helper (`profile_cli::session_identity_marker_path`) — the
/// whole path (directory + filename) is guaranteed identical, and a rename can no
/// longer silently desync the shim from the gate. Fail-closed: an unresolvable
/// home dir reads as NOT opted in (never as consent), matching the route's gate.
fn session_identity_marker_exists() -> bool {
    qontinui_runner_lib::profile_cli::session_identity_marker_path()
        .map(|p| p.exists())
        .unwrap_or(false)
}

/// Read a runner's per-start loopback handshake key from `path`, trimmed.
/// `None` when it is absent, unreadable or empty — which is exactly the case
/// where reading it is NOT proof of same-user, so the shim must not ask.
///
/// `path` is NOT derived here. It is the `loopback_key_path` the runner
/// published in its own port breadcrumb record
/// (`runner_breadcrumb::PortBreadcrumb::loopback_key_path`) — the key is per
/// BOUND PORT (`~/.qontinui/runner-loopback-key-<port>`), and the only way a
/// reader in a bare terminal (no runner env, no supervisor env) can agree with
/// the writer on a path is for the writer to tell it (plan
/// `2026-09-07-the-runner-loopback-handshake-key-is-box-global-and-a-second-runner-clobbers-it`).
/// The caller resolves the live runner FIRST and hands its declared path in,
/// so this reads the key of the SAME runner it is about to POST to.
///
/// One VALIDATION before the read — not a derivation: the file name must start
/// with the shared stem (`RUNNER_LOOPBACK_KEY_FILE`, i.e. `runner-loopback-key`).
/// The record is a plain JSON file in the user's app-data dir and this process
/// posts whatever it reads here as a credential, so a record naming some other
/// file (a corrupt or hand-edited breadcrumb) must not turn the shim into an
/// arbitrary-file reader. Fail-open `None`, and nothing about the path or its
/// contents is logged.
///
/// The value is a secret: it is passed straight into the request header and is
/// never logged, printed, or written anywhere by this process.
fn read_loopback_handshake_key(path: &std::path::Path) -> Option<String> {
    let name = path.file_name()?.to_str()?;
    if !name.starts_with(qontinui_runner_lib::profile_cli::RUNNER_LOOPBACK_KEY_FILE) {
        return None;
    }
    let key = std::fs::read_to_string(path).ok()?;
    let key = key.trim().to_string();
    (!key.is_empty()).then_some(key)
}

/// Ask a live runner to mint coord device identity for THIS process's cwd, and
/// materialize the returned `.mcp.json` document to a temp file (plan
/// `2026-07-17-universal-coord-device-identity-for-any-session` §5).
///
/// # Why the shim, and why here
///
/// Claude Code reads `--mcp-config` / `.mcp.json` **exactly once, at launch**
/// (`coord_mcp.rs:14-16`), so MCP identity can only be injected by a **parent**
/// of `claude` — never by a hook, whose env dies with its subprocess and which
/// runs one process too late regardless. This stub is that parent. Until now it
/// read [`MCP_CONFIG_ENV`] and nothing else, which the runner's PTY-spawn seam
/// sets; a BARE terminal has no such env, so it got no coord identity at all.
/// This is the one fallback that closes that, and it changes only *who asks* —
/// the runner still mints (a nonce is registered in-process and no external
/// process can, or ever should be able to, fabricate one).
///
/// # Fail-OPEN on every step — the hardest invariant in this file
///
/// Every failure returns `None`, the caller appends nothing, and the real tool
/// execs unchanged. There is no `unwrap`/`expect`, no panic, and no stderr on
/// any of it: in the DEFAULT posture (master flag off) the route answers a typed
/// 403 on every launch, and a line of stderr per `claude` invocation would be
/// noise that reports normal, intended behavior. The failure paths, all silent:
/// no live runner advertised (the common bare-machine case — costs nothing, the
/// breadcrumb is simply absent), unresolvable cwd, connect refused / timeout,
/// any non-2xx (403 flag-off, 403 not-opted-in, 400 bad cwd, 503 port
/// unresolvable), a body that is not an mcpServers document, or a temp-file
/// write failure.
///
/// # Nonce↔port pairing is automatic, and must stay that way
///
/// The document comes back FROM the runner that minted it, so its URL names that
/// same runner's port. This is what satisfies the load-bearing no-scan rule at
/// `bin/qontinui_cli.rs:434-437` (a nonce paired with a scanned port 401s). Do
/// not "improve" this by re-deriving the port — [`resolve_live_runner`] returns
/// a record only so we know WHOM to ask.
///
/// # Credential hygiene
///
/// The returned document carries a live device credential. It goes to a
/// [`tempfile::TempPath`] — created 0600 on Unix, in `temp_dir()` and so never
/// in a repo working tree (nothing to accidentally commit, no
/// worktree-claim-guard interaction, and no project-`.mcp.json` approval prompt
/// that would block headless `claude -p`). The caller holds the `TempPath` for
/// exactly the lifetime of the `claude` child and it is deleted on drop.
fn self_provision_mcp_config(tool: IdentityTool) -> Option<tempfile::TempPath> {
    if tool != IdentityTool::Claude {
        return None; // only claude has a --mcp-config flag
    }
    // Dark-posture short-circuit (plan §6): the mint route's gate requires the
    // operator's opt-in marker, so with the marker absent this provision would
    // 403 regardless. Stat it FIRST — ONE filesystem stat — to skip the
    // breadcrumb read AND the loopback POST on every bare `claude` launch on the
    // overwhelmingly common machine that never opted in. The marker is the
    // operator's own switch and is enough to keep the default posture to a
    // single stat. This is only a cheap early-out; the route re-checks BOTH
    // gates authoritatively — including the same-user handshake read below,
    // which the marker stat says nothing about (this never grants identity, it
    // only avoids asking when the answer is certainly no).
    if !session_identity_marker_exists() {
        return None;
    }
    // Resolve the runner FIRST, then read ITS key. Same-user handshake (plan
    // 2026-08-24-headless-box-has-no-working-coord-credential-door, Phase 1):
    // the runner writes this key owner-only at every start; being able to READ
    // it is the proof that we are the same OS user the runner runs as, which
    // loopback itself does not establish. The key is per BOUND PORT and the
    // record we just resolved names the exact file that runner wrote
    // (`loopback_key_path`), so we read the key of the SAME runner we are about
    // to POST to with zero derivation and zero env (plan
    // 2026-09-07-the-runner-loopback-handshake-key-is-box-global-and-a-second-
    // runner-clobbers-it). A record with a `null` path means that runner could
    // not write its key — its route is closed anyway — so `None` before any
    // I/O. Absent/unreadable ⇒ fail-open: we simply do not ask (the route would
    // 403 `_NO_HANDSHAKE` anyway).
    let runner = qontinui_runner_lib::runner_breadcrumb::resolve_live_runner()?;
    let handshake_key = read_loopback_handshake_key(runner.loopback_key_path.as_deref()?)?;
    let cwd = env::current_dir().ok()?;
    let body = format!("{{\"cwd\":\"{}\"}}", json_escape(&cwd.to_string_lossy()));
    // Short read timeout on the launch critical path — see [`PROVISION_RW_TIMEOUT`].
    let resp = http_post_with_timeouts(
        runner.port,
        PROVISION_SESSION_PATH,
        &body,
        &[(
            qontinui_runner_lib::profile_cli::RUNNER_LOOPBACK_KEY_HEADER,
            handshake_key,
        )],
        CONNECT_TIMEOUT,
        PROVISION_RW_TIMEOUT,
    )
    .ok()?;
    // A 2xx whose body is not an mcpServers document would make `claude` fail to
    // start on a malformed config — the one way this fallback could BREAK a
    // launch rather than merely not help it. Cheapest possible sanity check.
    if !resp.contains("\"mcpServers\"") {
        return None;
    }
    write_temp_mcp_config(&resp)
}

/// Write a minted `.mcp.json` document to a self-deleting temp file and return
/// its path. `None` on any IO failure (fail-open). Split from
/// [`self_provision_mcp_config`] so the file's shape/lifetime is testable
/// without a live runner.
fn write_temp_mcp_config(document: &str) -> Option<tempfile::TempPath> {
    let mut file = tempfile::Builder::new()
        .prefix("qontinui-coord-mcp-")
        .suffix(".json")
        .tempfile()
        .ok()?;
    file.write_all(document.as_bytes()).ok()?;
    file.flush().ok()?;
    Some(file.into_temp_path())
}

/// Compose the final identity argv (everything after the program): the
/// ORIGINAL args byte-exact, then the `--settings` pair (claude hook), then the
/// `--mcp-config` pair (coord-mcp delivery), then `--session-id <pinned>` ONLY
/// when the user did not choose a session and a pinned id exists. `--mcp-config`
/// sits BEFORE `--session-id` on purpose: it is variadic, so a following
/// `--`-flag must terminate it. All of ours go ahead of the terminator that
/// ends the options, because after it they would be positional and deliver
/// nothing. For claude that is the terminator Claude Code reads
/// ([`qontinui_runner_lib::claude_env::claude_argv_options_end`]), NOT the
/// first literal `--`: in `--name -- --append-system-prompt-file <f>` the
/// `--` is the session's name, and flags inserted there would hand `--name`
/// our `--settings` and push the file past the real end of the options
/// (review 35 A1). A cluster that re-reads a `--` (`-p-`) is a terminator
/// too. Gemini keeps the first literal `--`. Pure, so passthrough purity
/// (incl. multi-line args) is unit-testable.
pub fn identity_argv(
    tool: IdentityTool,
    original: &[String],
    settings_args: &[String],
    mcp_config_args: &[String],
    pinned: Option<&str>,
    user_chose: bool,
) -> Vec<String> {
    let terminator = match tool {
        IdentityTool::Claude => qontinui_runner_lib::claude_env::claude_argv_options_end(original),
        IdentityTool::Gemini => original
            .iter()
            .position(|a| a == "--")
            .unwrap_or(original.len()),
    };
    let (head, tail) = original.split_at(terminator);
    let mut out: Vec<String> = head.to_vec();
    out.extend(settings_args.iter().cloned());
    out.extend(mcp_config_args.iter().cloned());
    if !user_chose {
        if let Some(p) = pinned {
            if !p.is_empty() {
                out.push("--session-id".to_string());
                out.push(p.to_string());
            }
        }
    }
    out.extend_from_slice(tail);
    out
}

/// The identity straddle, fail-open at every step. Returns the exit code to
/// propagate. Mirrors `identity_shim.cmd`, plus a step the `.cmd` fallback
/// deliberately lacks (it pins every run; see [`non_session_invocation`]):
/// resolve real → guard passthrough → non-session passthrough
/// ([`non_session_invocation`], exe and bash only) → settings/user-chose scan → best-effort
/// confirmation POST → exec real with the composed argv. A give-up — nothing
/// launchable resolved, or the resolved tool would not start — is reported to
/// the runner as a launch failure, as the bash shim does (see
/// [`post_launch_failure`]).
fn run_identity(tool: IdentityTool, args: &[String]) -> Option<i32> {
    let own_dirs = own_shim_dirs();
    let real = resolve_real_settled_waiting(tool.program(), &own_dirs, IDENTITY_RESOLVE_WAIT);

    // Recursion guard: a nested invocation never re-pins — pure passthrough.
    // Nor does it report a launch failure: a nested `claude` must never mark
    // its parent's pane, which may be running fine. Nor does it inherit its
    // parent's launch argv: its own SessionStart hook would report the
    // parent's flags under the nested session's id.
    if env::var(GUARD_ENV).ok().as_deref() == Some("1") {
        return exec_real_child_env(&real, tool.program(), args, &[LAUNCH_ARGV_ENV], &[]);
    }

    // Non-session invocation (`claude --version`, `claude mcp list`): the same
    // pure passthrough. Claude only — the subcommand list is Claude Code's.
    // No beacon, no session-open, no self-provision, and no launch-failure
    // report either: no session is being launched, so a missing claude here
    // must not close the pane's session row `launch-failed`. It also drops the
    // inherited policy-delivered marker: an info call runs no SessionStart
    // hook, and a session misread as one then gets the full body from the hook
    // (the safe direction). Nor does it carry a parent's launch argv, for the
    // same reason the recursion guard above drops it.
    if tool == IdentityTool::Claude && non_session_invocation(args) {
        return exec_real_child_env(
            &real,
            tool.program(),
            args,
            &[
                POLICY_DELIVERED_SHA_ENV,
                POLICY_DELIVERED_FILE_ENV,
                LAUNCH_ARGV_ENV,
            ],
            &[],
        );
    }

    let pinned = env::var(PINNED_SESSION_ENV)
        .ok()
        .filter(|s| !s.trim().is_empty());
    let user_chose = user_chose_session(args);
    let settings = identity_settings_args(tool, env::var(CLAUDE_HOOK_SETTINGS_ENV).ok().as_deref());
    let mut mcp_config = identity_mcp_config_args(tool, env::var(MCP_CONFIG_ENV).ok().as_deref());

    // SELF-PROVISION fallback (plan 2026-07-17 §5): env named no usable config,
    // so ask a live runner to mint one for this cwd. Fires ONLY for a session
    // the runner did not spawn — a runner-spawned terminal already has
    // MCP_CONFIG_ENV set by `apply_identity_seam`, so `mcp_config` is non-empty
    // above and this is skipped. That idempotence is STRUCTURAL, which is why
    // there is deliberately no out-of-process `workdir_declares_coord_mcp`
    // re-check here: one mint per launch, no nonce race, no double coord-mcp
    // entry. The recursion guard already returned above, so a nested invocation
    // never reaches this either.
    //
    // Bind the TempPath to a local that outlives `exec_real` below: it deletes
    // on drop, and dropping it early would yank a live credential file out from
    // under a `claude` that has not read it yet. `claude` reads the config once,
    // at launch, so deleting it when the child exits is both safe and tidy.
    let minted_config: Option<tempfile::TempPath> = if mcp_config.is_empty() {
        self_provision_mcp_config(tool)
    } else {
        None
    };
    if let Some(path) = minted_config.as_ref() {
        mcp_config = identity_mcp_config_args(tool, path.to_str());
    }
    if let Some(export) = minted_mcp_config_export(tool, minted_config.as_deref()) {
        env::set_var(MCP_CONFIG_ENV, export);
    }

    // Fire-and-forget DIAGNOSTIC beacon on every invocation that reaches here
    // (not a nested one, and not a non-session info call, which returned
    // above) — INCLUDING the don't-double-pin passthrough that sends no session-open —
    // mirroring the `.bash`/`.cmd` shim beacons, with `"surface":"exe"` so the
    // runner logs reveal WHICH shim surface actually ran (post-#696 this exe is
    // the primary Windows surface; the `.cmd` is fail-open fallback only).
    // Log-only on the runner side; strictly fail-open here: absent port /
    // connect refused / timeout (hard-capped at BEACON_TIMEOUT per phase) are
    // all swallowed and never block or delay the real tool exec.
    if let Some(port) = env::var(PORT_ENV)
        .ok()
        .and_then(|p| p.trim().parse::<u16>().ok())
    {
        let _ = http_post_with_timeouts(
            port,
            "/control/shim-beacon",
            &shim_beacon_body(
                tool.program(),
                user_chose,
                !settings.is_empty(),
                !mcp_config.is_empty(),
                pinned.is_some(),
            ),
            &[],
            BEACON_TIMEOUT,
            BEACON_TIMEOUT,
        );
    }

    // Best-effort confirmation/liveness POST (never load-bearing; the runner
    // already recorded the session authoritatively at spawn). All failures —
    // absent port, connect refused, non-2xx — are ignored.
    if !user_chose {
        if let (Some(pin), Some(port)) = (
            pinned.as_deref(),
            env::var(PORT_ENV)
                .ok()
                .and_then(|p| p.trim().parse::<u16>().ok()),
        ) {
            let _ = http_post(
                port,
                "/control/session-open",
                &session_open_body(pin, tool.program()),
            );
        }
    }

    // Nothing launchable resolved within the wait: report the launch failure
    // BEFORE the by-name fall-through below, as the bash shim does.
    if real.is_none() {
        let waited = resolve_wait_from(
            env::var(RESOLVE_WAIT_ENV).ok().as_deref(),
            IDENTITY_RESOLVE_WAIT,
        );
        let path_var = env::var_os("PATH").unwrap_or_default();
        let stub = scan_path_in(tool.program(), &own_dirs, &path_var, Want::Placeholder).is_some();
        post_launch_failure(
            tool.program(),
            EVENT_RESOLVE_FAILED,
            &resolve_failed_detail(waited.as_secs(), stub, !settings.is_empty(), user_chose),
        );
    }

    let final_args = identity_argv(
        tool,
        args,
        &settings,
        &mcp_config,
        pinned.as_deref(),
        user_chose,
    );
    let delivered_file = std::env::var(POLICY_DELIVERED_FILE_ENV).ok();
    let env_remove: &[&str] = if keeps_policy_delivered_sha(tool, args, delivered_file.as_deref()) {
        &[]
    } else {
        &[POLICY_DELIVERED_SHA_ENV, POLICY_DELIVERED_FILE_ENV]
    };
    // The argv this launch RECEIVED (before the appends above), for a tier-2
    // relaunch should the pane's PTY holder die. Claude only: it is the
    // provider whose SessionStart hook reports it.
    let mut env_remove = env_remove.to_vec();
    env_remove.push(LAUNCH_ARGV_ENV);
    let launch_argv = match tool {
        IdentityTool::Claude => launch_argv_json(args),
        IdentityTool::Gemini => None,
    };
    let env_set: Vec<(&str, &str)> = launch_argv
        .as_deref()
        .map(|v| vec![(LAUNCH_ARGV_ENV, v)])
        .unwrap_or_default();
    let code = match run_real_child_env(&real, tool.program(), &final_args, &env_remove, &env_set) {
        Ok(code) => code,
        Err(error) => {
            // The RESOLVED tool could not be started at all (removed under us,
            // not executable, ETXTBSY). A by-name dispatch that fails was
            // already reported as `resolve-failed` above.
            if real.is_some() {
                post_launch_failure(
                    tool.program(),
                    EVENT_EXEC_FAILED,
                    &exec_failed_detail(127, &error, !settings.is_empty(), user_chose),
                );
            }
            Some(127) // command-not-found surrogate; never panic
        }
    };
    // Explicit, not incidental: the minted config holds a live device credential
    // and is deleted HERE — after the child that read it has exited. Dropping it
    // any earlier would delete the file before `claude` reads it at launch.
    drop(minted_config);
    code
}

/// The identity shim's launch-failure beacon events — the same `event` values
/// the bash shim posts (plan `2026-11-10-migration-holds-for-missing-claude-cli`,
/// Phase 2): no launchable real tool resolved within the wait, or the resolved
/// one could not be started. The runner records them per terminal so a pane
/// whose CLI never launched closes `launch-failed` rather than as a death.
const EVENT_RESOLVE_FAILED: &str = "resolve-failed";
const EVENT_EXEC_FAILED: &str = "exec-failed";

/// Read/write bound for a launch-failure POST. Longer than the `invoked`
/// beacon's [`BEACON_TIMEOUT`]: the launch has already failed, so there is no
/// exec left to delay, and the runner must hold the record before this process
/// exits. Still bounded, so a wedged loopback cannot hang the pane.
const LAUNCH_FAILURE_TIMEOUT: Duration = Duration::from_secs(3);

/// POST one launch-failure event to the runner's `/control/shim-beacon`.
/// Fail-open: no port, a refused connection or a timeout are all swallowed,
/// and the session row then keeps its old close reason — UNKNOWN, never a
/// guess.
fn post_launch_failure(provider: &str, event: &str, detail: &str) {
    let Some(port) = env::var(PORT_ENV)
        .ok()
        .and_then(|p| p.trim().parse::<u16>().ok())
    else {
        return;
    };
    let terminal_id = env::var(TERMINAL_ID_ENV).unwrap_or_default();
    let _ = http_post_with_timeouts(
        port,
        "/control/shim-beacon",
        &launch_failure_beacon_body(&terminal_id, provider, event, detail),
        &[],
        CONNECT_TIMEOUT,
        LAUNCH_FAILURE_TIMEOUT,
    );
}

/// JSON body for a launch-failure `/control/shim-beacon` POST: the bash shim's
/// `terminal_id` / `tool` / `event` / `detail` shape, plus `"surface":"exe"` as
/// on [`shim_beacon_body`]. Pure — every input is a parameter — so the literal
/// body is unit-testable.
fn launch_failure_beacon_body(
    terminal_id: &str,
    provider: &str,
    event: &str,
    detail: &str,
) -> String {
    format!(
        "{{\"terminal_id\":\"{}\",\"tool\":\"{}\",\"event\":\"{}\",\"surface\":\"exe\",\"detail\":\"{}\"}}",
        json_escape(terminal_id),
        json_escape(provider),
        json_escape(event),
        json_escape(detail)
    )
}

/// The `resolve-failed` detail, in the bash shim's key=value shape. The
/// runner's `launch-failed` decider reads `settings` (this stub delivers the
/// SessionStart hook) and `user_session_id` (the argv chose its own session).
fn resolve_failed_detail(waited_secs: u64, stub: bool, settings: bool, user_chose: bool) -> String {
    format!("waited={waited_secs} stub={stub} settings={settings} user_session_id={user_chose}")
}

/// The `exec-failed` detail. Unlike bash's `exec`, this stub spawns the real
/// tool once with no retry (`waited=0`) and has no exec status of its own:
/// `status` is the exit code it reports in place of one, and `error` names the
/// spawn error's kind.
fn exec_failed_detail(
    status: i32,
    error: &std::io::Error,
    settings: bool,
    user_chose: bool,
) -> String {
    format!(
        "status={status} waited=0 error={:?} settings={settings} user_session_id={user_chose}",
        error.kind()
    )
}

/// JSON body for the `/control/shim-beacon` diagnostic POST. Same fields the
/// `.bash`/`.cmd` shim beacons report (`terminal_id`, `tool`, `event`, and the
/// `user_session_id=… settings=… pinned=…` detail line), plus
/// `"surface":"exe"` — the discriminator that tells the runner logs the NATIVE
/// exe stub fired (the script shims omit the field). Pure aside from the env
/// read, so the shape is unit-testable.
fn shim_beacon_body(
    provider: &str,
    user_chose: bool,
    settings_delivered: bool,
    mcp_config_delivered: bool,
    pinned_present: bool,
) -> String {
    let terminal_id = env::var(TERMINAL_ID_ENV).unwrap_or_default();
    format!(
        "{{\"terminal_id\":\"{}\",\"tool\":\"{}\",\"event\":\"invoked\",\"surface\":\"exe\",\"detail\":\"user_session_id={} settings={} mcp_config={} pinned={}\"}}",
        json_escape(&terminal_id),
        json_escape(provider),
        user_chose,
        settings_delivered,
        mcp_config_delivered,
        pinned_present
    )
}

/// JSON body for the identity confirmation POST. Every value is
/// [`json_escape`]d. Reads the effective account config dir the runner set on
/// this PTY child (`CLAUDE_CONFIG_DIR`) so the record binds the CORRECT Claude
/// account for an autonomous boot-resume. Env read only; the shape is built by
/// the pure [`session_open_body_fields`] so it stays deterministically testable.
fn session_open_body(session_id: &str, provider: &str) -> String {
    let terminal_id = env::var(TERMINAL_ID_ENV).unwrap_or_default();
    let cwd = env::current_dir()
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_default();
    let config_dir = env::var("CLAUDE_CONFIG_DIR").ok();
    session_open_body_fields(
        &terminal_id,
        session_id,
        provider,
        &cwd,
        config_dir.as_deref(),
    )
}

/// Pure builder for the identity confirmation POST body — every value is
/// [`json_escape`]d. `config_dir` is emitted ONLY when `Some` and non-empty: an
/// empty/unset `CLAUDE_CONFIG_DIR` means the DEFAULT account, which must send NO
/// `config_dir` field (never a bogus `""`, which would resume under
/// `CLAUDE_CONFIG_DIR=""`). Split out from the env read so the shape is unit-
/// testable without touching the process-global (test-parallel-hostile) env.
fn session_open_body_fields(
    terminal_id: &str,
    session_id: &str,
    provider: &str,
    cwd: &str,
    config_dir: Option<&str>,
) -> String {
    let cfg_field = match config_dir {
        Some(dir) if !dir.trim().is_empty() => {
            format!(",\"config_dir\":\"{}\"", json_escape(dir))
        }
        _ => String::new(),
    };
    format!(
        "{{\"terminal_id\":\"{}\",\"session_id\":\"{}\",\"source\":\"startup\",\"provider\":\"{}\",\"cwd\":\"{}\"{}}}",
        json_escape(terminal_id),
        json_escape(session_id),
        json_escape(provider),
        json_escape(cwd),
        cfg_field
    )
}

/// The full straddle, fail-open at every step. Returns the exit code the stub
/// should propagate (the real tool's, or the spawn-failure surrogate).
fn run(tool: ShimTool, args: &[String]) -> Option<i32> {
    let own_dirs = own_shim_dirs();
    let real = resolve_real_waiting(tool.program(), &own_dirs, INSTALL_RESOLVE_WAIT);

    // Recursion guard: a nested invocation is a pure passthrough — no runner
    // contact, just run the real tool with the guard still set.
    if env::var(GUARD_ENV).ok().as_deref() == Some("1") {
        return exec_real(&real, tool.program(), args);
    }

    // Classify. Non-install (or unparseable) ⇒ zero-overhead passthrough.
    let classification = classify::classify_tool(tool, args);
    let (packages, dev, lockfile_sync) = match &classification {
        Classification::Install {
            packages,
            dev,
            lockfile_sync,
            ..
        } => (packages.clone(), *dev, *lockfile_sync),
        Classification::Passthrough => {
            return exec_real(&real, tool.program(), args);
        }
    };

    let port: Option<u16> = env::var(PORT_ENV).ok().and_then(|p| p.trim().parse().ok());
    let mode = InterceptMode::parse(&env::var(MODE_ENV).unwrap_or_default());
    let override_on = env::var(OVERRIDE_ENV).ok().as_deref() == Some("1");

    // ---- pre-call (best-effort, 3s connect timeout) ----------------------
    // Absent port / connect-refused / non-2xx / malformed ⇒ ONE stderr line +
    // passthrough. The "log at most once" is trivially per-invocation: a single
    // stub process makes at most one pre-call.
    let mut correlation_id: Option<String> = None;
    let mut escalate = false;
    let mut risk_factors = String::new();
    // DYNAMIC interception mode (P4): start from the spawn-time env MODE and
    // OVERRIDE it with the producer-returned `effective_mode` when present, so
    // the fleet policy governs this already-injected stub. Absent (old
    // runner/coord) ⇒ keep the env-derived mode (full back-compat). Parity with
    // the bash shim's `eff_mode="${resp_eff_mode:-$MODE}"`.
    let mut eff_mode = mode;
    if let Some(port) = port {
        let body = pre_call_body(tool.wire_pm().as_str(), &packages, dev, override_on);
        match http_post(port, "/install-effects/run", &body) {
            Ok(resp) => {
                correlation_id = extract_correlation_id(&resp);
                escalate = resp.contains("\"gate\":\"escalate\"")
                    || resp.contains("\"gate\": \"escalate\"");
                risk_factors = extract_risk_factors(&resp);
                if let Some(em) = extract_effective_mode(&resp) {
                    eff_mode = InterceptMode::parse(&em);
                }
            }
            Err(_) => {
                log_unavailable_once();
                return exec_real(&real, tool.program(), args);
            }
        }
    } else {
        // No port injected ⇒ interception unavailable. One stderr line, then run.
        log_unavailable_once();
        return exec_real(&real, tool.program(), args);
    }

    // ---- gate decision (lib-crate truth table) ---------------------------
    // Uses `eff_mode` (effective_mode-over-env), NOT the raw spawn-time `mode`.
    if should_block(
        eff_mode,
        escalate,
        override_on,
        lockfile_sync,
        tool.never_gate(),
    ) {
        print_blocked(tool.program(), args, &packages, &risk_factors);
        return Some(1);
    }

    // ---- run the real tool (guarded child, inherited stdio) --------------
    let real_code = exec_real_child(&real, tool.program(), args);

    // ---- post-call (best-effort; never alters the agent-visible code) ----
    if let (Some(cid), Some(port)) = (correlation_id, port) {
        let body = format!(
            "{{\"correlation_id\":\"{}\",\"install_exit_code\":{}}}",
            json_escape(&cid),
            real_code
                .map(|c| c.to_string())
                .unwrap_or_else(|| "null".into())
        );
        // Post failures are silently ignored (observe is best-effort).
        let _ = http_post(port, "/install-effects/observe-verify", &body);
    }

    real_code
}

/// Build the pre-call JSON body. `$PWD` is the stub's own cwd (the install's
/// working dir), matching the bash shim.
fn pre_call_body(
    wire_pm: &str,
    packages: &[PackageSpecInput],
    dev: bool,
    override_on: bool,
) -> String {
    let cwd = env::current_dir()
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_default();
    let pkgs_json = packages
        .iter()
        .map(|p| match &p.version_req {
            Some(v) => format!(
                "{{\"name\":\"{}\",\"version_req\":\"{}\"}}",
                json_escape(&p.name),
                json_escape(v)
            ),
            None => format!("{{\"name\":\"{}\"}}", json_escape(&p.name)),
        })
        .collect::<Vec<_>>()
        .join(",");
    format!(
        "{{\"mode\":\"intercept\",\"repo_path\":\"{}\",\"package_manager\":\"{}\",\"packages\":[{}],\"dev\":{},\"override_escalation\":{}}}",
        json_escape(&cwd),
        wire_pm,
        pkgs_json,
        dev,
        override_on
    )
}

/// Minimal JSON string-escape (quotes + backslashes + control chars) — enough
/// for paths and package names. Dependency-free.
fn json_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out
}

/// The replay allowlist — a COPY of the runner's
/// `session::resume_argv::REPLAY_ALLOWLIST_*`, pinned equal to it by the
/// runner's test `the_shim_allowlists_match_the_runners` (this bin cannot
/// import the bin crate). Flags taking exactly one value:
const REPLAY_ALLOWLIST_ONE: &[&str] = &["--model", "--fallback-model", "--permission-mode"];
/// Flags taking every following plain token.
const REPLAY_ALLOWLIST_MANY: &[&str] = &["--add-dir"];
/// Flags taking the next token unless it is a flag.
const REPLAY_ALLOWLIST_OPTIONAL: &[&str] = &["--debug"];
/// Flags taking no value.
const REPLAY_ALLOWLIST_BOOL: &[&str] = &["--verbose", "--ide", "--chrome", "--no-chrome"];

/// [`LAUNCH_ARGV_ENV`]'s value for a launch that received `args`: a JSON array
/// of ONLY the replay-allowlisted flags and their values (review r2, N1) —
/// never the initial prompt, any other flag, or another flag's value, because
/// every child of `claude` (Bash-tool shells, hooks, MCP servers) inherits
/// this variable. Print mode exports the marker `--print` and a combined short
/// flag (`-pc`) the marker `-??`, so the runner can refuse them without seeing
/// the token. Every string is escaped by [`json_escape_ascii`] (printable
/// ASCII only). `None` over [`LAUNCH_ARGV_MAX_BYTES`]. Mirrors
/// `qs_launch_flags_json` in `resources/intercept/identity_shim.bash`.
fn launch_argv_json(args: &[String]) -> Option<String> {
    let is_flag = |t: &str| t.len() > 1 && t.starts_with('-');
    let mut kept: Vec<&str> = Vec::new();
    let mut i = 0;
    while i < args.len() {
        let a = args[i].as_str();
        i += 1;
        if a == "--" {
            break;
        }
        if !is_flag(a) {
            continue; // a positional: the prompt, or a dropped flag's value
        }
        if !a.starts_with("--") && a.chars().count() > 2 {
            kept.push("-??");
            continue;
        }
        if a == "-p" || a == "--print" {
            kept.push("--print");
            continue;
        }
        let name = a.split('=').next().unwrap_or(a);
        if REPLAY_ALLOWLIST_BOOL.contains(&name) {
            kept.push(a);
            continue;
        }
        let one = REPLAY_ALLOWLIST_ONE.contains(&name);
        let many = REPLAY_ALLOWLIST_MANY.contains(&name);
        let optional = REPLAY_ALLOWLIST_OPTIONAL.contains(&name);
        if !(one || many || optional) {
            continue; // not on the allowlist: dropped, and its value with it
        }
        kept.push(a);
        if a.starts_with("--") && a.contains('=') {
            continue;
        }
        if one {
            // A required value is taken greedily, as claude takes it.
            if let Some(v) = args.get(i) {
                kept.push(v);
                i += 1;
            }
        } else if optional {
            if let Some(v) = args.get(i).filter(|v| !is_flag(v)) {
                kept.push(v);
                i += 1;
            }
        } else {
            while let Some(v) = args.get(i).filter(|v| !is_flag(v)) {
                kept.push(v);
                i += 1;
            }
        }
    }
    let mut out = String::from("[");
    for (n, a) in kept.iter().enumerate() {
        if n > 0 {
            out.push(',');
        }
        out.push('"');
        out.push_str(&json_escape_ascii(a));
        out.push('"');
        if out.len() > LAUNCH_ARGV_MAX_BYTES {
            return None;
        }
    }
    out.push(']');
    (out.len() <= LAUNCH_ARGV_MAX_BYTES).then_some(out)
}

/// JSON-escape `s` into PRINTABLE ASCII: `"` and `\` escaped, printable ASCII
/// kept, everything else — C0 controls, DEL, every non-ASCII character — as
/// `\uXXXX` UTF-16 units (a surrogate pair above U+FFFF).
fn json_escape_ascii(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            ' '..='~' => out.push(c),
            _ => {
                let mut units = [0u16; 2];
                for unit in c.encode_utf16(&mut units) {
                    out.push_str(&format!("\\u{unit:04x}"));
                }
            }
        }
    }
    out
}

/// Best-effort grab of `"correlation_id":"…"` from a JSON response without a
/// JSON parser (mirrors the bash `grep`). `None` if absent.
#[expect(
    clippy::string_slice,
    reason = "legacy str byte slice — migrate to str::get / char_indices / str_utils::truncate_str; plan 2026-09-14-runner-str-byte-slice-class-has-no-lint-gate"
)]
fn extract_correlation_id(resp: &str) -> Option<String> {
    let key = "\"correlation_id\"";
    let i = resp.find(key)? + key.len();
    let rest = &resp[i..];
    let colon = rest.find(':')?;
    let after = &rest[colon + 1..];
    let q1 = after.find('"')?;
    let after_q1 = &after[q1 + 1..];
    let q2 = after_q1.find('"')?;
    Some(after_q1[..q2].to_string())
}

/// Best-effort grab of `"effective_mode":"…"` from the pre-call response
/// (P4 — the dynamic per-install interception mode). `None` when absent (an
/// old runner/coord that omits the field) so the caller keeps the spawn-time
/// env mode. Mirrors `extract_correlation_id` + the bash shim's grep.
#[expect(
    clippy::string_slice,
    reason = "legacy str byte slice — migrate to str::get / char_indices / str_utils::truncate_str; plan 2026-09-14-runner-str-byte-slice-class-has-no-lint-gate"
)]
fn extract_effective_mode(resp: &str) -> Option<String> {
    let key = "\"effective_mode\"";
    let i = resp.find(key)? + key.len();
    let rest = &resp[i..];
    let colon = rest.find(':')?;
    let after = &rest[colon + 1..];
    let q1 = after.find('"')?;
    let after_q1 = &after[q1 + 1..];
    let q2 = after_q1.find('"')?;
    let val = after_q1[..q2].to_string();
    if val.trim().is_empty() {
        None
    } else {
        Some(val)
    }
}

/// Best-effort display-only join of the `risk_factors` string array. Not
/// load-bearing (only the gate field is) — mirrors the bash extraction.
#[expect(
    clippy::string_slice,
    reason = "legacy str byte slice — migrate to str::get / char_indices / str_utils::truncate_str; plan 2026-09-14-runner-str-byte-slice-class-has-no-lint-gate"
)]
fn extract_risk_factors(resp: &str) -> String {
    let key = "\"risk_factors\"";
    let Some(i) = resp.find(key) else {
        return String::new();
    };
    let rest = &resp[i + key.len()..];
    let Some(open) = rest.find('[') else {
        return String::new();
    };
    let Some(close) = rest[open..].find(']') else {
        return String::new();
    };
    let inner = &rest[open + 1..open + close];
    inner
        .split(',')
        .map(|s| s.trim().trim_matches('"'))
        .filter(|s| !s.is_empty())
        .collect::<Vec<_>>()
        .join("; ")
}

/// Print the A4 blocked UX to stderr (verbatim with the bash shim's leading
/// line + override hint). Never panics.
fn print_blocked(tool: &str, args: &[String], packages: &[PackageSpecInput], risk_factors: &str) {
    let pkgs_disp = packages
        .iter()
        .map(|p| match &p.version_req {
            Some(v) => format!("{}@{}", p.name, v),
            None => p.name.clone(),
        })
        .collect::<Vec<_>>()
        .join(" ");
    let mut err = std::io::stderr().lock();
    let _ = writeln!(
        err,
        "\u{26a0} qontinui: this install is predicted RISKY and was blocked."
    );
    let _ = writeln!(err, "  package(s): {pkgs_disp}");
    let _ = writeln!(err, "  risks: {risk_factors}");
    let _ = writeln!(
        err,
        "  To override (record an audited +overridden install), re-run with:"
    );
    let _ = writeln!(
        err,
        "      QONTINUI_INSTALL_OVERRIDE=1 {tool} {}",
        args.join(" ")
    );
}

/// One-time stderr notice that interception is unavailable (pre-call failure
/// path only — never on the post-call). Per-invocation by construction.
fn log_unavailable_once() {
    let _ = writeln!(
        std::io::stderr(),
        "qontinui: install interception unavailable — running normally"
    );
}

/// This stub's own directory candidates (so the real-tool scan can skip them).
/// Missing ANY of these lets the stub resolve **ITSELF** as the "real" tool —
/// the self-spawn trap. Three sources, each covering a case the others do not:
///
/// 1. **`current_exe().parent()`** — the dir the OS actually resolved this copy
///    from. Covers whichever shim dir won PATH resolution. Fallible.
/// 2. **`SHIM_DIR_ENV`** — the materializer's hint. The seams inject two shim
///    dirs (install + identity) and this names only one, hence (1) as well.
/// 3. **The PERSISTENT identity dir** (`profile_cli::identity_shim_dir()`, plan
///    2026-07-17 §6) — new, and the reason this list needed a third entry. Until
///    §6 every shim dir was per-PTY, so (1) sufficed in practice. A persistent
///    `claude.exe` on the USER PATH changes the odds: it is on PATH for EVERY
///    process, forever, and (1) is the ONLY thing that excluded it — a fallible
///    call, and one that is defeated outright when a runner-spawned terminal
///    prepends its per-PTY dir (then `current_exe().parent()` is the per-PTY
///    dir, and an unexcluded persistent dir sits further down the same PATH,
///    holding an identically-named stub). Excluding it BY PATH — reading the
///    same lib-crate function the materializer writes to, so the two can never
///    drift — makes the two dirs COMPOSE (per-PTY wins, persistent is skipped,
///    the real claude resolves) instead of the stub finding its own twin.
fn own_shim_dirs() -> Vec<PathBuf> {
    let mut dirs = Vec::with_capacity(3);
    let mut push = |p: PathBuf| {
        if !p.as_os_str().is_empty() && !dirs.contains(&p) {
            dirs.push(p);
        }
    };
    if let Some(p) = env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(Path::to_path_buf))
    {
        push(p);
    }
    if let Ok(d) = env::var(SHIM_DIR_ENV) {
        push(PathBuf::from(d));
    }
    if let Some(p) = qontinui_runner_lib::profile_cli::identity_shim_dir() {
        push(p);
    }
    dirs
}

/// Resolve the REAL tool: the first PATH entry (excluding `own_dirs`) that holds
/// `<name>.exe`, then `<name>.cmd`, then bare `<name>`. `None` ⇒ let the OS PATH
/// resolution handle it at exec time (last-resort fail-open).
fn resolve_real(name: &str, own_dirs: &[PathBuf]) -> Option<PathBuf> {
    let path_var = env::var_os("PATH")?;
    resolve_real_in(name, own_dirs, &path_var)
}

/// [`resolve_real`] with a bounded wait on a MISS.
///
/// One PATH scan used to decide: a miss fell straight through to dispatching
/// the bare name, which fails when the tool is momentarily on NO `PATH` entry —
/// Claude Code's auto-updater re-running `npm install --global` of the same
/// version, whose reify renames `bin/claude` aside for ~2 s. On 2026-10-01 that
/// window cost a runner-spawned gate continuation (`exec: claude: not found`,
/// 73 ms after spawn). A miss now re-scans every [`RESOLVE_POLL`] for up to
/// `default_wait` (or [`RESOLVE_WAIT_ENV`]), announcing the wait on stderr;
/// a final miss names the tool and the `PATH` searched before the caller's
/// fail-open fall-through runs. A hit on the first scan costs nothing extra.
fn resolve_real_waiting(
    name: &str,
    own_dirs: &[PathBuf],
    default_wait: Duration,
) -> Option<PathBuf> {
    let wait = resolve_wait_from(env::var(RESOLVE_WAIT_ENV).ok().as_deref(), default_wait);
    let mut announced = false;
    let found = resolve_with_wait(
        || resolve_real(name, own_dirs),
        wait,
        RESOLVE_POLL,
        |d| {
            if !announced {
                announced = true;
                let _ = writeln!(
                    std::io::stderr(),
                    "{}",
                    wait_line(name, &WaitNote::Missing, wait)
                );
            }
            std::thread::sleep(d);
        },
    );
    if found.is_none() {
        let path_var = env::var_os("PATH").unwrap_or_default();
        let _ = writeln!(
            std::io::stderr(),
            "{}",
            unresolved_message(name, own_dirs, wait, &path_var)
        );
    }
    found
}

/// [`resolve_real_waiting`] for the IDENTITY path, which also waits for the
/// resolved tool to SETTLE (plan
/// `2026-11-10-shim-settle-wait-and-in-memory-launch-liveness` Phase 3, D3).
///
/// npm writes the 340 MB native `claude` behind a `bin/claude` it has already
/// re-linked, so the first hit can be an executable, non-stub image that is
/// still being written (finding `18ee5471`). A candidate whose target changed
/// under [`SETTLE_MIN_AGE`] ago is re-probed inside the SAME bound as a miss;
/// at the bound it is launched anyway, after one stderr line, because something
/// launchable did resolve (FAIL-OPEN) — an exec that then fails is still
/// reported as `exec-failed`. An unreadable change time counts as settled. A
/// final miss prints the same give-up line as [`resolve_real_waiting`] and
/// returns `None`, so the caller's `resolve-failed` beacon is unchanged.
fn resolve_real_settled_waiting(
    name: &str,
    own_dirs: &[PathBuf],
    default_wait: Duration,
) -> Option<PathBuf> {
    let wait = resolve_wait_from(env::var(RESOLVE_WAIT_ENV).ok().as_deref(), default_wait);
    let resolved = resolve_settled_with_wait(
        || settle_probe(resolve_real(name, own_dirs), SystemTime::now()),
        wait,
        RESOLVE_POLL,
        std::thread::sleep,
        |note| {
            let _ = writeln!(std::io::stderr(), "{}", wait_line(name, &note, wait));
        },
    );
    match resolved {
        Resolved::Settled(path) => Some(path),
        Resolved::Unsettled(path) => {
            let _ = writeln!(
                std::io::stderr(),
                "qontinui-shim: {} has not settled after {}s; launching it anyway",
                path.display(),
                wait.as_secs()
            );
            Some(path)
        }
        Resolved::Missed => {
            let path_var = env::var_os("PATH").unwrap_or_default();
            let _ = writeln!(
                std::io::stderr(),
                "{}",
                unresolved_message(name, own_dirs, wait, &path_var)
            );
            None
        }
    }
}

/// One probe of [`resolve_real_settled_waiting`]: the resolved candidate, if
/// any, judged by the shared predicate at `now`.
///
/// A candidate whose change time could not be read AND that no longer exists
/// is a MISS (`None`), not [`Settle::Unknown`]: npm's reify renames
/// `bin/claude` aside between the scan and the read, which is the window this
/// wait exists for, and an unknown would launch the vanished path at once.
/// `Unknown` stays for a path that exists with no readable change time.
///
/// On Windows the candidate is npm's wrapper, not the image, and the time is a
/// stand-in that can read a long write's start, so coverage there is
/// incidental (`intercept_core::settled`, "Windows limits").
fn settle_probe(found: Option<PathBuf>, now: SystemTime) -> Option<(PathBuf, Settle)> {
    let path = found?;
    let settle = settle_of(&path, now);
    if settle == Settle::Unknown && !path.exists() {
        return None;
    }
    Some((path, settle))
}

/// The one stderr line each kind of wait announces, once.
fn wait_line(name: &str, note: &WaitNote, wait: Duration) -> String {
    match note {
        WaitNote::Missing => format!(
            "qontinui-shim: {name} not found on PATH (excluding the shim dirs); waiting up to \
             {}s for it to reappear (a package-manager reinstall briefly removes it, or leaves \
             the npm placeholder stub in its place)",
            wait.as_secs()
        ),
        WaitNote::Changing { path, age } => format!(
            "qontinui-shim: {} changed {}s ago (an install may still be writing it); waiting up \
             to {}s for it to settle",
            path.display(),
            age.as_secs(),
            wait.as_secs()
        ),
    }
}

/// What [`resolve_settled_with_wait`] concluded.
#[derive(Debug, PartialEq, Eq)]
enum Resolved {
    /// A candidate that is settled, or whose settledness is unknown — launch it.
    Settled(PathBuf),
    /// The last candidate seen was still changing when the bound ran out —
    /// launch it anyway (fail-open), after saying so.
    Unsettled(PathBuf),
    /// Nothing launchable resolved within the bound.
    Missed,
}

/// Why [`resolve_settled_with_wait`] is waiting; each is announced at most once.
#[derive(Debug, PartialEq, Eq)]
enum WaitNote {
    /// No candidate on `PATH` (or only npm's placeholder stub).
    Missing,
    /// A candidate whose target changed `age` ago, under the minimum.
    Changing { path: PathBuf, age: Duration },
}

/// The pure core of [`resolve_real_settled_waiting`]: one bound over both
/// waits. `probe` returns the current candidate and its [`Settle`]; a
/// `Settled` or `Unknown` candidate is taken at once, a miss or a `Changing`
/// candidate is re-probed every `poll` until `wait` worth of polls are spent.
/// At the bound, the last probe's `Changing` candidate is
/// [`Resolved::Unsettled`]; a last probe that missed is [`Resolved::Missed`].
/// A zero `wait` disables both waits: the first candidate is taken as found.
/// Bounded by attempt COUNT like [`resolve_with_wait`], so tests drive it with
/// a recording `sleep` and no real time passes.
fn resolve_settled_with_wait<P, S, A>(
    mut probe: P,
    wait: Duration,
    poll: Duration,
    mut sleep: S,
    mut announce: A,
) -> Resolved
where
    P: FnMut() -> Option<(PathBuf, Settle)>,
    S: FnMut(Duration),
    A: FnMut(WaitNote),
{
    let first = probe();
    if wait.is_zero() {
        return first.map_or(Resolved::Missed, |(path, _)| Resolved::Settled(path));
    }
    let (mut said_missing, mut said_changing) = (false, false);
    let mut last: Option<PathBuf> = None;
    let mut observe = |seen: Option<(PathBuf, Settle)>, last: &mut Option<PathBuf>| {
        match seen {
            Some((path, Settle::Settled | Settle::Unknown)) => return Some(path),
            Some((path, Settle::Changing { age })) => {
                if !said_changing {
                    said_changing = true;
                    announce(WaitNote::Changing {
                        path: path.clone(),
                        age,
                    });
                }
                *last = Some(path);
            }
            None => {
                if !said_missing {
                    said_missing = true;
                    announce(WaitNote::Missing);
                }
                *last = None;
            }
        }
        None
    };
    if let Some(path) = observe(first, &mut last) {
        return Resolved::Settled(path);
    }
    let poll_ms = poll.as_millis().max(1);
    let retries = wait.as_millis().div_ceil(poll_ms);
    for _ in 0..retries {
        sleep(poll);
        if let Some(path) = observe(probe(), &mut last) {
            return Resolved::Settled(path);
        }
    }
    last.map_or(Resolved::Missed, Resolved::Unsettled)
}

/// The give-up line [`resolve_real_waiting`] prints. When what IS on `PATH` is
/// npm's placeholder stub it says so, because "not found" alone would hide
/// that the reinstall's postinstall never replaced the stub.
fn unresolved_message(
    name: &str,
    own_dirs: &[PathBuf],
    wait: Duration,
    path_var: &OsStr,
) -> String {
    let excluded = own_dirs
        .iter()
        .map(|d| d.display().to_string())
        .collect::<Vec<_>>()
        .join(", ");
    let searched = path_var.to_string_lossy();
    match scan_path_in(name, own_dirs, path_var, Want::Placeholder) {
        Some(stub) => format!(
            "qontinui-shim: the real {name} was not found on PATH after waiting {}s; only the npm \
             placeholder stub is there ({}), which the reinstall has not replaced. Falling back \
             to PATH dispatch. PATH searched (excluding {excluded}): \
             {searched}",
            wait.as_secs(),
            stub.display()
        ),
        None => format!(
            "qontinui-shim: the real {name} was not found on PATH after waiting {}s; falling back \
             to PATH dispatch. PATH searched (excluding {excluded}): {searched}",
            wait.as_secs()
        ),
    }
}

/// Parse [`RESOLVE_WAIT_ENV`]: whole seconds, `0` disables; absent or garbled
/// falls back to `default_wait` (fail-open to the designed default, never to
/// "no wait" or to an unbounded one).
fn resolve_wait_from(raw: Option<&str>, default_wait: Duration) -> Duration {
    raw.and_then(|v| v.trim().parse::<u64>().ok())
        .map(Duration::from_secs)
        .unwrap_or(default_wait)
}

/// The pure retry core of [`resolve_real_waiting`]: probe once; on a miss,
/// `sleep(poll)` and re-probe until a hit or until `wait` worth of polls are
/// spent. Bounded by attempt COUNT (not a wall clock), so tests drive it with a
/// recording `sleep` and no real time passes.
fn resolve_with_wait<P, S>(
    mut probe: P,
    wait: Duration,
    poll: Duration,
    mut sleep: S,
) -> Option<PathBuf>
where
    P: FnMut() -> Option<PathBuf>,
    S: FnMut(Duration),
{
    if let Some(found) = probe() {
        return Some(found);
    }
    let poll_ms = poll.as_millis().max(1);
    let retries = wait.as_millis().div_ceil(poll_ms);
    for _ in 0..retries {
        sleep(poll);
        if let Some(found) = probe() {
            return Some(found);
        }
    }
    None
}

/// Core of [`resolve_real`], parameterized on the `PATH` value. Split out so
/// tests can drive resolution with an explicit PATH instead of mutating the
/// process-global `PATH` env var: that mutation raced other tests under the
/// parallel test runner and intermittently reddened CI (the candidate-CI flake
/// that blocked merges on 2026-07-11). The binary's callers pass the live env
/// `PATH` via `resolve_real`.
fn resolve_real_in(name: &str, own_dirs: &[PathBuf], path_var: &OsStr) -> Option<PathBuf> {
    scan_path_in(name, own_dirs, path_var, Want::Real)
}

/// Which kind of candidate [`scan_path_in`] returns.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Want {
    /// The real tool: anything that is not npm's placeholder stub.
    Real,
    /// npm's placeholder stub itself (only for the give-up message).
    Placeholder,
}

/// First candidate of kind `want` on `path_var`, skipping `own_dirs` and
/// every qontinui shim dir ([`is_qontinui_shim_dir`]) — a foreign shim dir
/// inherited from another runner session holds an identically named stub, and
/// resolving it as the "real" tool made two shims dispatch to each other for
/// ever (plan
/// `2026-11-04-identity-shim-foreign-shim-ping-pong-and-secondary-runner-pty-socket-overflow`,
/// Phase 1).
fn scan_path_in(name: &str, own_dirs: &[PathBuf], path_var: &OsStr, want: Want) -> Option<PathBuf> {
    let own: Vec<PathBuf> = own_dirs.iter().map(|d| normalize_dir(d)).collect();
    for dir in env::split_paths(path_var) {
        if dir.as_os_str().is_empty() {
            continue;
        }
        if own.contains(&normalize_dir(&dir)) || is_qontinui_shim_dir(&dir) {
            continue; // skip our own dir(s) and any other qontinui shim — never recurse
        }
        // Windows real tools: cargo/pip = .exe; npm-family = .cmd. Prefer .exe.
        for cand_name in candidate_names(name) {
            let cand = dir.join(&cand_name);
            if !cand.is_file() {
                continue;
            }
            match (is_npm_placeholder(&cand), want) {
                (false, Want::Real) | (true, Want::Placeholder) => return Some(cand),
                // A real tool ahead of any stub: dispatch would reach it, so
                // there is no stub to report.
                (false, Want::Placeholder) => return None,
                (true, Want::Real) => {}
            }
        }
    }
    None
}

/// Candidate filenames to probe for the real tool, in resolution-preference
/// order: `<name>.exe`, `<name>.cmd`, then bare `<name>` (Windows) / bare only
/// (Unix).
fn candidate_names(name: &str) -> Vec<String> {
    if cfg!(windows) {
        vec![
            format!("{name}.exe"),
            format!("{name}.cmd"),
            format!("{name}.bat"),
            name.to_string(),
        ]
    } else {
        vec![name.to_string()]
    }
}

/// Normalize a dir path for comparison (canonicalize if possible; else a
/// trailing-separator-stripped form).
fn normalize_dir(p: &Path) -> PathBuf {
    p.canonicalize().unwrap_or_else(|_| {
        let s = p.to_string_lossy();
        PathBuf::from(s.trim_end_matches(['/', '\\']))
    })
}

/// Exec the real tool, REPLACING this process where possible (Unix) or as a
/// guarded child whose status we propagate (Windows / fallback). Used for the
/// passthrough paths (no post-call needed). Sets the recursion guard.
fn exec_real(real: &Option<PathBuf>, name: &str, args: &[String]) -> Option<i32> {
    exec_real_child(real, name, args)
}

/// Run the real tool as a guarded child inheriting stdio; return its exit code.
/// (We need the code for the post-call, so we don't `exec`-replace even on
/// Unix.) A spawn failure fails open to a non-fatal surrogate code so the shell
/// is never bricked.
fn exec_real_child(real: &Option<PathBuf>, name: &str, args: &[String]) -> Option<i32> {
    exec_real_child_env(real, name, args, &[], &[])
}

/// [`exec_real_child`] with `env_remove` variables stripped from the child's
/// inherited environment (the identity straddle's policy-marker rule, see
/// [`keeps_policy_delivered_sha`]) and `env_set` pairs set on it (after the
/// removals, so a variable in both is set).
fn exec_real_child_env(
    real: &Option<PathBuf>,
    name: &str,
    args: &[String],
    env_remove: &[&str],
    env_set: &[(&str, &str)],
) -> Option<i32> {
    // A spawn failure fails open to the command-not-found surrogate.
    run_real_child_env(real, name, args, env_remove, env_set).unwrap_or(Some(127))
}

/// [`exec_real_child_env`] that reports a SPAWN failure as `Err` instead of
/// folding it into the surrogate code, so the identity straddle can tell "the
/// real tool could not be started" from "it ran and exited 127".
fn run_real_child_env(
    real: &Option<PathBuf>,
    name: &str,
    args: &[String],
    env_remove: &[&str],
    env_set: &[(&str, &str)],
) -> std::io::Result<Option<i32>> {
    let mut cmd = match real {
        Some(p) => Command::new(p),
        // No resolved real tool: dispatch by name and let the OS PATH find it.
        // Our own dir is still ahead on PATH, so this can re-enter THIS stub;
        // the guard makes that a passthrough, and the zero resolve wait set
        // below keeps the re-entry from paying the wait again at every level.
        // Already a nested invocation (the guard is set) and still nothing
        // outside our dirs: dispatching by name could only find a shim of ours
        // again — a chain of re-entries. Command-not-found, loudly, instead.
        None if env::var(GUARD_ENV).ok().as_deref() == Some("1") => return Ok(Some(127)),
        None => {
            let mut c = Command::new(name);
            c.env(RESOLVE_WAIT_ENV, "0");
            c
        }
    };
    for var in env_remove {
        cmd.env_remove(var);
    }
    for (k, v) in env_set {
        cmd.env(k, v);
    }
    cmd.args(args)
        .env(GUARD_ENV, "1")
        .stdin(Stdio::inherit())
        .stdout(Stdio::inherit())
        .stderr(Stdio::inherit());
    cmd.status().map(|st| st.code())
}

// ===========================================================================
// Minimal dependency-free HTTP/1.1 POST (3s connect timeout). The runner loop-
// back is plain HTTP on 127.0.0.1; a ~40-line std::net client is more robust
// for a fail-open stub than pulling in reqwest's async stack. Returns the
// response BODY on a 2xx; `Err` on connect failure / non-2xx / timeout / any IO
// error — all of which the caller treats as "interception unavailable".
// ===========================================================================

const CONNECT_TIMEOUT: Duration = Duration::from_secs(3);
const RW_TIMEOUT: Duration = Duration::from_secs(20);
/// Read/write timeout for the self-provision mint POST ([`self_provision_mcp_config`]).
/// A `.mcp.json` mint is tiny, so the general [`RW_TIMEOUT`] (sized for large
/// install-effects payloads) is pure downside on the LAUNCH critical path: if the
/// selected runner's pid is live but its HTTP is wedged, EVERY bare `claude`
/// launch would stall up to 20s. 3s matches the connect timeout and is ample for
/// a small local mint. Fail-open: a timeout → `None` → exec the real tool
/// unchanged. Scoped to this one caller; other callers keep [`RW_TIMEOUT`].
const PROVISION_RW_TIMEOUT: Duration = Duration::from_secs(3);
/// Hard cap per phase (connect / read / write) for the diagnostic shim beacon —
/// deliberately tiny so a wedged loopback can never delay the real tool exec
/// noticeably. The beacon is log-only; any timeout is silently swallowed.
const BEACON_TIMEOUT: Duration = Duration::from_millis(500);

fn http_post(port: u16, path: &str, body: &str) -> Result<String, String> {
    http_post_with_timeouts(port, path, body, &[], CONNECT_TIMEOUT, RW_TIMEOUT)
}

/// `extra_headers` are emitted verbatim after the fixed ones. Values are
/// rejected (the whole request fails) if they contain CR or LF — a header
/// injection would let a caller forge a second request on this socket. The one
/// value passed today is the loopback handshake key, which is hex, so this can
/// only ever fire on a corrupted key file.
#[expect(
    clippy::string_slice,
    reason = "legacy str byte slice — migrate to str::get / char_indices / str_utils::truncate_str; plan 2026-09-14-runner-str-byte-slice-class-has-no-lint-gate"
)]
fn http_post_with_timeouts(
    port: u16,
    path: &str,
    body: &str,
    extra_headers: &[(&str, String)],
    connect_timeout: Duration,
    rw_timeout: Duration,
) -> Result<String, String> {
    let addr = format!("127.0.0.1:{port}");
    let sockaddr = addr
        .to_socket_addrs()
        .map_err(|e| e.to_string())?
        .next()
        .ok_or_else(|| "no addr".to_string())?;
    let mut stream =
        TcpStream::connect_timeout(&sockaddr, connect_timeout).map_err(|e| e.to_string())?;
    stream
        .set_read_timeout(Some(rw_timeout))
        .map_err(|e| e.to_string())?;
    stream
        .set_write_timeout(Some(rw_timeout))
        .map_err(|e| e.to_string())?;

    let mut extra = String::new();
    for (name, value) in extra_headers {
        if value.contains('\r') || value.contains('\n') {
            return Err("header value contains CR/LF".to_string());
        }
        extra.push_str(&format!("{name}: {value}\r\n"));
    }
    let req = format!(
        "POST {path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n{extra}\r\n{body}",
        body.len()
    );
    stream
        .write_all(req.as_bytes())
        .map_err(|e| e.to_string())?;
    stream.flush().map_err(|e| e.to_string())?;

    let mut raw = Vec::new();
    stream.read_to_end(&mut raw).map_err(|e| e.to_string())?;
    let text = String::from_utf8_lossy(&raw).into_owned();

    // Parse the status line.
    let status_ok = text
        .lines()
        .next()
        .and_then(|l| l.split_whitespace().nth(1))
        .and_then(|c| c.parse::<u16>().ok())
        .map(|c| (200..300).contains(&c))
        .unwrap_or(false);
    if !status_ok {
        return Err(format!("non-2xx: {}", text.lines().next().unwrap_or("")));
    }
    // Body is after the first blank line.
    let body_start = text
        .find("\r\n\r\n")
        .map(|i| i + 4)
        .or_else(|| text.find("\n\n").map(|i| i + 2));
    Ok(match body_start {
        Some(i) => text[i..].to_string(),
        None => String::new(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detect_tool_from_argv0_variants() {
        // Plain names.
        assert_eq!(detect_tool(Some("cargo")), Some(ShimTool::Cargo));
        assert_eq!(detect_tool(Some("pip")), Some(ShimTool::Pip));
        assert_eq!(detect_tool(Some("pip3")), Some(ShimTool::Pip3));
        assert_eq!(detect_tool(Some("npm")), Some(ShimTool::Npm));
        // With .exe extension (Windows materialized name).
        assert_eq!(detect_tool(Some("cargo.exe")), Some(ShimTool::Cargo));
        assert_eq!(detect_tool(Some("pip3.exe")), Some(ShimTool::Pip3));
        // Full path + extension + mixed case.
        assert_eq!(
            detect_tool(Some("C:\\tmp\\qontinui-shim-x\\Cargo.EXE")),
            Some(ShimTool::Cargo)
        );
        assert_eq!(
            detect_tool(Some("/tmp/qontinui-shim-x/pip")),
            Some(ShimTool::Pip)
        );
        // Unknown / absent.
        assert_eq!(detect_tool(Some("rustc")), None);
        assert_eq!(detect_tool(Some("")), None);
        assert_eq!(detect_tool(None), None);
    }

    #[test]
    fn code_to_u8_preserves_zero_and_nonzero() {
        assert_eq!(code_to_u8(Some(0)), 0);
        assert_eq!(code_to_u8(Some(1)), 1);
        assert_eq!(code_to_u8(Some(2)), 2);
        // A code whose low byte is 0 but is non-zero must NOT collapse to 0.
        assert_eq!(code_to_u8(Some(256)), 1);
        // Signal-killed (None) → 1.
        assert_eq!(code_to_u8(None), 1);
    }

    /// The unknown-argv0 path must NEVER report success without doing anything
    /// (the 2026-07-03 stale-`claude.exe` silent no-op): when the real tool
    /// cannot be resolved at all, the stub exits 127 — not 0. (The resolvable
    /// branch execs a child, so it is exercised by the ignored e2e test, not
    /// here; this covers every spawn-free branch.)
    #[test]
    fn unknown_passthrough_exits_127_never_0_when_unresolvable() {
        // No argv0 / empty stem → nothing to resolve → 127.
        assert_eq!(run_unknown_passthrough(None, &[]), Some(127));
        assert_eq!(run_unknown_passthrough(Some(""), &[]), Some(127));
        // An unknown name that resolves to nothing on PATH → 127.
        assert_eq!(
            run_unknown_passthrough(
                Some("C:\\stale\\shim\\definitely-not-a-real-tool-qzx.exe"),
                &strs(&["--version"]),
            ),
            Some(127)
        );
        // And 127 survives the ExitCode clamp (never collapses to exit 0).
        assert_eq!(code_to_u8(Some(127)), 127);
    }

    /// Plan `2026-09-12-out-of-process-pty-owner-for-terminal-hosted-sessions`
    /// Phase 6 (review r2, N1): the exported value holds ONLY the allowlisted
    /// flags and their values — never the prompt, never a `--settings` /
    /// `--mcp-config` value — as printable-ASCII JSON (review r1, M1).
    #[test]
    fn launch_argv_json_exports_only_allowlisted_flags_as_ascii_json() {
        let args: Vec<String> = [
            "PROMPT-summarize",
            "--model",
            "opus\u{9c}x",
            "--settings",
            "{\"env\":{\"KEY\":\"SECRET\"}}",
            "--mcp-config",
            "MCPSECRET.json",
            "other.json",
            "--append-system-prompt",
            "ctx\nline",
            "--add-dir",
            "/a",
            "/b\u{1f600}",
            "--permission-mode=plan",
            "--verbose",
            "--debug",
            "-pc",
            "-p",
            "--unknown",
            "UNKNOWNVAL",
            "--",
            "--model",
            "after-dashdash",
        ]
        .map(String::from)
        .to_vec();
        let json = launch_argv_json(&args).expect("under the bound");
        for never in [
            "PROMPT",
            "SECRET",
            "--settings",
            "--mcp-config",
            "ctx",
            "UNKNOWN",
            "after",
        ] {
            assert!(!json.contains(never), "{never} exported: {json}");
        }
        assert!(
            json.bytes().all(|b| (b' '..=b'~').contains(&b)),
            "printable ASCII only: {json:?}"
        );
        assert!(
            json.contains("\\u009c") && json.contains("\\ud83d\\ude00"),
            "{json}"
        );
        let parsed: serde_json::Value = serde_json::from_str(&json).expect("valid JSON");
        assert_eq!(
            parsed,
            serde_json::json!([
                "--model",
                "opus\u{9c}x",
                "--add-dir",
                "/a",
                "/b\u{1f600}",
                "--permission-mode=plan",
                "--verbose",
                "--debug",
                "-??",
                "--print"
            ])
        );
        assert_eq!(launch_argv_json(&[]).as_deref(), Some("[]"));
        let huge = vec!["--model".to_string(), "x".repeat(LAUNCH_ARGV_MAX_BYTES)];
        assert_eq!(launch_argv_json(&huge), None);
    }

    /// Review r2, L3: the env the identity straddle sets reaches the child,
    /// and a removed variable does not.
    #[cfg(unix)]
    #[test]
    fn exec_real_child_env_sets_and_removes_child_variables() {
        let dir = tempfile::tempdir().unwrap();
        let out = dir.path().join("env.txt");
        // The removed variable is one this process always has (HOME), so the
        // test never writes the process environment, which every parallel
        // env-reading test shares. Not PATH: a shell started without one
        // substitutes a default. `printf` is a builtin and `/bin/sh` is named
        // absolutely, so the child needs neither.
        assert!(
            std::env::var_os("HOME").is_some(),
            "the test needs HOME set"
        );
        let script = format!(
            "printf '%s|%s' \"${{{LAUNCH_ARGV_ENV}-unset}}\" \"${{HOME-unset}}\" > '{}'",
            out.display()
        );
        let code = exec_real_child_env(
            &Some(PathBuf::from("/bin/sh")),
            "sh",
            &["-c".to_string(), script.clone()],
            &["HOME"],
            &[(LAUNCH_ARGV_ENV, "[\"--verbose\"]")],
        );
        assert_eq!(code, Some(0));
        assert_eq!(
            std::fs::read_to_string(&out).unwrap(),
            "[\"--verbose\"]|unset"
        );
    }

    #[test]
    fn json_escape_handles_quotes_and_backslashes() {
        assert_eq!(json_escape(r#"a"b\c"#), "a\\\"b\\\\c");
        assert_eq!(json_escape("C:\\path\\to"), "C:\\\\path\\\\to");
        assert_eq!(json_escape("plain"), "plain");
    }

    #[test]
    fn extract_correlation_id_finds_uuid() {
        let resp = r#"{"correlation_id":"11111111-2222-3333-4444-555555555555","gate":"proceed"}"#;
        assert_eq!(
            extract_correlation_id(resp).as_deref(),
            Some("11111111-2222-3333-4444-555555555555")
        );
        assert_eq!(extract_correlation_id("{}"), None);
    }

    #[test]
    fn extract_effective_mode_reads_field_or_falls_back() {
        // Present + non-empty ⇒ Some(value), driving the dynamic override.
        let resp = r#"{"gate":"escalate","effective_mode":"gate"}"#;
        assert_eq!(extract_effective_mode(resp).as_deref(), Some("gate"));
        assert_eq!(
            extract_effective_mode(r#"{"effective_mode":"observe"}"#).as_deref(),
            Some("observe")
        );
        // Absent (old runner/coord) ⇒ None ⇒ caller keeps the env mode.
        assert_eq!(extract_effective_mode(r#"{"gate":"proceed"}"#), None);
        assert_eq!(extract_effective_mode("{}"), None);
        // Empty string ⇒ None (treated as absent, not a parseable mode).
        assert_eq!(extract_effective_mode(r#"{"effective_mode":""}"#), None);
        // Back-compat: an unrecognized value still parses (InterceptMode::parse
        // fails open to Observe), but the extractor surfaces it verbatim.
        assert_eq!(
            extract_effective_mode(r#"{"effective_mode":"bogus"}"#).as_deref(),
            Some("bogus")
        );
    }

    #[test]
    fn extract_risk_factors_joins_array() {
        let resp = r#"{"risk_factors":["major version bump","high-severity advisory"]}"#;
        assert_eq!(
            extract_risk_factors(resp),
            "major version bump; high-severity advisory"
        );
        assert_eq!(extract_risk_factors(r#"{"risk_factors":[]}"#), "");
        assert_eq!(extract_risk_factors("{}"), "");
    }

    #[test]
    fn pre_call_body_shapes_packages_and_override() {
        let pkgs = vec![
            PackageSpecInput {
                name: "serde".into(),
                version_req: Some("1.0".into()),
            },
            PackageSpecInput {
                name: "anyhow".into(),
                version_req: None,
            },
        ];
        let body = pre_call_body("cargo", &pkgs, true, false);
        assert!(body.contains("\"mode\":\"intercept\""));
        assert!(body.contains("\"package_manager\":\"cargo\""));
        assert!(body.contains("\"name\":\"serde\",\"version_req\":\"1.0\""));
        assert!(body.contains("\"name\":\"anyhow\"}"));
        assert!(body.contains("\"dev\":true"));
        assert!(body.contains("\"override_escalation\":false"));
        // Override flips the flag.
        let body2 = pre_call_body("pip", &[], false, true);
        assert!(body2.contains("\"override_escalation\":true"));
        assert!(body2.contains("\"packages\":[]"));
    }

    #[test]
    fn resolve_with_wait_hits_first_scan_without_sleeping() {
        let mut sleeps = Vec::new();
        let got = resolve_with_wait(
            || Some(PathBuf::from("/real/claude")),
            Duration::from_secs(10),
            Duration::from_millis(250),
            |d| sleeps.push(d),
        );
        assert_eq!(got, Some(PathBuf::from("/real/claude")));
        assert!(sleeps.is_empty(), "a hit must never pay the wait");
    }

    /// The 2026-10-01 shape: the tool is absent for the first scans (npm reify
    /// renamed `bin/claude` aside) and reappears — the shim must find it.
    #[test]
    fn resolve_with_wait_finds_a_tool_that_reappears_mid_wait() {
        let mut calls = 0;
        let mut sleeps = 0;
        let got = resolve_with_wait(
            || {
                calls += 1;
                (calls >= 5).then(|| PathBuf::from("/real/claude"))
            },
            Duration::from_secs(10),
            Duration::from_millis(250),
            |_| sleeps += 1,
        );
        assert_eq!(got, Some(PathBuf::from("/real/claude")));
        assert_eq!(calls, 5);
        assert_eq!(sleeps, 4);
    }

    #[test]
    fn resolve_with_wait_is_bounded_and_zero_disables_it() {
        let mut calls = 0;
        let got = resolve_with_wait(
            || {
                calls += 1;
                None
            },
            Duration::from_secs(1),
            Duration::from_millis(250),
            |_| {},
        );
        assert_eq!(got, None);
        assert_eq!(calls, 5, "1 initial scan + 1s / 250ms re-scans");

        let mut calls = 0;
        let got = resolve_with_wait(
            || {
                calls += 1;
                None
            },
            Duration::ZERO,
            Duration::from_millis(250),
            |_| panic!("a zero wait must never sleep"),
        );
        assert_eq!(got, None);
        assert_eq!(calls, 1);
    }

    /// A scripted probe for [`resolve_settled_with_wait`]: each call returns the
    /// next step, and the last step repeats.
    fn scripted(steps: Vec<Option<Settle>>) -> impl FnMut() -> Option<(PathBuf, Settle)> {
        let mut i = 0;
        move || {
            let step = steps[i.min(steps.len() - 1)];
            i += 1;
            step.map(|settle| (PathBuf::from("/real/claude"), settle))
        }
    }

    fn changing(ms: u64) -> Option<Settle> {
        Some(Settle::Changing {
            age: Duration::from_millis(ms),
        })
    }

    #[test]
    fn resolve_settled_with_wait_takes_a_settled_hit_without_sleeping() {
        for first in [Settle::Settled, Settle::Unknown] {
            let (mut sleeps, mut notes) = (0, Vec::new());
            let got = resolve_settled_with_wait(
                scripted(vec![Some(first)]),
                Duration::from_secs(10),
                Duration::from_millis(250),
                |_| sleeps += 1,
                |n| notes.push(n),
            );
            assert_eq!(
                got,
                Resolved::Settled(PathBuf::from("/real/claude")),
                "{first:?}"
            );
            assert_eq!(sleeps, 0, "{first:?}: a settled hit never waits");
            assert!(notes.is_empty(), "{first:?}: and announces nothing");
        }
    }

    #[test]
    fn resolve_settled_with_wait_announces_a_changing_tool_once_then_takes_it_settled() {
        let (mut sleeps, mut notes) = (0, Vec::new());
        let got = resolve_settled_with_wait(
            scripted(vec![
                changing(100),
                changing(350),
                changing(600),
                Some(Settle::Settled),
            ]),
            Duration::from_secs(10),
            Duration::from_millis(250),
            |_| sleeps += 1,
            |n| notes.push(n),
        );
        assert_eq!(got, Resolved::Settled(PathBuf::from("/real/claude")));
        assert_eq!(sleeps, 3);
        assert_eq!(
            notes,
            [WaitNote::Changing {
                path: PathBuf::from("/real/claude"),
                age: Duration::from_millis(100),
            }],
            "one announcement, for the first changing probe"
        );
    }

    #[test]
    fn resolve_settled_with_wait_launches_a_still_changing_tool_at_the_bound() {
        let mut calls = 0;
        let got = resolve_settled_with_wait(
            || {
                calls += 1;
                Some((
                    PathBuf::from("/real/claude"),
                    Settle::Changing {
                        age: Duration::ZERO,
                    },
                ))
            },
            Duration::from_secs(1),
            Duration::from_millis(250),
            |_| {},
            |_| {},
        );
        assert_eq!(got, Resolved::Unsettled(PathBuf::from("/real/claude")));
        assert_eq!(calls, 5, "1 initial probe + 1s / 250ms re-probes, no more");
    }

    #[test]
    fn resolve_settled_with_wait_shares_one_bound_across_a_miss_and_a_change() {
        let (mut sleeps, mut notes) = (0, Vec::new());
        let got = resolve_settled_with_wait(
            scripted(vec![
                None,
                None,
                changing(0),
                changing(250),
                Some(Settle::Settled),
            ]),
            Duration::from_secs(2),
            Duration::from_millis(250),
            |_| sleeps += 1,
            |n| notes.push(n),
        );
        assert_eq!(got, Resolved::Settled(PathBuf::from("/real/claude")));
        assert_eq!(sleeps, 4);
        assert_eq!(
            notes,
            [
                WaitNote::Missing,
                WaitNote::Changing {
                    path: PathBuf::from("/real/claude"),
                    age: Duration::ZERO,
                },
            ]
        );

        // The same shape with a bound too short to see it settle: still one
        // bound, so the changing candidate goes out unsettled at it.
        let got = resolve_settled_with_wait(
            scripted(vec![None, None, changing(0)]),
            Duration::from_millis(500),
            Duration::from_millis(250),
            |_| {},
            |_| {},
        );
        assert_eq!(got, Resolved::Unsettled(PathBuf::from("/real/claude")));

        // A candidate that vanishes on the last probe is a miss, not a launch
        // of a path that is no longer there.
        let got = resolve_settled_with_wait(
            scripted(vec![changing(0), None]),
            Duration::from_millis(500),
            Duration::from_millis(250),
            |_| {},
            |_| {},
        );
        assert_eq!(got, Resolved::Missed);
    }

    #[test]
    fn resolve_settled_with_wait_zero_takes_the_first_candidate_without_sleeping() {
        for first in [changing(0), Some(Settle::Settled), None] {
            let got = resolve_settled_with_wait(
                scripted(vec![first]),
                Duration::ZERO,
                Duration::from_millis(250),
                |_| panic!("a zero wait must never sleep"),
                |_| panic!("a zero wait must never announce"),
            );
            let want = match first {
                Some(_) => Resolved::Settled(PathBuf::from("/real/claude")),
                None => Resolved::Missed,
            };
            assert_eq!(got, want, "{first:?}");
        }
    }

    /// The file's own change time, as `intercept_core::settled` reads it, so
    /// the probe is judged against the file rather than a wall clock a
    /// saturated box could run ahead of.
    fn own_change_time(path: &Path) -> SystemTime {
        let meta = std::fs::metadata(path).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            SystemTime::UNIX_EPOCH
                + Duration::new(
                    u64::try_from(meta.ctime()).unwrap(),
                    u32::try_from(meta.ctime_nsec()).unwrap(),
                )
        }
        #[cfg(not(unix))]
        {
            match (meta.created().ok(), meta.modified().ok()) {
                (Some(c), Some(m)) => c.max(m),
                (one, other) => one.or(other).unwrap(),
            }
        }
    }

    /// The probe the identity path runs judges the candidate with the shared
    /// predicate: a file written just now is changing, and settled once its
    /// own change time is 3 s old. A probe that stopped calling `settle_of`
    /// would read every candidate as unknown, and launch it at once.
    #[test]
    fn settle_probe_judges_the_resolved_candidate() {
        let tmp = tempfile::tempdir().unwrap();
        let file = tmp.path().join("claude");
        std::fs::write(&file, b"image").unwrap();
        let changed = own_change_time(&file);

        let (path, settle) =
            settle_probe(Some(file.clone()), changed + Duration::from_millis(500)).unwrap();
        assert_eq!(path, file);
        assert_eq!(
            settle,
            Settle::Changing {
                age: Duration::from_millis(500)
            }
        );
        assert_eq!(
            settle_probe(Some(file.clone()), changed + Duration::from_secs(3)),
            Some((file, Settle::Settled))
        );
        assert_eq!(settle_probe(None, changed), None, "a miss stays a miss");
    }

    /// A candidate the scan resolved that is gone by the time its change time
    /// is read (npm's reify renamed it aside) is a miss, not an unknown.
    #[test]
    fn settle_probe_reads_a_candidate_that_vanished_as_a_miss() {
        let tmp = tempfile::tempdir().unwrap();
        let gone = tmp.path().join("claude");
        assert_eq!(settle_probe(Some(gone), SystemTime::now()), None);
    }

    /// Scripted: a candidate that vanishes mid-wait (the probe now reads it as
    /// a miss) and comes back settled is waited out within one bound, never
    /// launched while gone.
    #[test]
    fn resolve_settled_with_wait_waits_out_a_candidate_that_vanishes() {
        let (mut sleeps, mut notes) = (0, Vec::new());
        let got = resolve_settled_with_wait(
            scripted(vec![changing(0), None, Some(Settle::Settled)]),
            Duration::from_secs(10),
            Duration::from_millis(250),
            |_| sleeps += 1,
            |n| notes.push(n),
        );
        assert_eq!(got, Resolved::Settled(PathBuf::from("/real/claude")));
        assert_eq!(sleeps, 2);
        assert_eq!(
            notes,
            [
                WaitNote::Changing {
                    path: PathBuf::from("/real/claude"),
                    age: Duration::ZERO,
                },
                WaitNote::Missing,
            ]
        );
    }

    #[test]
    fn the_settle_wait_line_names_the_path_age_and_bound() {
        assert_eq!(
            wait_line(
                "claude",
                &WaitNote::Changing {
                    path: PathBuf::from("/npm/bin/claude"),
                    age: Duration::from_millis(1_400),
                },
                Duration::from_secs(10),
            ),
            "qontinui-shim: /npm/bin/claude changed 1s ago (an install may still be writing \
             it); waiting up to 10s for it to settle"
        );
        assert!(
            wait_line("claude", &WaitNote::Missing, Duration::from_secs(10))
                .starts_with("qontinui-shim: claude not found on PATH")
        );
    }

    #[test]
    fn resolve_wait_env_parses_seconds_and_fails_open_to_the_default() {
        let d = Duration::from_secs(10);
        assert_eq!(resolve_wait_from(None, d), d);
        assert_eq!(resolve_wait_from(Some("0"), d), Duration::ZERO);
        assert_eq!(resolve_wait_from(Some(" 4 "), d), Duration::from_secs(4));
        assert_eq!(resolve_wait_from(Some("soon"), d), d);
        assert_eq!(resolve_wait_from(Some("-1"), d), d);
    }

    #[test]
    fn resolve_real_skips_own_dir() {
        let tmp = tempfile::tempdir().unwrap();
        let shim = tmp.path().join("shim");
        let realbin = tmp.path().join("realbin");
        std::fs::create_dir_all(&shim).unwrap();
        std::fs::create_dir_all(&realbin).unwrap();
        // Put a fake "cargo" in BOTH dirs; resolution must skip the shim dir.
        let exe = if cfg!(windows) { "cargo.exe" } else { "cargo" };
        std::fs::write(shim.join(exe), b"x").unwrap();
        let real_path = realbin.join(exe);
        std::fs::write(&real_path, b"x").unwrap();

        // Drive the pure core with an explicit PATH — no process-global env
        // mutation, so this test can't race other threads' PATH reads/writes.
        let sep = if cfg!(windows) { ";" } else { ":" };
        let path = format!("{}{sep}{}", shim.display(), realbin.display());
        let got = resolve_real_in("cargo", std::slice::from_ref(&shim), OsStr::new(&path))
            .expect("resolve real cargo");
        assert_eq!(
            normalize_dir(got.parent().unwrap()),
            normalize_dir(&realbin),
            "must resolve the real tool OUTSIDE the shim dir"
        );
    }

    /// Plan 2026-11-04-identity-shim-foreign-shim-ping-pong-… Phase 1: a
    /// FOREIGN qontinui shim dir (another runner session's, inherited on PATH
    /// and absent from `own_dirs`) is skipped too — by name for either family,
    /// and by the identity marker for a dir named otherwise.
    #[test]
    fn resolve_real_skips_a_foreign_qontinui_shim_dir() {
        let tmp = tempfile::tempdir().unwrap();
        let own = tmp.path().join("qontinui-identity-own");
        let foreign_identity = tmp.path().join("qontinui-identity-foreign");
        let foreign_install = tmp.path().join("qontinui-shim-foreign");
        let marked = tmp.path().join("renamed");
        let realbin = tmp.path().join("realbin");
        let exe = if cfg!(windows) {
            "claude.exe"
        } else {
            "claude"
        };
        for d in [&own, &foreign_identity, &foreign_install, &marked, &realbin] {
            std::fs::create_dir_all(d).unwrap();
            std::fs::write(d.join(exe), b"\x7fELF stub").unwrap();
        }
        std::fs::write(marked.join(".qontinui-identity-build"), b"tag").unwrap();
        let sep = if cfg!(windows) { ";" } else { ":" };
        let path = [&own, &foreign_identity, &foreign_install, &marked, &realbin]
            .iter()
            .map(|d| d.display().to_string())
            .collect::<Vec<_>>()
            .join(sep);
        let got = resolve_real_in("claude", std::slice::from_ref(&own), OsStr::new(&path))
            .expect("must resolve the REAL claude");
        assert_eq!(
            normalize_dir(got.parent().unwrap()),
            normalize_dir(&realbin),
            "a foreign qontinui shim dir must never be taken for the real tool"
        );
    }

    /// The 2026-10-21 shape: mid-reinstall, `claude` is present but is npm's
    /// placeholder stub. It must read as a miss, and the real binary once
    /// postinstall has linked it over the stub must read as a hit.
    #[test]
    fn resolve_real_treats_the_npm_placeholder_as_a_miss() {
        let tmp = tempfile::tempdir().unwrap();
        let bin = tmp.path().join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        let exe = if cfg!(windows) {
            "claude.exe"
        } else {
            "claude"
        };
        let stub = bin.join(exe);
        std::fs::write(
            &stub,
            b"echo \"Error: claude native binary not installed.\" >&2\nexit 1\n",
        )
        .unwrap();
        let path = bin.display().to_string();
        assert!(is_npm_placeholder(&stub));
        assert_eq!(resolve_real_in("claude", &[], OsStr::new(&path)), None);
        let msg = unresolved_message("claude", &[], Duration::from_secs(3), OsStr::new(&path));
        assert!(
            msg.contains("after waiting 3s; only the npm placeholder stub is there")
                && msg.contains(&stub.display().to_string()),
            "the give-up line must name the stub rather than say only 'not found': {msg}"
        );

        std::fs::write(&stub, b"\x7fELF\x02\x01\x01 native code").unwrap();
        assert!(!is_npm_placeholder(&stub));
        assert_eq!(
            resolve_real_in("claude", &[], OsStr::new(&path)),
            Some(stub.clone())
        );
        let empty = tmp.path().join("empty");
        std::fs::create_dir_all(&empty).unwrap();
        let msg = unresolved_message(
            "claude",
            &[],
            Duration::from_secs(3),
            OsStr::new(&empty.display().to_string()),
        );
        assert!(
            !msg.contains("placeholder"),
            "no stub, no stub wording: {msg}"
        );
        assert!(
            !is_npm_placeholder(&tmp.path().join("absent")),
            "a file that cannot be opened is not a placeholder"
        );
    }

    #[test]
    fn resolve_real_skips_all_own_dirs() {
        // The identity seam can put TWO of our dirs on PATH (identity + install)
        // while SHIM_DIR_ENV names only one — resolution must skip every own
        // dir, or the stub resolves itself.
        let tmp = tempfile::tempdir().unwrap();
        let identity = tmp.path().join("identity");
        let install = tmp.path().join("install");
        let realbin = tmp.path().join("realbin");
        for d in [&identity, &install, &realbin] {
            std::fs::create_dir_all(d).unwrap();
        }
        let exe = if cfg!(windows) {
            "claude.exe"
        } else {
            "claude"
        };
        std::fs::write(identity.join(exe), b"x").unwrap();
        std::fs::write(install.join(exe), b"x").unwrap();
        std::fs::write(realbin.join(exe), b"x").unwrap();

        // Drive the pure core with an explicit PATH — no process-global env
        // mutation, so this test can't race other threads' PATH reads/writes.
        let sep = if cfg!(windows) { ";" } else { ":" };
        let path = format!(
            "{}{sep}{}{sep}{}",
            identity.display(),
            install.display(),
            realbin.display()
        );
        let got = resolve_real_in(
            "claude",
            &[identity.clone(), install.clone()],
            OsStr::new(&path),
        )
        .expect("resolve real claude");
        assert_eq!(
            normalize_dir(got.parent().unwrap()),
            normalize_dir(&realbin),
            "must skip BOTH own dirs"
        );
    }

    // ---- IDENTITY mode -----------------------------------------------------

    #[test]
    fn detect_identity_tool_from_argv0_variants() {
        // Plain names.
        assert_eq!(
            detect_identity_tool(Some("claude")),
            Some(IdentityTool::Claude)
        );
        assert_eq!(
            detect_identity_tool(Some("gemini")),
            Some(IdentityTool::Gemini)
        );
        // Extension + case variants (Windows materialized names).
        assert_eq!(
            detect_identity_tool(Some("claude.exe")),
            Some(IdentityTool::Claude)
        );
        assert_eq!(
            detect_identity_tool(Some("CLAUDE.EXE")),
            Some(IdentityTool::Claude)
        );
        // Full paths, both separators.
        assert_eq!(
            detect_identity_tool(Some("C:\\Temp\\qontinui-identity-x\\Claude.EXE")),
            Some(IdentityTool::Claude)
        );
        assert_eq!(
            detect_identity_tool(Some("/tmp/qontinui-identity-x/gemini")),
            Some(IdentityTool::Gemini)
        );
        // Unknown stems fall through to the install path (or exit-0).
        assert_eq!(detect_identity_tool(Some("cargo.exe")), None);
        assert_eq!(detect_identity_tool(Some("claudette")), None);
        assert_eq!(detect_identity_tool(Some("")), None);
        assert_eq!(detect_identity_tool(None), None);
        // And identity names are NOT install tools.
        assert_eq!(detect_tool(Some("claude")), None);
    }

    fn strs(v: &[&str]) -> Vec<String> {
        v.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn user_chose_session_token_scan() {
        // Positive: every token, incl. case variants and any position.
        for tok in [
            "--session-id",
            "--SESSION-ID",
            "--resume",
            "--Resume",
            "-r",
            "-R",
            "--continue",
            "-c",
            "-C",
            "--from-pr",
            "--Teleport",
            "--cloud",
            "--remote",
        ] {
            assert!(
                user_chose_session(&strs(&["-p", "hi", tok])),
                "{tok} must mark user-chose"
            );
        }
        // Inline `=` forms (bash-shim parity).
        assert!(user_chose_session(&strs(&["--session-id=abc"])));
        assert!(user_chose_session(&strs(&["--resume=abc"])));
        assert!(user_chose_session(&strs(&["--from-pr=12"])));
        assert!(user_chose_session(&strs(&["--cloud=x"])));
        assert!(user_chose_session(&strs(&["--remote=x"])));
        // Claude Code has no `resume` subcommand: a bare `resume` is a prompt.
        assert!(!user_chose_session(&strs(&["-p", "hi", "resume"])));
        assert!(!user_chose_session(&strs(&["RESUME"])));
        // Negative: token-exact — prefixes/lookalikes must NOT match.
        assert!(!user_chose_session(&strs(&["--session-id-ish"])));
        assert!(!user_chose_session(&strs(&["--session-identifier"])));
        assert!(!user_chose_session(&strs(&["--continued"])));
        // A short cluster is expanded as commander expands it (review r15
        // A3): `-cc` is `-c -c`, a continue, so it is a session choice.
        assert!(user_chose_session(&strs(&["-cc"])));
        assert!(!user_chose_session(&strs(&["--print", "resume the work"])));
        assert!(!user_chose_session(&strs(&[])));
        // A bare `resume` is a PROMPT: 2.1.334 registers no `resume` command
        // and dispatches none at argv[0] (review A3), so it is pinned.
        assert!(!user_chose_session(&strs(&["resume"])));
        assert!(!user_chose_session(&strs(&["RESUME"])));
        assert!(!user_chose_session(&strs(&["-p", "hi", "resume"])));
        // A VALUE that merely contains a token string is a separate argv entry
        // in native-args land and DOES match only if it IS the token.
        assert!(!user_chose_session(&strs(&[
            "--append-system-prompt",
            "use --resume-like flows"
        ])));
    }

    /// The VALUE of a Claude Code option is not a session choice, so the pin
    /// is still appended: `claude --name resume` must not launch id-less
    /// (review round 5, A2 of qontinui-runner#3149).
    #[test]
    fn an_option_value_named_like_a_session_choice_still_gets_the_pin() {
        for argv in [
            &["--name", "--resume"][..],
            &["-n", "-c"],
            &["--model", "-r"],
            &["--name", "--from-pr"],
            &["-w", "resume"],
        ] {
            let orig = strs(argv);
            let user_chose = user_chose_session(&orig);
            assert!(!user_chose, "{argv:?} chooses no session");
            let out = identity_argv(
                IdentityTool::Claude,
                &orig,
                &[],
                &[],
                Some("pin-123"),
                user_chose,
            );
            assert_eq!(
                out.iter().filter(|a| a.as_str() == "--session-id").count(),
                1,
                "{argv:?}: {out:?}"
            );
            let i = out.iter().position(|a| a == "--session-id").unwrap();
            assert_eq!(
                out.get(i + 1).map(String::as_str),
                Some("pin-123"),
                "{out:?}"
            );
        }
    }

    #[test]
    fn non_session_invocation_version_help_and_management_subcommands() {
        // Version/help flags, any option position before `--`.
        for tok in NON_SESSION_FLAGS {
            assert!(non_session_invocation(&strs(&[tok])), "{tok}");
            assert!(
                non_session_invocation(&strs(&["--model", "opus", tok])),
                "{tok} after a valued option"
            );
            assert!(
                non_session_invocation(&strs(&["--resume", "abc", tok])),
                "{tok} after a session choice"
            );
            // A `--` that is an option's VALUE does not end the options, and a
            // variadic run ends at the next option, as commander reads them.
            assert!(
                non_session_invocation(&strs(&["--name", "--", tok])),
                "{tok} after `--name --`"
            );
            assert!(
                non_session_invocation(&strs(&["--add-dir", "a", "b", tok])),
                "{tok} ending a variadic run"
            );
        }
        // A short-option cluster is expanded as commander expands it: `-ph`
        // is `-p -h`, and Claude Code prints help (review r15 A3).
        assert!(non_session_invocation(&strs(&["-ph"])));
        assert!(non_session_invocation(&strs(&["-pv"])));
        assert!(non_session_invocation(&strs(&["-pc", "--help"])));
        // A variadic option takes ONE value whatever it looks like, so a
        // `--` there is a value and the flag after it is read (review r15
        // A1): `--add-dir -- -h` prints help in 2.1.334.
        assert!(non_session_invocation(&strs(&["--add-dir", "--", "-h"])));
        // A management subcommand as the FIRST token.
        assert!(non_session_invocation(&strs(&["mcp", "list"])));
        assert!(non_session_invocation(&strs(&["project", "purge"])));
        for sub in NON_SESSION_SUBCOMMANDS {
            assert!(non_session_invocation(&strs(&[sub])), "{sub}");
        }
    }

    #[test]
    fn non_session_invocation_never_matches_a_real_session() {
        // `-p`/`--print` is a session: keep pinning.
        assert!(!non_session_invocation(&strs(&["-p", "hi"])));
        assert!(!non_session_invocation(&strs(&["--print", "mcp"])));
        assert!(!non_session_invocation(&strs(&["--model", "opus"])));
        // A prompt that merely CONTAINS a flag is one argv entry.
        assert!(!non_session_invocation(&strs(&["fix the -h flag"])));
        // A bare `claude` is the canonical session launch.
        assert!(!non_session_invocation(&strs(&[])));
        // A subcommand word only counts in the FIRST position.
        assert!(!non_session_invocation(&strs(&["-p", "mcp"])));
        assert!(!non_session_invocation(&strs(&[
            "fix", "the", "mcp", "server"
        ])));
        // Removed/not-a-subcommand words are prompts (`resume` included: it
        // is no command in 2.1.334).
        assert!(!non_session_invocation(&strs(&["config"])));
        assert!(!non_session_invocation(&strs(&["resume"])));
        assert!(!non_session_invocation(&strs(&["attach", "abc"])));
        // `agents`, `import` and `plugin` start conversations, but their
        // pinned form is refused by 2.1.334's parser (review 16 CX1), so they
        // pass through bare, as `mcp serve` does.
        for argv in [
            &["agents"][..],
            &["agents", "list"],
            &["import"],
            &["import", "codex"],
            &["plugin", "eval", "init"],
            &["plugin", "install", "foo"],
            &["plugins"],
        ] {
            assert!(non_session_invocation(&strs(argv)), "{argv:?}");
        }
        // Exact case, and first position only.
        assert!(!non_session_invocation(&strs(&["Agents"])));
        assert!(!non_session_invocation(&strs(&["fix", "the", "plugin"])));
        // Lookalikes are not exact tokens.
        assert!(!non_session_invocation(&strs(&["--versions"])));
        // `-vv` is NOT a lookalike: commander expands the cluster to
        // `-v -v` (review r15 A3), and Claude Code prints its version.
        assert!(non_session_invocation(&strs(&["-vv"])));
        // EXACT case, as Claude Code's own lookup: these are prompts.
        assert!(!non_session_invocation(&strs(&["Update", "the", "README"])));
        assert!(!non_session_invocation(&strs(&["MCP", "list"])));
        assert!(!non_session_invocation(&strs(&["--VERSION"])));
        // After `--` everything is prompt text.
        assert!(!non_session_invocation(&strs(&["--", "--help"])));
        assert!(!non_session_invocation(&strs(&["-p", "--", "-v"])));
        // An option's VALUE is never the flag (main's value model): a model or
        // a session name spelled `-v` / `-h` is a session, and is pinned.
        assert!(!non_session_invocation(&strs(&["--model", "-v"])));
        assert!(!non_session_invocation(&strs(&["--model", "-V"])));
        assert!(!non_session_invocation(&strs(&["--name", "-h", "hi"])));
        assert!(!non_session_invocation(&strs(&["--model=-v"])));
        // A variadic option's FIRST value is taken whatever it looks like
        // (review r15 A1): a beta, a directory or a file named `-h` / `-v`.
        assert!(!non_session_invocation(&strs(&["--betas", "-h"])));
        assert!(!non_session_invocation(&strs(&["--add-dir", "-v", "hi"])));
        assert!(!non_session_invocation(&strs(&["--file", "-h"])));
        assert!(!non_session_invocation(&strs(&[
            "--allowedTools",
            "--help"
        ])));
        // A cluster's value letter takes the rest, and `-n` the next token:
        // `-rh` resumes a session named `h`, `-pn -h` names one `-h`.
        assert!(!non_session_invocation(&strs(&["-rh"])));
        assert!(!non_session_invocation(&strs(&["-pn", "-h"])));
        // Required-value options read from the 2.1.334 bundle (review A4):
        // `--prefill -h` prefills the text `-h`, a session.
        assert!(!non_session_invocation(&strs(&["--prefill", "-h"])));
        assert!(!non_session_invocation(&strs(&["--thinking", "-v"])));
        assert!(!non_session_invocation(&strs(&["--team-name", "--help"])));
        assert!(!non_session_invocation(&strs(&["--prefill-b64", "-h"])));
        assert!(!non_session_invocation(&strs(&[
            "--deep-link-cwd-b64",
            "-v"
        ])));
        // A subcommand word as an option value is not the first token either.
        assert!(!non_session_invocation(&strs(&["--model", "mcp"])));
        assert!(!non_session_invocation(&strs(&[
            "--add-dir",
            "a",
            "b",
            "mcp"
        ])));
    }

    /// The bash identity shim carries its own copies of both lists and of
    /// where they are read; this pins them to the Rust source of truth so a
    /// word added here cannot be missed there, and the shape of each read to
    /// the rules `non_session_invocation` follows. The cmd fallback carries
    /// NO classifier, and this pins that too.
    #[test]
    fn non_session_lists_match_the_bash_mirror_and_not_the_cmd() {
        use std::collections::BTreeSet;
        const BASH: &str = include_str!("../../resources/intercept/identity_shim.bash");
        const CMD: &str = include_str!("../../resources/intercept/identity_shim.cmd");
        const ARM: &str = ") non_session=1 ;;";
        let subs: BTreeSet<&str> = NON_SESSION_SUBCOMMANDS.iter().copied().collect();
        let flags: BTreeSet<&str> = NON_SESSION_FLAGS.iter().copied().collect();

        // ---- bash ----
        let bash_lines: Vec<&'static str> = BASH.lines().map(str::trim).collect();
        /// The `case` arm starting `first` and ending [`ARM`]: its line and
        /// its `|`-separated words.
        fn arm_list(lines: &[&'static str], first: &str) -> (usize, BTreeSet<&'static str>) {
            let at = lines
                .iter()
                .position(|l| l.starts_with(first) && l.ends_with(ARM))
                .unwrap_or_else(|| panic!("bash has no `{first}...{ARM}` arm"));
            let list = lines[at]
                .strip_suffix(ARM)
                .unwrap_or_default()
                .split('|')
                .collect();
            (at, list)
        }
        let (_, bash_subs) = arm_list(&bash_lines, "mcp|");
        let (flag_at, bash_flags) = arm_list(&bash_lines, "--version|");
        // The flag arm sits in the value-skipping walk (between its opening
        // `user_chose_session=0` and its `done`), after the `--` stop, so a
        // value or a prompt after `--` is never read as the flag.
        let walk_open = bash_lines
            .iter()
            .position(|l| *l == "user_chose_session=0")
            .expect("bash session walk");
        let walk_done = walk_open
            + bash_lines[walk_open..]
                .iter()
                .position(|l| *l == "done")
                .expect("bash walk closes");
        // Searched inside the walk only: the replacement-prompt loop after
        // it has its own `--) break ;;`, and the walk's arm also records
        // where the options end (`--) opts_end=$scan_i; break ;;`).
        let stop = walk_open
            + bash_lines[walk_open..walk_done]
                .iter()
                .position(|l| l.starts_with("--)") && l.ends_with("break ;;"))
                .expect("bash walk stops at --");
        assert!(
            stop < flag_at && flag_at < walk_done,
            "bash flag arm must be in the walk, after its `--)` stop"
        );
        // A session choice no longer ends the walk, or `--resume x --help`
        // would miss the flag the exe reads.
        assert!(
            !bash_lines[walk_open..walk_done]
                .iter()
                .any(|l| l.contains("user_chose_session=1") && l.contains("break")),
            "bash walk must not break on a session choice"
        );

        assert_eq!(bash_subs, subs, "identity_shim.bash subcommands");
        assert_eq!(bash_flags, flags, "identity_shim.bash flags");

        // ---- cmd ----
        // The cmd fallback mirrors NEITHER half and pins every run, as the
        // release before this classifier did. cmd splits an argument on `=`,
        // `,` and `;`, so a cmd-side classifier unpinned the sessions
        // `claude install, then run the tests`, `claude fix,-h`,
        // `claude x=--version` and `claude --name a=-h`; and a second
        // dispatch route for non-session runs RAN an operator group written
        // after a scan-ending `!` / `^^` / `!x!` (`claude --version ! a^&(echo
        // X`) where the pinned block aborts. No classifier state, no route,
        // no second dispatch may come back.
        for gone in [
            "NON_SESSION",
            ":non_session",
            "NS_FIRST_TOK",
            "NS_SEEN",
            "for %%S in (",
        ] {
            let hits: Vec<&str> = CMD
                .lines()
                .filter(|l| !is_cmd_comment(l))
                .filter(|l| l.contains(gone))
                .collect();
            assert!(
                hits.is_empty(),
                "identity_shim.cmd must carry no non-session classifier (`{gone}`): {hits:?}"
            );
        }
        for flag in &flags {
            let hits: Vec<&str> = CMD
                .lines()
                .filter(|l| !is_cmd_comment(l))
                .filter(|l| l.contains(&format!("\"{flag}\"")))
                .collect();
            assert!(
                hits.is_empty(),
                "identity_shim.cmd must not match the flag `{flag}`: {hits:?}"
            );
        }
        for sub in &subs {
            assert!(
                !CMD.lines()
                    .filter(|l| !is_cmd_comment(l))
                    .any(|l| l.contains(&format!("\"{sub}\""))),
                "identity_shim.cmd must not match the subcommand `{sub}`"
            );
        }
        // Only the dispatch lines after the scan run the tool: no bare
        // `(call ... %* )` block may come back.
        assert!(
            !CMD.lines()
                .filter(|l| !is_cmd_comment(l))
                .any(|l| l.trim_start().starts_with("(call")),
            "identity_shim.cmd: no bare-block dispatch"
        );
    }

    /// The text cmd still expands once `%%` pairs (a literal `%`) are taken
    /// out: what is left of `%` in it is a live expansion.
    fn cmd_live_text(line: &str) -> String {
        line.replace("%%", "")
    }

    fn is_cmd_comment(line: &str) -> bool {
        line.split_whitespace()
            .next()
            .is_some_and(|w| w.eq_ignore_ascii_case("rem"))
    }

    /// The `.cmd` templates expand argument text in as few places as they can,
    /// and never in a way that parses it as commands. Review rounds 9 to 11
    /// measured every rule here (the runtime rows in `shim_materializer`'s
    /// `cmd_shim_tests` run the same inputs):
    /// - no comment holds a live `%`: cmd percent-expands a `rem` line, so
    ///   `rem %* inside ...` with `/?` first put REM into help mode and the
    ///   rest of the line parsed as commands (`npm /? ^& type nul^>X ^& rem`
    ///   created X; `npm /?` and `claude /?` exited 255);
    ///   (the capture subroutines' line `rem # %*#`, in both templates, is
    ///   echoed on purpose and is the one exception);
    /// - the identity template reads no `%1` at all: its scan and its
    ///   operator check walk the raw command line its capture recorded. The
    ///   operator guard that tested `[%1]` in an IF was itself a place where
    ///   an argument completed a command (`^^"x] NEQ [y] md X ^"` ran md,
    ///   review 18 A1); the check now refuses a bare operator ahead of the
    ///   recursion guard and every dispatch (without one, `call ... %*` ran
    ///   `claude hi a^&echo X`'s echo);
    /// - no `%~1` anywhere: `set "TOK=%~1"` flipped the caller's quote state
    ///   and RAN the text after the `&` of `C:\"a&echo X"\x`, and a
    ///   `"%~1"==""` look-ahead ran `claude -c !"=="" echo X&rem "!`;
    /// - the install shim reads no `%1`: each SHIFT walk tried in its place
    ///   opened a new injection. It walks a CALL'd capture of `%*`, as the
    ///   identity scan does, and never puts `%*` in a FOR set: the fallback
    ///   walk over `for %%A in (%*)` ran `npm run x) do md INJ`'s md for
    ///   every kind of tool (review 25 A1), so a run it cannot capture is
    ///   refused;
    /// - each template hands `%*` on only through CALL with every value
    ///   doubled, outside any block, with delayed expansion off, so the
    ///   walk and the tool read the same text (review 23 A1/A2); shim.cmd's
    ///   nested run too, since its plain `"%REAL%" %*` line was a parse of
    ///   its own, which a .cmd tool followed with another (review 24 A1);
    /// - shim.cmd's operator refusal (an unquoted caret, `&`, `|`, `<` or `>`
    ///   in the captured text) comes after its capture and before the
    ///   recursion guard's passthrough and every dispatch (review 24 A1);
    /// - argument text is never `%`-expanded through a variable (`"%VERB%"`
    ///   ran the quoted text of `npm x"=="x" echo y&type nul>X&rem "^^^^`).
    #[test]
    fn the_cmd_scans_expand_argument_text_only_where_it_cannot_run() {
        const IDENTITY: &str = include_str!("../../resources/intercept/identity_shim.cmd");
        const INSTALL: &str = include_str!("../../resources/intercept/shim.cmd");
        for (name, body) in [("identity_shim.cmd", IDENTITY), ("shim.cmd", INSTALL)] {
            let lines: Vec<&str> = body.lines().map(str::trim_end).collect();
            // The one exception is the identity scan's capture line, a REM
            // that is echoed on purpose to record `%*` without running it
            // (prompt `#` keeps a leading `/?` from being REM's own).
            let live_comments: Vec<&&str> = lines
                .iter()
                .filter(|l| is_cmd_comment(l) && cmd_live_text(l).contains('%'))
                .filter(|l| l.trim() != "rem # %*#")
                .collect();
            assert!(
                live_comments.is_empty(),
                "{name}: a comment cmd percent-expands (write %% for %): {live_comments:?}"
            );
            let live: Vec<String> = lines.iter().map(|l| cmd_live_text(l)).collect();
            // `%~1`, `%~f2`, `%~*` and any other modifier spelling of an
            // argument: each flips the caller's quote state.
            let tilde_arg = regex::Regex::new(r"(?i)%~[a-z]*[0-9*]").unwrap();
            let bad: Vec<&String> = live.iter().filter(|l| tilde_arg.is_match(l)).collect();
            assert!(
                bad.is_empty(),
                "{name}: a %~ argument expansion flips the caller's quote state: {bad:?}"
            );
            // `%TOK%` and every substring/replace form (`%TOK:~0,-1%`,
            // `%VERB:"=%`) parse argument text as commands.
            let pct_arg = regex::Regex::new(r"(?i)%(TOK|VERB|NS_FIRST_TOK)[%:]").unwrap();
            let bad: Vec<&String> = live.iter().filter(|l| pct_arg.is_match(l)).collect();
            assert!(
                bad.is_empty(),
                "{name}: argument text %-expanded through a variable parses as commands; \
                 use delayed expansion: {bad:?}"
            );
        }

        // The identity template reads the RAW command line through its
        // echoed-REM capture (`claude_env`'s cmd scan tests run it), never a
        // numbered argument: no `%1` anywhere, since an IF that tests one
        // can be completed by the argument itself (review 18 A1). Its
        // operator refusal comes after the capture and before the recursion
        // guard's passthrough and every `call ... %*` dispatch.
        let lines: Vec<&str> = IDENTITY.lines().map(str::trim_end).collect();
        let live: Vec<String> = lines.iter().map(|l| cmd_live_text(l)).collect();
        let reads: Vec<&String> = live
            .iter()
            .filter(|l| regex::Regex::new(r"%[0-9]").unwrap().is_match(l))
            .collect();
        assert!(
            reads.is_empty(),
            "identity_shim.cmd: a numbered argument is expanded: {reads:?}"
        );
        let refuse = lines
            .iter()
            .position(|l| *l == "if \"%QSHIM_OPS%\"==\"1\" (")
            .expect("operator refusal");
        // The capture is a CALL of the subroutine whose echoed REM line is
        // the record; it is in no block and no FOR body (review 23 A2/A3).
        let capture = lines
            .iter()
            .position(|l| l.starts_with("call :scan_argv_capture %%* %%QSHIM_SENT%% >"))
            .expect("capture line");
        let capture_sub = lines
            .iter()
            .position(|l| *l == ":scan_argv_capture")
            .expect("capture subroutine");
        assert_eq!(
            lines.get(capture_sub + 2).map(|l| l.trim()),
            Some("rem # %*#"),
            "identity_shim.cmd: the capture subroutine echoes one REM line"
        );
        // The last guard test is the recursion guard (the first is the
        // resolver's unresolved-and-nested exit).
        let recursion = lines
            .iter()
            .rposition(|l| l.starts_with("if \"%QONTINUI_INSTALL_INTERCEPT_GUARD%\"==\"1\""))
            .expect("recursion guard");
        let dispatches: Vec<usize> = lines
            .iter()
            .enumerate()
            .filter(|&(i, l)| !is_cmd_comment(l) && l.contains("%*") && i != capture)
            .map(|(i, _)| i)
            .collect();
        assert!(!dispatches.is_empty(), "identity_shim.cmd: a dispatch line");
        assert!(
            capture < refuse && refuse < recursion && dispatches.iter().all(|&d| refuse < d),
            "identity_shim.cmd: the operator refusal runs after the capture and before the \
             recursion guard and every dispatch"
        );

        let lines: Vec<&str> = INSTALL.lines().map(str::trim_end).collect();
        assert!(
            lines.contains(&"call :classify_capture %%* >\"%CLS_DIR%\\args.txt\""),
            "shim.cmd: the classify walk reads a CALL'd capture"
        );
        // `%*` in a FOR set is parsed as part of the FOR: `x) do md INJ`
        // closed the set and ran md (review 25 A1). No live line names `%*`
        // inside a FOR, IF or SET.
        let in_for: Vec<&&str> = lines
            .iter()
            .filter(|l| !is_cmd_comment(l))
            .filter(|l| {
                let t = l.trim_start().to_ascii_lowercase();
                l.contains("%*")
                    && (t.starts_with("for ") || t.starts_with("if ") || t.starts_with("set "))
            })
            .collect();
        assert!(
            in_for.is_empty(),
            "shim.cmd: %* in a FOR set, IF or SET: {in_for:?}"
        );
        assert!(
            !lines.iter().any(|l| l.contains(":classify_args")),
            "shim.cmd: the fallback walk is back"
        );
        assert!(
            !lines.iter().any(|l| cmd_live_text(l).contains("%1")),
            "shim.cmd: no SHIFT walk over %1"
        );

        // The lines that hand `%*` on (every non-comment line that names it,
        // a FOR line included: the check above has none).
        //
        // A CALL line names every value DOUBLED (`call "%%REAL%%" %%* ...`):
        // the line's own pass only undoubles them and CALL's second pass
        // inserts each once, never scanning what it inserted. With a single
        // `%`, CALL expanded the argument text a second time: a quote the
        // operator check saw could be gone by then, and `claude
        // %"%^"%"%&md X` ran md (review 21 A1), `npm %"%^"%"%&md X%"%` too
        // (review 22). So no CALL line keeps a live `%` once its `%%` pairs
        // are taken out.
        //
        // Every line that hands `%*` on in either template is a CALL, and
        // none sits inside a parenthesised block: a line feed reaching `%*` is a command separator inside a
        // block, where `))` closed it and a pipe after it ran (review 23 A2),
        // and outside one cmd drops the rest of the line. The walk and the
        // tool are handed the arguments by the same CALL, with delayed
        // expansion OFF on both, so they read the same text: review 23 A1
        // measured a walk under delayed expansion classifying `npm
        // --message=! install --message=! left-pad` by `left-pad` while an
        // .exe npm got the install; review 22 A1 a dispatch under it
        // unquoting an operator the check saw quoted.
        let handoffs = |body: &'static str| -> Vec<&'static str> {
            body.lines()
                .map(str::trim_end)
                .filter(|l| !is_cmd_comment(l))
                .filter(|l| l.contains("%*"))
                .collect()
        };
        for (name, body) in [("identity_shim.cmd", IDENTITY), ("shim.cmd", INSTALL)] {
            for l in handoffs(body) {
                assert!(
                    !l.starts_with(' '),
                    "{name}: a line handing %* on sits inside a block: {l}"
                );
                if l.starts_with("call ") {
                    // A capture CALL's redirect target (`>"%ARGV_DIR%\..."`)
                    // is the shim's own temp path, not argument text: the
                    // redirect is parsed off the line before CALL's pass.
                    let args = l.split(" >\"").next().unwrap_or(l);
                    assert!(
                        !cmd_live_text(args).contains('%'),
                        "{name}: a CALL line expands a value on its own pass, so CALL \
                         expands it twice: {l}"
                    );
                } else {
                    panic!("{name}: a line handing %* on that is not a CALL: {l}");
                }
            }
            // Every such line runs with delayed expansion off: the nearest
            // setlocal above it turns it off.
            let code: Vec<&str> = body
                .lines()
                .map(str::trim_end)
                .filter(|l| !is_cmd_comment(l))
                .collect();
            for (i, l) in code.iter().enumerate() {
                if !handoffs(body).contains(l) {
                    continue;
                }
                let nearest = code[..i]
                    .iter()
                    .rev()
                    .find(|p| p.trim_start().starts_with("setlocal "));
                assert_eq!(
                    nearest.map(|p| p.trim()),
                    Some("setlocal DisableDelayedExpansion"),
                    "{name}: `{l}` is handed %* with delayed expansion on"
                );
            }
        }
        let at = IDENTITY.find("\n:scan_args_done").expect("scan anchor");
        let calls = handoffs(IDENTITY.get(at..).unwrap_or_default());
        // Pinned, not pinned, and a bare `--` run's flags put before the
        // arguments (review 25 A8), each by path and by name.
        assert_eq!(
            calls.len(),
            6,
            "identity_shim.cmd: three dispatches, by path and by name"
        );
        for l in &calls {
            assert!(
                l.starts_with("call \"%%REAL%%\" %%* ")
                    || l.starts_with("call %%TOOL%% %%* ")
                    || *l == "call \"%%REAL%%\" %%QSHIM_PRE%% %%*"
                    || *l == "call %%TOOL%% %%QSHIM_PRE%% %%*",
                "identity_shim.cmd: a dispatch of another form: {l}"
            );
        }
        let shim_calls = handoffs(INSTALL);
        for l in &shim_calls {
            assert!(
                *l == "call :classify_capture %%* >\"%CLS_DIR%\\args.txt\""
                    || *l == "call \"%%REAL%%\" %%*"
                    || *l == "call %%TOOL%% %%*",
                "shim.cmd: a line handing %* on outside its forms: {l}"
            );
        }
        // The operator refusal comes after the capture and before the
        // nested run's passthrough and every dispatch; the recursion guard
        // only picks the dispatch now, after it.
        assert!(
            !lines.iter().any(|l| *l == ":guarded_passthrough"),
            "shim.cmd: the plain-line nested passthrough is back"
        );
        let cls_capture = lines
            .iter()
            .position(|l| l.starts_with("call :classify_capture %%* >"))
            .expect("shim.cmd: capture line");
        let cls_refuse = lines
            .iter()
            .position(|l| *l == "if \"%CLS_OPS%\"==\"1\" (")
            .expect("shim.cmd: operator refusal");
        let nested = lines
            .iter()
            .position(|l| {
                l.starts_with("if \"%QSHIM_NESTED%\"==\"1\" ") && l.ends_with("goto :passthrough")
            })
            .expect("shim.cmd: nested run to the passthrough");
        let dispatches: Vec<usize> = lines
            .iter()
            .enumerate()
            .filter(|(_, l)| **l == "call \"%%REAL%%\" %%*" || **l == "call %%TOOL%% %%*")
            .map(|(i, _)| i)
            .collect();
        assert_eq!(
            dispatches.len(),
            4,
            "shim.cmd: install and passthrough, by path and name"
        );
        assert!(
            cls_capture < cls_refuse
                && cls_refuse < nested
                && dispatches.iter().all(|&d| cls_refuse < d),
            "shim.cmd: the operator refusal runs after the capture and before the \
             nested passthrough and every dispatch"
        );
    }

    #[test]
    fn identity_settings_args_only_for_claude_with_existing_file() {
        let tmp = tempfile::tempdir().unwrap();
        let file = tmp.path().join("settings.json");
        std::fs::write(&file, b"{}").unwrap();
        let path = file.to_string_lossy().into_owned();

        // claude + existing file ⇒ the two-entry pair.
        assert_eq!(
            identity_settings_args(IdentityTool::Claude, Some(&path)),
            vec!["--settings".to_string(), path.clone()]
        );
        // gemini never gets --settings.
        assert!(identity_settings_args(IdentityTool::Gemini, Some(&path)).is_empty());
        // Missing file / empty / unset ⇒ nothing (fail-open).
        let missing = tmp.path().join("nope.json").to_string_lossy().into_owned();
        assert!(identity_settings_args(IdentityTool::Claude, Some(&missing)).is_empty());
        assert!(identity_settings_args(IdentityTool::Claude, Some("")).is_empty());
        assert!(identity_settings_args(IdentityTool::Claude, Some("  ")).is_empty());
        assert!(identity_settings_args(IdentityTool::Claude, None).is_empty());
    }

    /// The policy marker survives ONLY on a claude launch that passes the
    /// COMPOSED file (the inherited `QONTINUI_POLICY_DELIVERED_FILE`) to the
    /// file carrier, in either spelling. A nested `claude` typed inside a
    /// session inherits the marker but not the body — bare, inline, or with a
    /// file of its own — so it must lose it, or the policy hook would skip a
    /// body that session never received.
    #[test]
    fn policy_delivered_sha_is_kept_only_for_the_exact_composed_file() {
        let composed = Some("/x/spawn-1.md");
        let with_file = strs(&["--append-system-prompt-file", "/x/spawn-1.md", "-p", "hi"]);
        let attached = strs(&["--append-system-prompt-file=/x/spawn-1.md"]);
        assert!(keeps_policy_delivered_sha(
            IdentityTool::Claude,
            &with_file,
            composed
        ));
        assert!(keeps_policy_delivered_sha(
            IdentityTool::Claude,
            &attached,
            composed
        ));

        // The composed file as a prompt word after `--`, either spelling, is
        // not delivered: dropped.
        for positional in [
            strs(&["--", "--append-system-prompt-file", "/x/spawn-1.md"]),
            strs(&["--", "--append-system-prompt-file=/x/spawn-1.md"]),
        ] {
            assert!(!keeps_policy_delivered_sha(
                IdentityTool::Claude,
                &positional,
                composed
            ));
        }

        // A nested claude with its OWN file, either spelling: dropped.
        let own = strs(&["-p", "--append-system-prompt-file", "./eval.md"]);
        let own_attached = strs(&["--append-system-prompt-file=./eval.md"]);
        assert!(!keeps_policy_delivered_sha(
            IdentityTool::Claude,
            &own,
            composed
        ));
        assert!(!keeps_policy_delivered_sha(
            IdentityTool::Claude,
            &own_attached,
            composed
        ));
        // The composed path as a VALUE of some other flag, or dangling: dropped.
        let elsewhere = strs(&["--append-system-prompt-file", "./eval.md", "/x/spawn-1.md"]);
        assert!(!keeps_policy_delivered_sha(
            IdentityTool::Claude,
            &elsewhere,
            composed
        ));
        let dangling = strs(&["--append-system-prompt-file"]);
        assert!(!keeps_policy_delivered_sha(
            IdentityTool::Claude,
            &dangling,
            composed
        ));

        let inline = strs(&["--append-system-prompt", "briefing"]);
        let bare = strs(&["-p", "hi"]);
        assert!(!keeps_policy_delivered_sha(
            IdentityTool::Claude,
            &inline,
            composed
        ));
        assert!(!keeps_policy_delivered_sha(
            IdentityTool::Claude,
            &bare,
            composed
        ));
        assert!(!keeps_policy_delivered_sha(
            IdentityTool::Claude,
            &[],
            composed
        ));
        // A near-miss token is not the flag.
        assert!(!keeps_policy_delivered_sha(
            IdentityTool::Claude,
            &strs(&["--append-system-prompt-files=/x/spawn-1.md"]),
            composed
        ));
        // A replacement prompt beside the composed file: withheld (either
        // spelling); the same token after `--` is prompt text.
        for replacement in [
            strs(&[
                "--append-system-prompt-file",
                "/x/spawn-1.md",
                "--system-prompt",
                "x",
            ]),
            strs(&[
                "--system-prompt-file=/t.md",
                "--append-system-prompt-file=/x/spawn-1.md",
            ]),
        ] {
            assert!(
                !keeps_policy_delivered_sha(IdentityTool::Claude, &replacement, composed),
                "{replacement:?}"
            );
        }
        let after_terminator = strs(&[
            "--append-system-prompt-file",
            "/x/spawn-1.md",
            "--",
            "--system-prompt",
        ]);
        assert!(keeps_policy_delivered_sha(
            IdentityTool::Claude,
            &after_terminator,
            composed
        ));
        // Value-aware (review 34 finding 4; the `.cmd` and bash shims carry
        // the same rows). A required-value option takes its next token,
        // whatever it looks like: here the flag is `--name`'s value, so
        // Claude Code reads no file and the marker drops ...
        for value_of_name in [
            strs(&["--name", "--append-system-prompt-file", "/x/spawn-1.md"]),
            strs(&["-n", "--append-system-prompt-file=/x/spawn-1.md"]),
            strs(&["--model", "--append-system-prompt-file", "/x/spawn-1.md"]),
        ] {
            assert!(
                !keeps_policy_delivered_sha(IdentityTool::Claude, &value_of_name, composed),
                "{value_of_name:?}"
            );
        }
        // ... and here the `--` is `--name`'s value, so it ends nothing and
        // Claude Code reads the file: kept.
        for dashdash_is_a_value in [
            strs(&[
                "--name",
                "--",
                "--append-system-prompt-file",
                "/x/spawn-1.md",
            ]),
            strs(&["-n", "--", "--append-system-prompt-file=/x/spawn-1.md"]),
        ] {
            assert!(
                keeps_policy_delivered_sha(IdentityTool::Claude, &dashdash_is_a_value, composed),
                "{dashdash_is_a_value:?}"
            );
            // The keep is decided on the argv that is exec'd: no `--` here
            // ends the options, so the shim's flags go after everything and
            // the file stays an option's value (review 35 A1).
            let settings = strs(&["--settings", "S"]);
            let mcp = strs(&["--mcp-config", "M"]);
            assert_eq!(
                identity_argv(
                    IdentityTool::Claude,
                    &dashdash_is_a_value,
                    &settings,
                    &mcp,
                    Some("pin-1"),
                    false
                ),
                [
                    dashdash_is_a_value.clone(),
                    settings,
                    mcp,
                    strs(&["--session-id", "pin-1"])
                ]
                .concat(),
                "{dashdash_is_a_value:?}"
            );
        }
        // A short cluster's value-taking letter or a variadic option's first
        // value takes the flag as a value: no file is read, dropped (review
        // 35 A8; the `.cmd` and bash shims carry the same rows).
        for flag_is_a_value in [
            strs(&["-pn", "--append-system-prompt-file", "/x/spawn-1.md", "hi"]),
            strs(&["--add-dir", "--append-system-prompt-file", "/x/spawn-1.md"]),
            strs(&[
                "--betas",
                "--append-system-prompt-file",
                "/x/spawn-1.md",
                "hi",
            ]),
        ] {
            assert!(
                !keeps_policy_delivered_sha(IdentityTool::Claude, &flag_is_a_value, composed),
                "{flag_is_a_value:?}"
            );
        }
        // The option is not variadic: its LAST value is the one read (review
        // 35 A7), so only a last occurrence naming the composed file keeps.
        for (argv, kept) in [
            (
                strs(&[
                    "--append-system-prompt-file",
                    "/x/spawn-1.md",
                    "--append-system-prompt-file",
                    "./eval.md",
                ]),
                false,
            ),
            (
                strs(&[
                    "--append-system-prompt-file=/x/spawn-1.md",
                    "--append-system-prompt-file=./eval.md",
                ]),
                false,
            ),
            (
                strs(&[
                    "--append-system-prompt-file",
                    "./eval.md",
                    "--append-system-prompt-file=/x/spawn-1.md",
                ]),
                true,
            ),
            (
                strs(&[
                    "--append-system-prompt-file",
                    "/x/spawn-1.md",
                    "--append-system-prompt-file",
                ]),
                false,
            ),
            // The second flag is `--name`'s value, so the first one decides.
            (
                strs(&[
                    "--append-system-prompt-file",
                    "/x/spawn-1.md",
                    "--name",
                    "--append-system-prompt-file",
                    "./eval.md",
                ]),
                true,
            ),
            // A cluster re-reading `--` ends the options, so the flag is
            // prompt text (review 36 #14). `-pd`: `-d` takes an optional
            // value, never an option-looking one, so the flag is read (the
            // cmd fallback drops it, the safe direction); `-n-` gives `-n`
            // the value `-`, and the flag after it is read too.
            (
                strs(&["-p-", "--append-system-prompt-file", "/x/spawn-1.md"]),
                false,
            ),
            (
                strs(&["-pd", "--append-system-prompt-file", "/x/spawn-1.md"]),
                true,
            ),
            (
                strs(&["-n-", "--append-system-prompt-file", "/x/spawn-1.md"]),
                true,
            ),
        ] {
            assert_eq!(
                keeps_policy_delivered_sha(IdentityTool::Claude, &argv, composed),
                kept,
                "{argv:?}"
            );
        }
        // A replacement flag in a cluster's dash re-read (`-p-system-prompt`
        // is `-p --system-prompt`): withheld (review 38 A2).
        assert!(!keeps_policy_delivered_sha(
            IdentityTool::Claude,
            &strs(&[
                "-p-system-prompt",
                "x",
                "--append-system-prompt-file",
                "/x/spawn-1.md",
            ]),
            composed
        ));
        // The re-read starts past the whole boolean run, a `c` included
        // (review 39 A1): a later file replaces the delivered one, and a
        // replacement prompt withholds it.
        for argv in [
            &[
                "--append-system-prompt-file",
                "/x/spawn-1.md",
                "-c-append-system-prompt-file=./eval.md",
            ][..],
            &[
                "--append-system-prompt-file",
                "/x/spawn-1.md",
                "-pc-system-prompt=x",
            ],
            &[
                "-c-system-prompt",
                "x",
                "--append-system-prompt-file",
                "/x/spawn-1.md",
            ],
        ] {
            assert!(
                !keeps_policy_delivered_sha(IdentityTool::Claude, &strs(argv), composed),
                "{argv:?}"
            );
        }
        // A replacement flag Claude Code reads past such a `--`: withheld.
        assert!(!keeps_policy_delivered_sha(
            IdentityTool::Claude,
            &strs(&[
                "--name",
                "--",
                "--system-prompt",
                "x",
                "--append-system-prompt-file",
                "/x/spawn-1.md",
            ]),
            composed
        ));
        // No inherited file (or an empty one): nothing to match, never kept.
        assert!(!keeps_policy_delivered_sha(
            IdentityTool::Claude,
            &with_file,
            None
        ));
        assert!(!keeps_policy_delivered_sha(
            IdentityTool::Claude,
            &with_file,
            Some("")
        ));
        assert!(!keeps_policy_delivered_sha(
            IdentityTool::Gemini,
            &with_file,
            composed
        ));
        assert_eq!(POLICY_DELIVERED_SHA_ENV, "QONTINUI_POLICY_DELIVERED_SHA");
        assert_eq!(POLICY_DELIVERED_FILE_ENV, "QONTINUI_POLICY_DELIVERED_FILE");
    }

    #[test]
    fn identity_mcp_config_args_only_for_claude_with_existing_file() {
        let tmp = tempfile::tempdir().unwrap();
        let file = tmp.path().join("coord-mcp.json");
        std::fs::write(&file, b"{}").unwrap();
        let path = file.to_string_lossy().into_owned();

        // claude + existing file ⇒ the two-entry pair.
        assert_eq!(
            identity_mcp_config_args(IdentityTool::Claude, Some(&path)),
            vec!["--mcp-config".to_string(), path.clone()]
        );
        // gemini never gets --mcp-config (no such flag).
        assert!(identity_mcp_config_args(IdentityTool::Gemini, Some(&path)).is_empty());
        // Missing file / empty / unset ⇒ nothing (fail-open — no broken server).
        let missing = tmp.path().join("nope.json").to_string_lossy().into_owned();
        assert!(identity_mcp_config_args(IdentityTool::Claude, Some(&missing)).is_empty());
        assert!(identity_mcp_config_args(IdentityTool::Claude, Some("")).is_empty());
        assert!(identity_mcp_config_args(IdentityTool::Claude, Some("  ")).is_empty());
        assert!(identity_mcp_config_args(IdentityTool::Claude, None).is_empty());
    }

    /// The self-provisioned config is re-exported only when `claude` is given
    /// it; a failed mint (no path, a missing file) or gemini leaves the
    /// inherited variable alone.
    #[test]
    fn minted_mcp_config_export_only_for_a_config_claude_is_given() {
        let tmp = tempfile::tempdir().unwrap();
        let file = tmp.path().join("minted.json");
        std::fs::write(&file, b"{}").unwrap();
        assert_eq!(
            minted_mcp_config_export(IdentityTool::Claude, Some(&file)),
            Some(file.to_string_lossy().into_owned())
        );
        assert_eq!(minted_mcp_config_export(IdentityTool::Claude, None), None);
        let missing = tmp.path().join("gone.json");
        assert_eq!(
            minted_mcp_config_export(IdentityTool::Claude, Some(&missing)),
            None
        );
        assert_eq!(
            minted_mcp_config_export(IdentityTool::Gemini, Some(&file)),
            None
        );
    }

    /// §5 fail-open: gemini has no `--mcp-config` flag, so the fallback must
    /// never fire for it — the check is BEFORE any runner discovery, so this
    /// also proves gemini pays zero cost (no breadcrumb read, no HTTP).
    #[test]
    fn self_provision_never_fires_for_gemini() {
        assert!(self_provision_mcp_config(IdentityTool::Gemini).is_none());
    }

    /// §5 fail-open, the whole-chain assertion: with NOTHING listening on the
    /// loopback and (in CI) no breadcrumb at all, the fallback returns `None`
    /// rather than panicking or erroring — so the caller appends nothing and
    /// execs the real tool unchanged. This is the shim's hardest invariant.
    ///
    /// It cannot assert `Some` without a live runner + the flag + the marker, so
    /// the useful assertion is the fail-open one: whatever the local machine's
    /// posture, this call must return, never panic. (On the operator's box a
    /// live runner in the DEFAULT posture answers 403 → also `None`.)
    #[test]
    fn self_provision_fails_open_without_a_reachable_minting_runner() {
        // Must not panic on any path; a machine with a live runner in the
        // default (flag-off) posture 403s, which is also None.
        let _ = self_provision_mcp_config(IdentityTool::Claude);
    }

    /// §6 dark-posture short-circuit: when the opt-in marker is ABSENT,
    /// `self_provision` returns `None` WITHOUT any breadcrumb read or loopback
    /// POST — one stat and out. Asserted whenever the local machine has not opted
    /// in (the common case, incl. CI); a no-op on a box that HAS opted in.
    /// `dirs::home_dir()` uses the OS known-folder API on Windows, so home cannot
    /// be redirected via env here — this observes the real posture rather than
    /// faking one.
    #[test]
    fn self_provision_short_circuits_when_not_opted_in() {
        if !session_identity_marker_exists() {
            assert!(
                self_provision_mcp_config(IdentityTool::Claude).is_none(),
                "marker absent ⇒ no mint attempt, fail-open to None"
            );
        }
    }

    /// The record-named key reader: fail-open `None` for a missing file, an
    /// empty or whitespace-only file, and a path whose file name does not carry
    /// the shared `runner-loopback-key` stem (validation, not derivation — the
    /// path still comes from the record); `Some(trimmed)` otherwise. Pure
    /// temp-dir I/O, no env, no process-global state.
    #[test]
    fn read_loopback_handshake_key_trims_and_fails_open() {
        let dir = tempfile::tempdir().unwrap();
        let stem = qontinui_runner_lib::profile_cli::RUNNER_LOOPBACK_KEY_FILE;
        let named = |n: &str| dir.path().join(n);

        // Missing ⇒ None.
        assert_eq!(
            read_loopback_handshake_key(&named(&format!("{stem}-9876"))),
            None
        );

        // Empty / whitespace-only ⇒ None (not an empty header).
        let empty = named(&format!("{stem}-9877"));
        std::fs::write(&empty, b"").unwrap();
        assert_eq!(read_loopback_handshake_key(&empty), None);
        std::fs::write(&empty, b"  \n\t \n").unwrap();
        assert_eq!(read_loopback_handshake_key(&empty), None);

        // Content with surrounding whitespace ⇒ Some(trimmed).
        let good = named(&format!("{stem}-9878"));
        std::fs::write(&good, b"  0123456789abcdef\n").unwrap();
        assert_eq!(
            read_loopback_handshake_key(&good).as_deref(),
            Some("0123456789abcdef")
        );

        // A readable file whose name lacks the stem ⇒ None, unread. The record
        // told us where the key is; it may not turn us into a reader of an
        // arbitrary file.
        let foreign = named("not-a-key-file");
        std::fs::write(&foreign, b"0123456789abcdef").unwrap();
        assert_eq!(read_loopback_handshake_key(&foreign), None);
        let bare_dir = dir.path();
        assert_eq!(read_loopback_handshake_key(bare_dir), None);
    }

    /// §6 wedged-runner guard: the self-provision mint uses a SHORT read timeout
    /// so a live-but-wedged runner can't stall every bare `claude` launch up to
    /// the 20s general timeout. Guards against a regression that reverts it.
    #[test]
    fn provision_read_timeout_is_short() {
        assert!(
            PROVISION_RW_TIMEOUT < RW_TIMEOUT,
            "the mint POST must not inherit the 20s general read timeout"
        );
        assert!(
            PROVISION_RW_TIMEOUT <= CONNECT_TIMEOUT,
            "a tiny local mint needs no more than the connect budget"
        );
    }

    /// A minted document lands in a temp file whose path `identity_mcp_config_args`
    /// accepts — i.e. the §5 fallback composes with the existing env path rather
    /// than bypassing its `is_file` check. And the credential file is deleted
    /// when the `TempPath` drops (the `claude` child has exited by then).
    #[test]
    fn minted_config_materializes_a_readable_temp_file_then_self_deletes() {
        let doc = r#"{"mcpServers":{"coord-mcp":{"type":"http","url":"http://127.0.0.1:9876/coord-mcp","headers":{"X-Coord-Mcp-Proxy-Key":"nonce-1"}}}}"#;
        let path = write_temp_mcp_config(doc).expect("temp config must materialize");
        let as_str = path.to_str().expect("temp path is utf-8").to_string();

        // Round-trips byte-exact: the runner's document is what claude reads.
        assert_eq!(std::fs::read_to_string(&as_str).unwrap(), doc);
        // It is NOT in a repo working tree — no stray file to commit, no
        // worktree-guard interaction, no project-.mcp.json approval prompt.
        assert!(PathBuf::from(&as_str).starts_with(env::temp_dir()));
        // The existing arg builder accepts it (is_file passes) — one code path
        // for the env config and the minted one.
        assert_eq!(
            identity_mcp_config_args(IdentityTool::Claude, Some(&as_str)),
            vec!["--mcp-config".to_string(), as_str.clone()]
        );
        // On Unix the live credential is owner-only.
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&as_str).unwrap().permissions().mode();
            assert_eq!(
                mode & 0o077,
                0,
                "a live credential must not be group/world readable"
            );
        }

        // Dropping the handle deletes it — the credential does not outlive the
        // session that used it.
        drop(path);
        assert!(!PathBuf::from(&as_str).exists());
    }

    /// §6 SELF-SPAWN TRAP. With the PERSISTENT identity dir on PATH holding a
    /// `claude.exe`, AND a per-PTY identity dir prepended over it (the
    /// runner-spawned-terminal ordering), resolution must skip BOTH and find the
    /// real claude. If the persistent dir were not excluded, the stub would
    /// resolve its own twin — the infinite self-spawn the module docs name.
    ///
    /// Drives the pure core with an explicit PATH + explicit own-dirs, mirroring
    /// `own_shim_dirs`'s third entry, so it never mutates process-global env
    /// (that mutation reddened CI on 2026-07-11).
    #[test]
    fn persistent_identity_dir_is_excluded_and_composes_with_a_per_pty_dir() {
        let tmp = tempfile::tempdir().unwrap();
        let per_pty = tmp.path().join("qontinui-identity-term-1");
        let persistent = tmp.path().join("identity-shim");
        let realbin = tmp.path().join("realbin");
        for d in [&per_pty, &persistent, &realbin] {
            std::fs::create_dir_all(d).unwrap();
        }
        let exe = if cfg!(windows) {
            "claude.exe"
        } else {
            "claude"
        };
        // An identically-named stub in BOTH of our dirs — the whole trap.
        std::fs::write(per_pty.join(exe), b"stub").unwrap();
        std::fs::write(persistent.join(exe), b"stub").unwrap();
        std::fs::write(realbin.join(exe), b"real").unwrap();

        // The real ordering: per-PTY prepended, persistent (USER PATH) after it.
        let sep = if cfg!(windows) { ";" } else { ":" };
        let path = format!(
            "{}{sep}{}{sep}{}",
            per_pty.display(),
            persistent.display(),
            realbin.display()
        );

        let got = resolve_real_in(
            "claude",
            &[per_pty.clone(), persistent.clone()],
            OsStr::new(&path),
        )
        .expect("must resolve the REAL claude");
        assert_eq!(
            normalize_dir(got.parent().unwrap()),
            normalize_dir(&realbin),
            "must skip the per-PTY dir AND the persistent dir — never resolve itself"
        );

        // The persistent dir alone (a BARE terminal: no per-PTY dir on PATH,
        // and SHIM_DIR_ENV unset) must also skip itself.
        let bare_path = format!("{}{sep}{}", persistent.display(), realbin.display());
        let got_bare = resolve_real_in("claude", &[persistent.clone()], OsStr::new(&bare_path))
            .expect("must resolve the REAL claude from a bare terminal");
        assert_eq!(
            normalize_dir(got_bare.parent().unwrap()),
            normalize_dir(&realbin)
        );
    }

    /// `own_shim_dirs` must ACTUALLY contain the persistent identity dir — the
    /// exclusion above is only real if the production list carries it. This is
    /// the regression that fails if someone drops the third entry: the
    /// `current_exe().parent()` entry does NOT cover it (that is the per-PTY dir
    /// whenever a runner-spawned terminal prepends one), and it is fallible.
    #[test]
    fn own_shim_dirs_carries_the_persistent_identity_dir() {
        let Some(persistent) = qontinui_runner_lib::profile_cli::identity_shim_dir() else {
            return; // no home dir in this environment — nothing to assert
        };
        let dirs = own_shim_dirs();
        assert!(
            dirs.iter().any(|d| d == &persistent),
            "own_shim_dirs must exclude the persistent identity dir {} — otherwise a \
             persistent on-PATH claude.exe resolves itself (self-spawn loop); got {dirs:?}",
            persistent.display()
        );
        // No duplicates — the dedup in `push` holds even when two sources agree.
        let mut sorted = dirs.clone();
        sorted.sort();
        sorted.dedup();
        assert_eq!(sorted.len(), dirs.len(), "own_shim_dirs must not duplicate");
    }

    #[test]
    fn identity_argv_composition() {
        let multiline = "You are in a runner pane.\nSecond line \"quoted\" & <cmd|metachars>";
        let orig = strs(&["--append-system-prompt", multiline, "--version"]);
        let settings = strs(&["--settings", "C:\\hooks\\s.json"]);
        let mcp = strs(&["--mcp-config", "C:\\cfg\\coord.json"]);

        // Pinned + not user-chose ⇒ original (byte-exact) + settings + mcp-config
        // + pin, with `--mcp-config` BEFORE `--session-id` (the variadic must be
        // terminated by a following `--`-flag, never trail the argv).
        let got = identity_argv(
            IdentityTool::Claude,
            &orig,
            &settings,
            &mcp,
            Some("pin-123"),
            false,
        );
        assert_eq!(
            got,
            strs(&[
                "--append-system-prompt",
                multiline,
                "--version",
                "--settings",
                "C:\\hooks\\s.json",
                "--mcp-config",
                "C:\\cfg\\coord.json",
                "--session-id",
                "pin-123",
            ])
        );
        // The multi-line arg passes through BYTE-EXACT (the 2026-07-03 P0: the
        // .cmd shim mangled/refused exactly this argument class).
        assert_eq!(got[1], multiline);
        // Variadic-safety invariant: --mcp-config's pair precedes --session-id.
        let mcp_pos = got.iter().position(|a| a == "--mcp-config").unwrap();
        let sid_pos = got.iter().position(|a| a == "--session-id").unwrap();
        assert!(mcp_pos < sid_pos, "--mcp-config must precede --session-id");

        // A `--` in the original args keeps everything of ours ahead of it, and
        // what follows it byte-exact, flag-shaped or not.
        let with_terminator = strs(&["--verbose", "--", "the prompt", "--settings", "--"]);
        assert_eq!(
            identity_argv(
                IdentityTool::Claude,
                &with_terminator,
                &settings,
                &mcp,
                Some("pin-123"),
                false
            ),
            strs(&[
                "--verbose",
                "--settings",
                "C:\\hooks\\s.json",
                "--mcp-config",
                "C:\\cfg\\coord.json",
                "--session-id",
                "pin-123",
                "--",
                "the prompt",
                "--settings",
                "--",
            ])
        );
        // The terminator is the one Claude Code reads (review 35 A1): a `--`
        // that is an option's value ends nothing, so ours go before the NEXT
        // `--`, or after everything when there is none; a cluster that
        // re-reads `--` (`-p-`) ends the options at that entry.
        let ours = strs(&["--settings", "S", "--mcp-config", "M", "--session-id", "p"]);
        for (argv, at) in [
            (&["--name", "--", "x", "--", "y"][..], 3),
            (&["-n", "--", "--model", "--", "--", "y"], 4),
            (&["--add-dir", "--", "--", "y"], 2),
            (&["--add-dir", "d1", "d2", "--", "y"], 3),
            (&["-p-", "y"], 0),
            (&["-v", "-pv-", "y"], 1),
            (&["-n-", "y"], 2),
            (&["--name", "--"], 2),
            (&["--model", "--", "--", "--"], 2),
        ] {
            let orig = strs(argv);
            let (head, tail) = orig.split_at(at);
            assert_eq!(
                identity_argv(
                    IdentityTool::Claude,
                    &orig,
                    &strs(&["--settings", "S"]),
                    &strs(&["--mcp-config", "M"]),
                    Some("p"),
                    false
                ),
                [head.to_vec(), ours.clone(), tail.to_vec()].concat(),
                "{argv:?}"
            );
        }
        // Gemini keeps the first literal `--`.
        assert_eq!(
            identity_argv(
                IdentityTool::Gemini,
                &strs(&["--name", "--", "x"]),
                &[],
                &[],
                Some("p"),
                false
            ),
            strs(&["--name", "--session-id", "p", "--", "x"])
        );
        // ...and a session-looking prompt after `--` is not the user's choice,
        // nor is a bare `resume` (Claude Code has no such subcommand).
        assert!(!user_chose_session(&strs(&["--", "resume"])));
        assert!(!user_chose_session(&strs(&["resume", "--", "the prompt"])));
        // A `-c` before `--` is still the user's choice.
        assert!(!user_chose_session(&strs(&["--", "-c"])));
        assert!(user_chose_session(&strs(&["-c", "--", "the prompt"])));

        // User chose ⇒ no pin appended, settings + mcp-config still delivered.
        assert_eq!(
            identity_argv(
                IdentityTool::Claude,
                &orig,
                &settings,
                &mcp,
                Some("pin-123"),
                true
            ),
            [orig.clone(), settings.clone(), mcp.clone()].concat()
        );
        // No pinned id ⇒ no pin appended (settings + mcp-config still delivered).
        assert_eq!(
            identity_argv(IdentityTool::Claude, &orig, &settings, &mcp, None, false),
            [orig.clone(), settings.clone(), mcp.clone()].concat()
        );
        assert_eq!(
            identity_argv(
                IdentityTool::Claude,
                &orig,
                &settings,
                &mcp,
                Some(""),
                false
            ),
            [orig.clone(), settings.clone(), mcp.clone()].concat()
        );
        // No settings, no mcp-config ⇒ original + pin only.
        assert_eq!(
            identity_argv(IdentityTool::Claude, &orig, &[], &[], Some("p"), false),
            [orig.clone(), strs(&["--session-id", "p"])].concat()
        );
        // mcp-config without settings ⇒ original + mcp-config + pin.
        assert_eq!(
            identity_argv(IdentityTool::Claude, &orig, &[], &mcp, Some("p"), false),
            [orig.clone(), mcp.clone(), strs(&["--session-id", "p"])].concat()
        );
    }

    #[test]
    fn shim_beacon_body_reports_surface_and_decision_flags() {
        let body = shim_beacon_body("claude", false, true, true, true);
        assert!(body.starts_with('{') && body.ends_with('}'));
        // The exe surface discriminator — the script shims omit this field, so
        // its presence is what tells the runner logs the NATIVE stub fired.
        assert!(body.contains("\"surface\":\"exe\""));
        assert!(body.contains("\"tool\":\"claude\""));
        assert!(body.contains("\"event\":\"invoked\""));
        // Detail line mirrors the .cmd/.bash beacons' key=value format.
        assert!(body.contains(
            "\"detail\":\"user_session_id=false settings=true mcp_config=true pinned=true\""
        ));
        assert!(body.contains("\"terminal_id\":"));
        assert!(!body.contains('\n'));

        // Flag permutations land verbatim in the detail line.
        let body2 = shim_beacon_body("gemini", true, false, false, false);
        assert!(body2.contains("\"tool\":\"gemini\""));
        assert!(body2.contains(
            "\"detail\":\"user_session_id=true settings=false mcp_config=false pinned=false\""
        ));
    }

    /// The launch-failure POST bodies (plan
    /// `2026-11-10-migration-holds-for-missing-claude-cli`, Phase 2): the bash
    /// shim's literal shape plus `"surface":"exe"`, with the two flags the
    /// runner's `launch-failed` decider reads, every value escaped.
    #[test]
    fn launch_failure_beacon_body_is_the_bash_shape_plus_surface() {
        assert_eq!(
            launch_failure_beacon_body(
                "term-1",
                "claude",
                EVENT_RESOLVE_FAILED,
                &resolve_failed_detail(10, false, true, true),
            ),
            r#"{"terminal_id":"term-1","tool":"claude","event":"resolve-failed","surface":"exe","detail":"waited=10 stub=false settings=true user_session_id=true"}"#
        );
        let denied = std::io::Error::from(std::io::ErrorKind::PermissionDenied);
        assert_eq!(
            launch_failure_beacon_body(
                "term-1",
                "claude",
                EVENT_EXEC_FAILED,
                &exec_failed_detail(127, &denied, false, true),
            ),
            r#"{"terminal_id":"term-1","tool":"claude","event":"exec-failed","surface":"exe","detail":"status=127 waited=0 error=PermissionDenied settings=false user_session_id=true"}"#
        );
        assert_eq!(
            launch_failure_beacon_body("t\"1", "claude", EVENT_RESOLVE_FAILED, "a\\b"),
            r#"{"terminal_id":"t\"1","tool":"claude","event":"resolve-failed","surface":"exe","detail":"a\\b"}"#
        );
    }

    /// `exec-failed` is reported only for a tool that could not be STARTED, so
    /// the spawn must surface as `Err` rather than as the surrogate 127 a child
    /// can also exit with. The surrogate is still what the stub returns.
    #[test]
    fn launch_failure_of_the_real_tool_is_a_spawn_error_not_an_exit_code() {
        let gone = Some(PathBuf::from("/definitely/not/a/dir/qzx/claude"));
        let spawned = run_real_child_env(&gone, "claude", &[], &[], &[]);
        assert!(
            spawned.is_err(),
            "a missing binary must not read as an exit: {spawned:?}"
        );
        assert_eq!(
            exec_real_child_env(&gone, "claude", &[], &[], &[]),
            Some(127)
        );
    }

    #[test]
    fn session_open_body_is_valid_json_shape() {
        let body = session_open_body("sid-1", "claude");
        assert!(body.starts_with('{') && body.ends_with('}'));
        assert!(body.contains("\"session_id\":\"sid-1\""));
        assert!(body.contains("\"source\":\"startup\""));
        assert!(body.contains("\"provider\":\"claude\""));
        assert!(body.contains("\"terminal_id\":"));
        // cwd is escaped (Windows backslashes must not produce bare `\`).
        assert!(body.contains("\"cwd\":\""));
        assert!(!body.contains('\n'));
    }

    /// `config_dir` rides the body ONLY when a non-empty account dir is present:
    /// a set dir is emitted (JSON-escaped) so restore binds the right account;
    /// an unset or empty `CLAUDE_CONFIG_DIR` (the default account) sends NO
    /// field — never a bogus `""`. Exercises the pure builder so the assertion
    /// is deterministic under test parallelism (no process-global env read).
    #[test]
    fn session_open_body_config_dir_present_only_when_set() {
        // A set config dir appears, backslash-escaped (Windows path).
        let with_cfg = session_open_body_fields(
            "term-1",
            "sid-1",
            "claude",
            "C:\\repo",
            Some("C:\\Users\\me\\.claude-qontinui"),
        );
        assert!(with_cfg.contains("\"config_dir\":\"C:\\\\Users\\\\me\\\\.claude-qontinui\""));
        // cwd is still escaped and the object is well-formed.
        assert!(with_cfg.starts_with('{') && with_cfg.ends_with('}'));
        assert!(with_cfg.contains("\"cwd\":\"C:\\\\repo\""));

        // Unset ⇒ NO config_dir field at all.
        let no_cfg = session_open_body_fields("term-1", "sid-1", "claude", "/home/x", None);
        assert!(!no_cfg.contains("config_dir"));

        // Empty / whitespace-only ⇒ ALSO omitted (default account, not `""`).
        let empty_cfg =
            session_open_body_fields("term-1", "sid-1", "claude", "/home/x", Some("   "));
        assert!(!empty_cfg.contains("config_dir"));
        let blank_cfg = session_open_body_fields("term-1", "sid-1", "claude", "/home/x", Some(""));
        assert!(!blank_cfg.contains("config_dir"));
    }

    /// END-TO-END regression for the 2026-07-03 P0: invoking the identity shim
    /// EXE as `claude.exe` with an argument containing an EMBEDDED NEWLINE must
    /// launch the real tool and pass every argument byte-exact (plus append the
    /// pinned `--session-id`). The `.cmd` shim died here with "The syntax of
    /// the command is incorrect."
    ///
    /// Ignored by default: it needs the built `qontinui-shim.exe`
    /// (`cargo build --bin qontinui-shim` first; override the location with
    /// `QONTINUI_SHIM_E2E_EXE`) and a working `rustc` to compile a tiny
    /// arg-recording fake provider.
    #[cfg(windows)]
    #[test]
    #[ignore = "needs a built qontinui-shim.exe + rustc; run explicitly"]
    fn e2e_identity_exe_passes_multiline_arg_byte_exact() {
        // Locate the built shim exe (target/debug/qontinui-shim.exe relative to
        // this test binary in target/debug/deps/).
        let shim_exe = env::var("QONTINUI_SHIM_E2E_EXE")
            .map(PathBuf::from)
            .ok()
            .filter(|p| p.is_file())
            .or_else(|| {
                let me = env::current_exe().ok()?;
                let debug = me.parent()?.parent()?;
                let p = debug.join("qontinui-shim.exe");
                p.is_file().then_some(p)
            })
            .expect("qontinui-shim.exe not found — build it or set QONTINUI_SHIM_E2E_EXE");

        let tmp = tempfile::tempdir().unwrap();
        let shim_dir = tmp.path().join("identity");
        let realbin = tmp.path().join("realbin");
        std::fs::create_dir_all(&shim_dir).unwrap();
        std::fs::create_dir_all(&realbin).unwrap();
        std::fs::copy(&shim_exe, shim_dir.join("claude.exe")).unwrap();

        // Compile a tiny NATIVE fake provider that records its argv (0x1F-
        // separated, so embedded newlines survive) to the file named by
        // QONTINUI_E2E_ARGS_OUT. It must be a real exe: the whole point is that
        // no cmd.exe re-quoting layer sits between the shim and the provider.
        let helper_src = tmp.path().join("fake_claude.rs");
        std::fs::write(
            &helper_src,
            r#"fn main() {
                let out = std::env::var("QONTINUI_E2E_ARGS_OUT").unwrap();
                let args: Vec<String> = std::env::args().skip(1).collect();
                std::fs::write(out, args.join("\x1f")).unwrap();
            }"#,
        )
        .unwrap();
        let rustc = Command::new("rustc")
            .args([
                helper_src.to_str().unwrap(),
                "-o",
                realbin.join("claude.exe").to_str().unwrap(),
            ])
            .output()
            .expect("rustc must be runnable for this e2e test");
        assert!(
            rustc.status.success(),
            "helper compile failed: {}",
            String::from_utf8_lossy(&rustc.stderr)
        );

        let args_out = tmp.path().join("argv.txt");
        let multiline = "You are running inside a qontinui-runner terminal.\nline two\nline three";
        let sep = ";";
        let path = format!(
            "{}{sep}{}{sep}{}",
            shim_dir.display(),
            realbin.display(),
            env::var("PATH").unwrap_or_default()
        );
        let status = Command::new(shim_dir.join("claude.exe"))
            .args(["--append-system-prompt", multiline, "hi"])
            .env("PATH", &path)
            .env("QONTINUI_E2E_ARGS_OUT", &args_out)
            .env("QONTINUI_PINNED_SESSION_ID", "e2e-pin-1")
            .env_remove("QONTINUI_INSTALL_INTERCEPT_GUARD")
            .env_remove("QONTINUI_INSTALL_INTERCEPT_PORT")
            .env_remove("QONTINUI_INSTALL_INTERCEPT_SHIM_DIR")
            .env_remove("QONTINUI_CLAUDE_HOOK_SETTINGS")
            .status()
            .expect("shim exe must spawn");
        assert!(status.success(), "shim must propagate the fake's exit 0");

        let recorded = std::fs::read_to_string(&args_out).expect("fake provider must have run");
        let got: Vec<&str> = recorded.split('\x1f').collect();
        assert_eq!(
            got,
            vec![
                "--append-system-prompt",
                multiline,
                "hi",
                "--session-id",
                "e2e-pin-1",
            ],
            "argv must arrive byte-exact (multi-line arg intact) + pinned id"
        );
    }
}
