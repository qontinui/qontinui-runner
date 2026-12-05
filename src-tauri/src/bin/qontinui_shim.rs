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
//!   ~2 s) is re-scanned for at most `QONTINUI_SHIM_RESOLVE_WAIT_SECS` (default
//!   10 s for claude/gemini, 3 s for install tools) before the fail-open
//!   fall-through, which then names the tool and the `PATH` searched on stderr.
//!   A resolved tool never waits; see [`resolve_real_waiting`].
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
use std::time::Duration;

use qontinui_runner_lib::intercept_core::classify::{self, Classification, ShimTool};
use qontinui_runner_lib::intercept_core::gate::{should_block, InterceptMode};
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
// `resources/intercept/identity_shim.cmd` semantics exactly, with the same
// fail-open invariants as the install straddle.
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
/// double-pin. Exact token match, case-insensitive, mirroring
/// `identity_shim.cmd`; plus the `--session-id=…`/`--resume=…` inline forms the
/// bash identity shim also honors. A merely-prefixed token
/// (`--session-id-ish`) does NOT match.
pub fn user_chose_session(args: &[String]) -> bool {
    args.iter().any(|a| {
        let t = a.to_ascii_lowercase();
        matches!(
            t.as_str(),
            "--session-id" | "--resume" | "-r" | "resume" | "--continue" | "-c"
        ) || t.starts_with("--session-id=")
            || t.starts_with("--resume=")
    })
}

/// Claude Code subcommands that manage the install/config and never open a
/// conversation, checked against the installed bundle (2.1.334, 2026-12-05):
/// every word is a registered command or alias. `project` is hidden but
/// registered (2.1.334 prints that `claude project purge` is now
/// `claude purge`; both are listed).
/// Deliberately absent: `resume` (not a subcommand at all;
/// [`user_chose_session`] still reads the bare word as a session choice,
/// which predates this list), and
/// `attach` / `respawn` / `ultrareview` / `gateway` / `remote-control` (`rc`),
/// which open or run a session or a long-lived process. `config` and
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
/// commands.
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

/// Exact flags that make an invocation non-session wherever they appear before
/// `--`. Mirrored in `identity_shim.bash` / `identity_shim.cmd`.
const NON_SESSION_FLAGS: &[&str] = &["--version", "-v", "--help", "-h"];

/// Is this a NON-SESSION invocation (`claude --version`, `claude mcp list`)?
/// Then the identity shim must be a pure passthrough, exactly like the
/// recursion guard: no `--settings`, no `--mcp-config`, no `--session-id`, no
/// session-open POST, no self-provision. Without this an info call had session
/// flags appended and was recorded as a session-open for the pinned id.
///
/// Narrow on purpose, so a real session is never mistaken for one: a token
/// EXACTLY `--version`/`-v`/`--help`/`-h` before any `--` (after which every
/// token is prompt text), OR a FIRST token in [`NON_SESSION_SUBCOMMANDS`].
/// EXACT CASE throughout, because Claude Code's own lookup is exact:
/// `claude Update the README` is a conversation. `-p`/`--print` is a session.
/// A prompt that merely contains `-h` is one argv entry and does not match.
/// Not handled: an option whose VALUE is exactly `-v`/`-h`
/// (`--system-prompt -v`) reads as the flag. Claude Code takes `-v` there as
/// the option's value and starts a session, so such a session goes UNPINNED
/// (no `--session-id`, no session-open record). Rare enough to accept. The
/// `.cmd` mirror reads the arguments through FOR, which splits on `=`, `,`
/// and `;` (`--model=-v`, `fix,-h`, `-p;-h`, `mcp=x`), drops a `*`/`?` token
/// that matches no file (`"why?" mcp`), and loses `!` to delayed expansion
/// (`"update!"`); each such session goes unpinned there only.
///
/// SOURCE OF TRUTH for the mirrored checks in `identity_shim.bash` and
/// `identity_shim.cmd`.
pub fn non_session_invocation(args: &[String]) -> bool {
    let flag = args
        .iter()
        .take_while(|a| a.as_str() != "--")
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
/// inherited file, or Gemini (no such flag), never keeps it.
///
/// A launch whose argv also carries a REPLACEMENT prompt (`--system-prompt` /
/// `--system-prompt-file`, either spelling, ahead of `--`) never keeps it
/// either: whether Claude Code still applies the append file beside a
/// replacement is not behaviourally verified, so the conservative rule every
/// path shares (`session::spawn_prompt::argv_carries_replacement_prompt` in the
/// runner) withholds the marker and the hook serves the full body.
pub fn keeps_policy_delivered_sha(
    tool: IdentityTool,
    args: &[String],
    delivered_file: Option<&str>,
) -> bool {
    const FLAG: &str = "--append-system-prompt-file";
    let Some(file) = delivered_file.filter(|f| !f.is_empty()) else {
        return false;
    };
    let replacement = args
        .iter()
        .take_while(|a| a.as_str() != "--")
        .map(|a| a.split_once('=').map_or(a.as_str(), |(name, _)| name))
        .any(|name| name == "--system-prompt" || name == "--system-prompt-file");
    tool == IdentityTool::Claude
        && !replacement
        && args.iter().enumerate().any(|(i, a)| {
            (a == FLAG && args.get(i + 1).is_some_and(|v| v == file))
                || a.strip_prefix(FLAG)
                    .and_then(|rest| rest.strip_prefix('='))
                    .is_some_and(|v| v == file)
        })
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
/// `--`-flag must terminate it. Pure, so passthrough purity (incl. multi-line
/// args) is unit-testable.
pub fn identity_argv(
    original: &[String],
    settings_args: &[String],
    mcp_config_args: &[String],
    pinned: Option<&str>,
    user_chose: bool,
) -> Vec<String> {
    let mut out: Vec<String> = original.to_vec();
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
    out
}

/// The identity straddle, fail-open at every step. Returns the exit code to
/// propagate. Mirrors `identity_shim.cmd`:
/// resolve real → guard passthrough → settings/user-chose scan → best-effort
/// confirmation POST → exec real with the composed argv.
fn run_identity(tool: IdentityTool, args: &[String]) -> Option<i32> {
    let own_dirs = own_shim_dirs();
    let real = resolve_real_waiting(tool.program(), &own_dirs, IDENTITY_RESOLVE_WAIT);

    // Recursion guard: a nested invocation never re-pins — pure passthrough.
    if env::var(GUARD_ENV).ok().as_deref() == Some("1") {
        return exec_real(&real, tool.program(), args);
    }

    // Non-session invocation (`claude --version`, `claude mcp list`): the same
    // pure passthrough. Claude only — the subcommand list is Claude Code's.
    // It also drops the inherited policy-delivered marker: an info call runs no
    // SessionStart hook, and a session misread as one (an option whose value
    // is `-v`) then gets the full body from the hook — the safe direction.
    if tool == IdentityTool::Claude && non_session_invocation(args) {
        return exec_real_child_env(
            &real,
            tool.program(),
            args,
            &[POLICY_DELIVERED_SHA_ENV, POLICY_DELIVERED_FILE_ENV],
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

    // Fire-and-forget DIAGNOSTIC beacon on every invocation that reaches here
    // (not a nested one, and not a non-session info call, which returned above)
    // — INCLUDING the don't-double-pin passthrough that sends no session-open —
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

    let final_args = identity_argv(args, &settings, &mcp_config, pinned.as_deref(), user_chose);
    let delivered_file = std::env::var(POLICY_DELIVERED_FILE_ENV).ok();
    let env_remove: &[&str] = if keeps_policy_delivered_sha(tool, args, delivered_file.as_deref()) {
        &[]
    } else {
        &[POLICY_DELIVERED_SHA_ENV, POLICY_DELIVERED_FILE_ENV]
    };
    let code = exec_real_child_env(&real, tool.program(), &final_args, env_remove);
    // Explicit, not incidental: the minted config holds a live device credential
    // and is deleted HERE — after the child that read it has exited. Dropping it
    // any earlier would delete the file before `claude` reads it at launch.
    drop(minted_config);
    code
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
                    "qontinui-shim: {name} not found on PATH (excluding the shim dirs); waiting up \
                     to {}s for it to reappear (a package-manager reinstall briefly removes it, or \
                     leaves the npm placeholder stub in its place)",
                    wait.as_secs()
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
             to PATH dispatch. PATH searched (excluding {excluded}, and every \
             qontinui-identity-*/qontinui-shim-* dir): {searched}",
            wait.as_secs(),
            stub.display()
        ),
        None => format!(
            "qontinui-shim: the real {name} was not found on PATH after waiting {}s; falling back \
             to PATH dispatch. PATH searched (excluding {excluded}, and every \
             qontinui-identity-*/qontinui-shim-* dir): {searched}",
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

/// Name prefixes of the runner's shim dirs (`qontinui-identity-*` per runner
/// build, shared by its terminals; `qontinui-shim-*` per terminal). They mirror
/// `IDENTITY_DIR_PREFIX` and `SHIM_DIR_PREFIX` in the runner's
/// `shim_materializer`, which is in the runner bin rather than the lib, so the
/// test `runner_shim_dir_prefixes_match_the_materializer` pins the copy.
const RUNNER_SHIM_DIR_PREFIXES: &[&str] = &["qontinui-identity-", "qontinui-shim-"];

/// Whether `dir` is a runner shim dir by NAME, such as another PTY's dir that
/// [`own_shim_dirs`] does not list. No real tool lives in one, and two of them
/// resolving each other would spawn without bound. Mirrors `is_shim_dir` in
/// the bash shims and the `.cmd` scan; case-insensitive, as the `.cmd` is.
fn is_runner_shim_dir(dir: &Path) -> bool {
    let s = dir.to_string_lossy();
    Path::new(s.trim_end_matches(['/', '\\']))
        .file_name()
        .map(|n| n.to_string_lossy().to_ascii_lowercase())
        .is_some_and(|n| RUNNER_SHIM_DIR_PREFIXES.iter().any(|p| n.starts_with(p)))
}

/// First candidate of kind `want` on `path_var`, skipping `own_dirs` and every
/// runner shim dir by name ([`is_runner_shim_dir`]).
fn scan_path_in(name: &str, own_dirs: &[PathBuf], path_var: &OsStr, want: Want) -> Option<PathBuf> {
    let own: Vec<PathBuf> = own_dirs.iter().map(|d| normalize_dir(d)).collect();
    for dir in env::split_paths(path_var) {
        if dir.as_os_str().is_empty() {
            continue;
        }
        if own.contains(&normalize_dir(&dir)) || is_runner_shim_dir(&dir) {
            continue; // skip our own dir(s) and every runner shim dir — never recurse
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

/// The message npm's placeholder `bin/claude.exe` prints, matched in its first
/// [`PLACEHOLDER_PROBE_BYTES`].
const NPM_PLACEHOLDER_MARKER: &[u8] = b"native binary not installed";
const PLACEHOLDER_PROBE_BYTES: u64 = 256;

/// Is `path` npm's PLACEHOLDER stub rather than the real tool?
///
/// `@anthropic-ai/claude-code` ships `bin/claude.exe` as a ~500-byte shell
/// script that only prints "claude native binary not installed" and exits 1;
/// its postinstall then links the native binary over it. So a reinstall has a
/// second window, after npm re-links `bin/claude` but before postinstall runs,
/// in which the tool is PRESENT but is the stub — and execing it there failed a
/// peer pane's launch on 2026-10-21. Treating the stub as a miss lets the
/// bounded wait in [`resolve_real_waiting`] cover both windows. A native binary
/// starts with its ELF/PE/Mach-O magic, so the marker never matches one; an
/// unreadable file is NOT a placeholder (fail-open to the old behaviour).
/// Scope: npm on Linux/macOS, where `bin/claude` links straight to the
/// placeholder. On Windows npm's cmd-shim wrapper (`claude.cmd`) is what PATH
/// resolves, so the stub behind it is not seen and that window stays open.
fn is_npm_placeholder(path: &Path) -> bool {
    let Ok(file) = std::fs::File::open(path) else {
        return false;
    };
    let mut head = Vec::with_capacity(PLACEHOLDER_PROBE_BYTES as usize);
    if file
        .take(PLACEHOLDER_PROBE_BYTES)
        .read_to_end(&mut head)
        .is_err()
    {
        return false;
    }
    head.windows(NPM_PLACEHOLDER_MARKER.len())
        .any(|w| w == NPM_PLACEHOLDER_MARKER)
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
    exec_real_child_env(real, name, args, &[])
}

/// [`exec_real_child`] with `env_remove` variables stripped from the child's
/// inherited environment (the identity straddle's policy-marker rule, see
/// [`keeps_policy_delivered_sha`]).
fn exec_real_child_env(
    real: &Option<PathBuf>,
    name: &str,
    args: &[String],
    env_remove: &[&str],
) -> Option<i32> {
    let mut cmd = match real {
        Some(p) => Command::new(p),
        // No resolved real tool: dispatch by name and let the OS PATH find it.
        // Our own dir is still ahead on PATH, so this can re-enter THIS stub;
        // the guard makes that a passthrough, and the zero resolve wait set
        // below keeps the re-entry from paying the wait again at every level.
        // Already a nested invocation (the guard is set) and still nothing
        // outside our dirs: dispatching by name could only find a shim of ours
        // again — a chain of re-entries. Command-not-found, loudly, instead.
        None if env::var(GUARD_ENV).ok().as_deref() == Some("1") => return Some(127),
        None => {
            let mut c = Command::new(name);
            c.env(RESOLVE_WAIT_ENV, "0");
            c
        }
    };
    for var in env_remove {
        cmd.env_remove(var);
    }
    cmd.args(args)
        .env(GUARD_ENV, "1")
        .stdin(Stdio::inherit())
        .stdout(Stdio::inherit())
        .stderr(Stdio::inherit());
    match cmd.status() {
        Ok(st) => st.code(),
        Err(_) => Some(127), // command-not-found surrogate; never panic
    }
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

    /// Two runner shim dirs on PATH that `own_dirs` does not name (another
    /// PTY's dir, a stale SHIM_DIR_ENV): each is skipped by name, in any
    /// spelling, or the two stubs spawn each other without bound.
    #[test]
    fn resolve_real_skips_every_runner_shim_dir_by_name() {
        let tmp = tempfile::tempdir().unwrap();
        let exe = if cfg!(windows) {
            "claude.exe"
        } else {
            "claude"
        };
        let mk = |name: &str| {
            let d = tmp.path().join(name);
            std::fs::create_dir_all(&d).unwrap();
            std::fs::write(d.join(exe), b"\x7fELF stub").unwrap();
            d
        };
        let (a, b, realbin) = (
            mk("qontinui-identity-a"),
            mk("QONTINUI-SHIM-b"),
            mk("realbin"),
        );
        let sep = if cfg!(windows) { ";" } else { ":" };
        let b = b.display().to_string();
        for second in [b.clone(), format!("{b}/"), format!("{b}\\\\")] {
            let path = format!("{}{sep}{second}{sep}{}", a.display(), realbin.display());
            let got = resolve_real_in("claude", &[], OsStr::new(&path))
                .unwrap_or_else(|| panic!("{second}: no real claude"));
            assert_eq!(
                normalize_dir(got.parent().unwrap()),
                normalize_dir(&realbin),
                "{second}"
            );
        }
        assert!(!is_runner_shim_dir(Path::new("/opt/qontinui-runner/bin")));
    }

    #[test]
    fn runner_shim_dir_prefixes_match_the_materializer() {
        const SRC: &str =
            include_str!("../install_effects_producer/intercept/shim_materializer.rs");
        for (konst, prefix) in [
            ("IDENTITY_DIR_PREFIX", RUNNER_SHIM_DIR_PREFIXES[0]),
            ("SHIM_DIR_PREFIX", RUNNER_SHIM_DIR_PREFIXES[1]),
        ] {
            let decl = format!("pub const {konst}: &str = \"{prefix}\";");
            assert!(
                SRC.contains(&decl),
                "shim_materializer no longer declares {decl}"
            );
        }
        // The scripts' own name skips carry the same prefixes (round-7 A9):
        // the `.cmd` as a substring compare whose length must be the
        // prefix's, the `.bash` as a case pattern.
        const CMDS: [(&str, &str); 2] = [
            (
                "identity_shim.cmd",
                include_str!("../../resources/intercept/identity_shim.cmd"),
            ),
            (
                "shim.cmd",
                include_str!("../../resources/intercept/shim.cmd"),
            ),
        ];
        for (name, text) in CMDS {
            for prefix in RUNNER_SHIM_DIR_PREFIXES {
                let skip = format!(
                    "if defined DBASE if /I \"!DBASE:~0,{}!\"==\"{prefix}\" set \"DSKIP=1\"",
                    prefix.len()
                );
                assert!(text.contains(&skip), "{name} lacks `{skip}`");
            }
        }
        const BASHES: [(&str, &str); 2] = [
            (
                "identity_shim.bash",
                include_str!("../../resources/intercept/identity_shim.bash"),
            ),
            (
                "shim.bash",
                include_str!("../../resources/intercept/shim.bash"),
            ),
        ];
        let pattern = RUNNER_SHIM_DIR_PREFIXES
            .iter()
            .map(|p| format!("{p}*"))
            .collect::<Vec<_>>()
            .join("|");
        for (name, text) in BASHES {
            let arm = format!("case \"$base\" in {pattern})");
            assert!(text.contains(&arm), "{name} lacks `{arm}`");
        }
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
            "resume",
            "RESUME",
            "--continue",
            "-c",
            "-C",
        ] {
            assert!(
                user_chose_session(&strs(&["-p", "hi", tok])),
                "{tok} must mark user-chose"
            );
        }
        // Inline `=` forms (bash-shim parity).
        assert!(user_chose_session(&strs(&["--session-id=abc"])));
        assert!(user_chose_session(&strs(&["--resume=abc"])));
        // Negative: token-exact — prefixes/lookalikes must NOT match.
        assert!(!user_chose_session(&strs(&["--session-id-ish"])));
        assert!(!user_chose_session(&strs(&["--session-identifier"])));
        assert!(!user_chose_session(&strs(&["--continued"])));
        assert!(!user_chose_session(&strs(&["-cc"])));
        assert!(!user_chose_session(&strs(&["--print", "resume the work"])));
        assert!(!user_chose_session(&strs(&[])));
        // A VALUE that merely contains a token string is a separate argv entry
        // in native-args land and DOES match only if it IS the token.
        assert!(!user_chose_session(&strs(&[
            "--append-system-prompt",
            "use --resume-like flows"
        ])));
    }

    #[test]
    fn non_session_invocation_version_help_and_management_subcommands() {
        // Version/help flags, any position before `--`.
        for tok in NON_SESSION_FLAGS {
            assert!(non_session_invocation(&strs(&[tok])), "{tok}");
            assert!(
                non_session_invocation(&strs(&["--model", "opus", tok])),
                "{tok} after other flags"
            );
        }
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
        // Removed/not-a-subcommand words are prompts, and `resume` is
        // user-chose, not non-session.
        assert!(!non_session_invocation(&strs(&["config"])));
        assert!(!non_session_invocation(&strs(&["resume"])));
        assert!(!non_session_invocation(&strs(&["attach", "abc"])));
        // Lookalikes are not exact tokens.
        assert!(!non_session_invocation(&strs(&["--versions"])));
        assert!(!non_session_invocation(&strs(&["-vv"])));
        // EXACT case, as Claude Code's own lookup: these are prompts.
        assert!(!non_session_invocation(&strs(&["Update", "the", "README"])));
        assert!(!non_session_invocation(&strs(&["MCP", "list"])));
        assert!(!non_session_invocation(&strs(&["--VERSION"])));
        // After `--` everything is prompt text.
        assert!(!non_session_invocation(&strs(&["--", "--help"])));
        assert!(!non_session_invocation(&strs(&["-p", "--", "-v"])));
    }

    /// The bash and cmd shims carry their own copies of both lists; this pins
    /// them to the Rust source of truth so a word added here cannot be missed
    /// there.
    #[test]
    fn non_session_lists_match_the_bash_and_cmd_mirrors() {
        use std::collections::BTreeSet;
        const BASH: &str = include_str!("../../resources/intercept/identity_shim.bash");
        const CMD: &str = include_str!("../../resources/intercept/identity_shim.cmd");
        let subs: BTreeSet<&str> = NON_SESSION_SUBCOMMANDS.iter().copied().collect();
        let flags: BTreeSet<&str> = NON_SESSION_FLAGS.iter().copied().collect();

        let bash_subs: BTreeSet<&str> = BASH
            .lines()
            .map(str::trim)
            .find(|l| l.starts_with("mcp|"))
            .and_then(|l| l.strip_suffix(')'))
            .expect("bash subcommand case arm")
            .split('|')
            .collect();
        let bash_flags: BTreeSet<&str> = BASH
            .lines()
            .find_map(|l| l.trim().strip_suffix(") non_session=1; break ;;"))
            .expect("bash flag case arm")
            .split('|')
            .collect();
        // The subcommand compare runs AFTER the scan, on the first token the
        // scan kept (the scan body must hold no parentheses — below).
        let cmd_sub_line = CMD
            .lines()
            .find(|l| {
                l.starts_with("for %%S in (")
                    && l.contains("if \"!NS_FIRST_TOK!\"==\"%%S\" set \"NON_SESSION=1\"")
            })
            .expect("cmd subcommand for-list");
        let cmd_subs: BTreeSet<&str> = cmd_sub_line
            .strip_prefix("for %%S in (")
            .and_then(|r| r.split_once(')'))
            .expect("cmd subcommand for-list")
            .0
            .split_whitespace()
            .collect();
        // Every flag line carries the `--` guard: one without it would match
        // a prompt's `-h` after `--`.
        let flag_guard = "if \"!NS_DD!\"==\"0\" if \"!NS_TOK!\"==\"";
        let cmd_flags: BTreeSet<&str> = CMD
            .lines()
            .filter_map(|l| {
                l.trim()
                    .strip_prefix(flag_guard)?
                    .strip_suffix("\" set \"NON_SESSION=1\"")
            })
            .collect();
        let any_flag_lines = CMD
            .lines()
            .filter(|l| l.contains("\"!NS_TOK!\"==\"-") && l.contains("NON_SESSION=1"))
            .count();
        assert_eq!(
            any_flag_lines,
            cmd_flags.len(),
            "every cmd flag line is behind the NS_DD guard"
        );
        // Exact case on cmd (no `/I` on the subcommand compare) and the stop
        // at `--` ahead of the flag arm on bash, as in the Rust predicate.
        assert!(
            !cmd_sub_line.contains("/I"),
            "cmd subcommand compare must be exact case"
        );
        // First token only: kept on the first pass, and never again.
        assert!(
            CMD.contains("if \"!NS_FIRST!\"==\"1\" set \"NS_FIRST_TOK=!NS_TOK!\"")
                && CMD.contains("  set \"NS_FIRST=0\""),
            "cmd keeps the FIRST token only"
        );
        // Round-7 A1: a `)` in the scan body closes an IN set an odd-quote
        // argument list left open, and the scan silently never runs.
        let body: Vec<&str> = CMD
            .lines()
            .skip_while(|l| *l != "for %%A in (%*) do (")
            .skip(1)
            .take_while(|l| *l != ")")
            .collect();
        assert!(!body.is_empty(), "cmd scan loop found");
        for l in &body {
            assert!(
                !l.contains('(') && !l.contains(')'),
                "cmd scan body must hold no parentheses: {l}"
            );
        }
        let bash_lines: Vec<&str> = BASH.lines().map(str::trim).collect();
        let flag_arm = bash_lines
            .iter()
            .position(|l| l.ends_with(") non_session=1; break ;;"))
            .expect("bash flag case arm");
        assert_eq!(
            bash_lines[flag_arm - 1],
            "--) break ;;",
            "bash scan must stop at --"
        );
        assert!(
            CMD.contains("if \"!NS_TOK!\"==\"--\" set \"NS_DD=1\""),
            "cmd scan must stop at --"
        );

        assert_eq!(bash_subs, subs, "identity_shim.bash subcommands");
        assert_eq!(cmd_subs, subs, "identity_shim.cmd subcommands");
        assert_eq!(bash_flags, flags, "identity_shim.bash flags");
        assert_eq!(cmd_flags, flags, "identity_shim.cmd flags");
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
        let got = identity_argv(&orig, &settings, &mcp, Some("pin-123"), false);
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

        // User chose ⇒ no pin appended, settings + mcp-config still delivered.
        assert_eq!(
            identity_argv(&orig, &settings, &mcp, Some("pin-123"), true),
            [orig.clone(), settings.clone(), mcp.clone()].concat()
        );
        // No pinned id ⇒ no pin appended (settings + mcp-config still delivered).
        assert_eq!(
            identity_argv(&orig, &settings, &mcp, None, false),
            [orig.clone(), settings.clone(), mcp.clone()].concat()
        );
        assert_eq!(
            identity_argv(&orig, &settings, &mcp, Some(""), false),
            [orig.clone(), settings.clone(), mcp.clone()].concat()
        );
        // No settings, no mcp-config ⇒ original + pin only.
        assert_eq!(
            identity_argv(&orig, &[], &[], Some("p"), false),
            [orig.clone(), strs(&["--session-id", "p"])].concat()
        );
        // mcp-config without settings ⇒ original + mcp-config + pin.
        assert_eq!(
            identity_argv(&orig, &[], &mcp, Some("p"), false),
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
