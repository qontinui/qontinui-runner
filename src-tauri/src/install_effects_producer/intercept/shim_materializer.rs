//! Shim-bin **materializer** — writes the per-terminal PATH-shim scripts into a
//! temp bin dir at terminal spawn, and computes the env-seam mutations the
//! terminal session applies just before the PTY child spawns.
//!
//! Per the Windows shadowing policy (plan §6): the npm-family tools (`npm`,
//! `npx`, `pnpm`, `yarn`) ship as `.cmd` on Windows, so the materializer writes
//! BOTH a `<name>.cmd` (shadows the real `.cmd` under PowerShell/cmd `PATHEXT`
//! order) AND an extensionless `<name>` script (Git Bash resolves the
//! extensionless file first). The `.exe`-shipped tools (`cargo`, `pip`, `pip3`)
//! cannot be shadowed by a `.cmd` (`.EXE` precedes `.CMD` in PATHEXT), so for
//! those three the materializer ALSO copies the compiled `qontinui-shim` stub
//! binary into the shim dir as `<name>.exe` (Phase 4 — [`copy_exe_stub`]), which
//! DOES win under PowerShell/cmd; if the stub is absent (dev builds) it falls
//! back to scripts-only with a debug log (fail-open), and under Git Bash the
//! extensionless shim still intercepts them. On Unix a single
//! extensionless shell script per tool suffices. The script payloads are
//! `include_str!`'d (precedent: `terminal/session.rs` shell-integration scripts)
//! and have their `@@…@@` placeholders substituted from the [`super::classify`]
//! verb tables — keeping the scripts and the Rust classifier on one source of
//! truth (seven tools: `npm`, `pnpm`, `yarn`, `npx`, `cargo`, `pip`, `pip3`).
//!
//! Master flag: nothing here runs unless `QONTINUI_INSTALL_INTERCEPT_ENABLED`
//! is set (the seam checks [`intercept_enabled`] first). When off, no shim dir
//! is created and the terminal env is byte-identical to today.

use std::path::{Path, PathBuf};

use qontinui_runner_lib::native_executable::{self, ExecutableFormat, NotExecutable};

use crate::capability_manifest::{CapabilityObservation, Rung};

use super::classify::{self, ShimTool};
use super::gate::InterceptMode;

/// Bash shim template (extensionless `npm` on Windows-Git-Bash + Unix).
const SHIM_BASH: &str = include_str!("../../../resources/intercept/shim.bash");
/// `.cmd` shim template (Windows cmd/PowerShell shadow).
#[cfg(target_os = "windows")]
const SHIM_CMD: &str = include_str!("../../../resources/intercept/shim.cmd");

/// Always-on session-restore IDENTITY shim template (bash / Git-Bash / Unix)
/// for a CLI whose profile PINS its session id: appends
/// `<pin flag> $QONTINUI_PINNED_SESSION_ID`.
const IDENTITY_SHIM_BASH: &str = include_str!("../../../resources/intercept/identity_shim.bash");
/// Always-on identity shim template (`.cmd` Windows cmd/PowerShell shadow).
#[cfg(target_os = "windows")]
const IDENTITY_SHIM_CMD: &str = include_str!("../../../resources/intercept/identity_shim.cmd");
/// Always-on identity shim template (bash) for a CLI whose profile READS ITS
/// ID BACK (Codex): it never touches argv and only signals the runner to start
/// the read-back capture (`/control/session-open` with no session id).
const READ_BACK_SHIM_BASH: &str =
    include_str!("../../../resources/intercept/codex_identity_shim.bash");
/// The read-back identity shim template (`.cmd`).
#[cfg(target_os = "windows")]
const READ_BACK_SHIM_CMD: &str =
    include_str!("../../../resources/intercept/codex_identity_shim.cmd");

/// The always-on identity tool family (plan §3b). These shims are ALWAYS
/// materialized for every terminal regardless of the install-intercept master
/// flag, so the out-of-box session-restore guarantee never rides a default-dark
/// flag. Each is a CLI profile's program (`qontinui_runner_lib::cli_profile`),
/// and the profile's identity picks its template ([`identity_bash_template`]):
/// `claude` pins, `codex` reads back. `gemini` was sunset.
pub const IDENTITY_TOOLS: &[&str] = &["claude", "codex"];

/// Whether `tool`'s CLI profile reads its session id back rather than taking a
/// pinned one. A tool with no profile is treated as pinning — the template it
/// has always had.
fn reads_id_back(tool: &str) -> bool {
    qontinui_runner_lib::cli_profile::profile_for_program(tool).is_some_and(|p| {
        matches!(
            p.identity,
            qontinui_types::cli_session::IdentitySource::ReadBack { .. }
        )
    })
}

/// The bash template for `tool`'s identity shim: the read-back signal-only
/// wrapper for a read-back profile, else the pinning wrapper.
fn identity_bash_template(tool: &str) -> &'static str {
    if reads_id_back(tool) {
        READ_BACK_SHIM_BASH
    } else {
        IDENTITY_SHIM_BASH
    }
}

/// The `.cmd` template for `tool`'s identity shim; see [`identity_bash_template`].
#[cfg(target_os = "windows")]
fn identity_cmd_template(tool: &str) -> &'static str {
    if reads_id_back(tool) {
        READ_BACK_SHIM_CMD
    } else {
        IDENTITY_SHIM_CMD
    }
}

/// The one predicate every PATH walker (the bash/`.cmd` templates, the native
/// stub, the PTY PATH composer, the process census) uses to skip ANY qontinui
/// shim dir, not only its own. Defined in the lib crate beside the prefixes so
/// the native stub binary shares it.
pub use qontinui_runner_lib::intercept_core::shim_dir::is_qontinui_shim_dir;

/// Filename prefix for the CONTENT-ADDRESSED identity shim dir
/// (`qontinui-identity-<build-tag>`, see [`identity_build_tag`]). Distinct from
/// [`SHIM_DIR_PREFIX`] so the always-on identity family has its own lifecycle
/// (it is materialized even when install interception is off).
///
/// Historically this was `qontinui-identity-<terminal_id>` — one dir, 4 script
/// writes, 2 `qontinui-shim.exe` copies and a `qontinui-pr.exe` hardlink PER
/// TERMINAL SPAWN, with no cache of any kind. The bytes are not
/// terminal-specific ([`render_identity`] substitutes only `@@TOOL@@` and
/// `@@SHIM_DIR@@`; the terminal id rides env vars), so the dir is now shared
/// across every terminal of one runner build. The prefix is unchanged so
/// [`sweep_stale`] still reaps the legacy per-terminal dirs.
pub use qontinui_runner_lib::intercept_core::shim_dir::IDENTITY_DIR_PREFIX;

/// Completion marker written LAST inside a materialized identity dir. Its
/// presence means "this dir is complete and matches its build tag"; its absence
/// means a materialize was interrupted and must be redone. Also carries the
/// dir's liveness timestamp (see [`refresh_identity_liveness`]), and marks the
/// dir as a qontinui shim dir whatever its name ([`is_qontinui_shim_dir`]).
use qontinui_runner_lib::intercept_core::shim_dir::IDENTITY_MARKER;

/// How stale the identity dir's liveness marker may get before an in-use dir
/// re-touches it. Far below [`STALE_SHIM_MAX_AGE`], so a dir in continuous use
/// is never swept, while a burst of spawns costs ZERO writes.
const IDENTITY_TOUCH_INTERVAL: std::time::Duration = std::time::Duration::from_secs(60 * 60);

/// Minimum spacing between orphan sweeps driven off the always-on identity
/// path. The sweep is a `read_dir` of the system temp dir — cheap, but not
/// something a 40-terminal restore should do 40 times.
const SWEEP_MIN_INTERVAL: std::time::Duration = std::time::Duration::from_secs(10 * 60);

/// When the always-on identity path last swept orphans.
static LAST_SWEEP: std::sync::Mutex<Option<std::time::Instant>> = std::sync::Mutex::new(None);

/// Serializes the (rare) materialization of the shared identity dir so a burst
/// of concurrent spawns writes it once rather than N times over each other.
static IDENTITY_MATERIALIZE_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// Env var carrying the per-PTY terminal id the identity shim echoes back when
/// it confirms a session (plan §3b). Always injected at spawn.
pub const TERMINAL_ID_ENV: &str = "QONTINUI_TERMINAL_ID";
/// Env var carrying the runner-pre-generated session UUID the identity shim
/// pins via `--session-id` (plan §3b "Determinism mechanism"). Always injected.
pub const PINNED_SESSION_ID_ENV: &str = "QONTINUI_PINNED_SESSION_ID";

/// The shim tools materialized per terminal. Phase 2 ships all seven
/// (`npm`, `pnpm`, `yarn`, `npx`, `cargo`, `pip`, `pip3`) — the single source of
/// truth is [`classify::SHIM_TOOLS`].
pub const SHIM_TOOLS: &[ShimTool] = classify::SHIM_TOOLS;

/// The master enable flag. Default OFF — interception ships dark. When unset,
/// the seam injects nothing and the shim dir is never created.
pub const ENABLE_FLAG: &str = "QONTINUI_INSTALL_INTERCEPT_ENABLED";
/// Env var carrying the bound runner API port the shim loops back to.
pub const PORT_ENV: &str = "QONTINUI_INSTALL_INTERCEPT_PORT";
/// Env var carrying the interception mode (`observe` in Phase 1/2, `gate` in
/// Phase 3).
pub const MODE_ENV: &str = "QONTINUI_INSTALL_INTERCEPT_MODE";

/// Filename prefix for a per-terminal shim dir (`qontinui-shim-<terminal_id>`).
pub use qontinui_runner_lib::intercept_core::shim_dir::SHIM_DIR_PREFIX;

/// Age beyond which an orphaned per-terminal shim dir is swept at materialize
/// time (plan §4 Phase 4 cleanup): 24h. A live terminal re-materializes per
/// spawn, so a dir older than this is from a session that never cleaned up.
pub const STALE_SHIM_MAX_AGE: std::time::Duration = std::time::Duration::from_secs(24 * 60 * 60);

/// Cap on how many stale dirs a single sweep removes — keeps the best-effort GC
/// O(cap) so a pathological temp dir never stalls a terminal spawn.
const STALE_SWEEP_CAP: usize = 256;

/// Is interception enabled? Reads the master flag from the runner's OWN env
/// (the seam decision fn). Truthy = `1`/`true`/`yes` (case-insensitive).
pub fn intercept_enabled() -> bool {
    enabled_from(std::env::var(ENABLE_FLAG).ok().as_deref())
}

/// Pure form of [`intercept_enabled`] for tests.
pub fn enabled_from(val: Option<&str>) -> bool {
    matches!(
        val.map(|v| v.trim().to_ascii_lowercase()).as_deref(),
        Some("1") | Some("true") | Some("yes") | Some("on")
    )
}

/// Resolve the interception MODE the terminals get from the runner's OWN env
/// (`QONTINUI_INSTALL_INTERCEPT_MODE`, plan §3 step 3). The runner process env
/// decides what every spawned terminal receives: default `observe` (Phase 1/2
/// posture — never blocks); `gate` enables Phase-3 gating. ANY other value
/// (typo, empty, absent) normalizes to `observe` — fail-open: a garbled mode
/// must never start blocking installs. The parse is [`InterceptMode::parse`].
pub fn resolve_mode() -> InterceptMode {
    mode_from(std::env::var(MODE_ENV).ok().as_deref())
}

/// Pure form of [`resolve_mode`] for tests. `None`/garbled ⇒ `Observe`.
pub fn mode_from(val: Option<&str>) -> InterceptMode {
    InterceptMode::parse(val.unwrap_or(""))
}

/// The mutations the terminal env-seam must apply to the PTY child command when
/// interception is on. Returned by [`prepare_for_terminal`] so the seam stays a
/// thin "apply these" step (and is unit-testable without a real PTY).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SeamEnv {
    /// Absolute path of the per-terminal shim bin dir to PREPEND to `PATH`.
    pub shim_dir: PathBuf,
    /// The bound runner API port (`QONTINUI_INSTALL_INTERCEPT_PORT`).
    pub port: u16,
    /// The interception mode token the seam injects as
    /// `QONTINUI_INSTALL_INTERCEPT_MODE` — `observe` (Phase 1/2, never blocks)
    /// or `gate` (Phase 3). Resolved from the runner's OWN env via
    /// [`resolve_mode`] (plan §3 step 3); a garbled runner-env value fails open
    /// to `observe`.
    pub mode: String,
}

/// Render a shim script payload for `tool` by substituting the `@@…@@`
/// placeholders. `body` is one of the `include_str!`'d templates. Pure.
///
/// Substitution keys (single source = [`classify`]):
/// - `@@TOOL@@`          — the shadowed program name (`npm`, `npx`, `pip3`, …).
/// - `@@PM_WIRE_NAME@@`  — the wire `package_manager` string the pre-call sends
///   (`npx`→`npm`, `pip3`→`pip`), since the producer only `parse_token`s the
///   coord enum tokens.
/// - `@@SHIM_DIR@@`      — this shim's own bin dir (skipped in the real-tool scan).
/// - `@@INSTALL_VERBS@@` — the verb-table for the verb-table PMs; for the
///   special-cased tools (npx/pip) the template branches on `@@TOOL@@` instead.
/// - `@@LOCKSYNC_VERBS@@`— verbs that are lockfile-sync by name (`npm ci`,
///   `cargo update`) — never gated even with args (A6).
fn render(body: &str, tool: ShimTool, shim_dir: &Path) -> String {
    let verbs = classify::install_verbs(tool.wire_pm()).join(" ");
    let locksync = classify::lockfile_sync_verbs(tool.wire_pm()).join(" ");
    // `@@NEVER_GATE@@` is the tool-level Phase-3 carve-out (npx, plan §3 step 6):
    // a never-gate tool is never blocked even on an escalate. It rides into the
    // shim's LOCAL gate decision so the script checks its own tool property, not
    // only the server verdict.
    let never_gate = if tool.never_gate() { "1" } else { "0" };
    body.replace("@@TOOL@@", tool.program())
        .replace("@@PM_WIRE_NAME@@", tool.wire_pm().as_str())
        .replace("@@SHIM_DIR@@", &shim_dir.to_string_lossy())
        .replace("@@INSTALL_VERBS@@", &verbs)
        .replace("@@LOCKSYNC_VERBS@@", &locksync)
        .replace("@@NEVER_GATE@@", never_gate)
}

/// Test-only: render a shim template for `tool`/`shim_dir` (exposes the private
/// [`render`] to the bash-smoke test in the parent module, which materializes a
/// single runnable npm shim).
#[cfg(test)]
pub fn render_for_test(body: &str, tool: ShimTool, shim_dir: &Path) -> String {
    render(body, tool, shim_dir)
}

/// Materialize the Phase-1 shims for `terminal_id` into a fresh per-terminal bin
/// dir and return the [`SeamEnv`] the env-seam applies. `port` is the BOUND
/// runner API port (plan §6 — NOT the bootstrap default). `base_dir` is where
/// the per-terminal dir is created (the system temp dir in prod; a tempdir in
/// tests).
///
/// On any IO failure the whole thing returns `None` (fail-open: a shim we
/// couldn't write must not break the terminal — the seam just injects nothing).
pub fn materialize(
    base_dir: &Path,
    terminal_id: &str,
    port: u16,
    mode: InterceptMode,
) -> Option<SeamEnv> {
    // Best-effort: sweep stale per-terminal shim dirs left by sessions that
    // closed without cleanup (crash / kill) before we add ours. Capped + cheap.
    sweep_stale(base_dir, STALE_SHIM_MAX_AGE);

    let shim_dir = base_dir.join(format!("{SHIM_DIR_PREFIX}{terminal_id}"));
    if let Err(e) = std::fs::create_dir_all(&shim_dir) {
        tracing::warn!(error = %e, dir = %shim_dir.display(), "install-intercept: shim dir create failed — interception off for this terminal");
        return None;
    }

    for &tool in SHIM_TOOLS {
        if let Err(e) = write_shims_for(&shim_dir, tool) {
            tracing::warn!(error = %e, tool = tool.program(), "install-intercept: shim write failed — interception off for this terminal");
            return None;
        }
    }

    Some(SeamEnv {
        shim_dir,
        port,
        // The mode the seam injects as QONTINUI_INSTALL_INTERCEPT_MODE — the
        // runner-env-resolved `observe`/`gate` (plan §3 step 3). The shim's gate
        // branch reads THIS value to decide whether to honor an escalate.
        mode: mode.as_str().to_string(),
    })
}

/// Materialize the ALWAYS-ON session-restore identity shims into the
/// CONTENT-ADDRESSED shim dir for this runner build and return its absolute path
/// to PREPEND to the child `PATH` (plan §3b). Unlike [`materialize`], this is
/// NOT gated by the install-intercept master flag — the out-of-box
/// session-restore guarantee applies to every user with zero setup.
///
/// The identity shims (`claude`, `gemini`) append
/// `--session-id $QONTINUI_PINNED_SESSION_ID` to the real provider argv (the
/// runner pre-generates that id per terminal and injects it as env). On any IO
/// failure returns `None` (fail-open: a shim we couldn't write must never break
/// the terminal — the seam just doesn't prepend the identity dir).
///
/// SHARED, not per-terminal (Phase 6, B2). The rendered bytes contain no
/// terminal-specific data — [`render_identity`] substitutes only `@@TOOL@@` and
/// `@@SHIM_DIR@@`, and the terminal id rides `QONTINUI_TERMINAL_ID` /
/// `QONTINUI_PINNED_SESSION_ID` in the child env — so one dir per runner build
/// serves every terminal. After the first materialize a spawn costs a single
/// `stat`. The three things that made per-terminal dirs load-bearing are
/// handled explicitly: teardown no longer deletes it ([`cleanup`]), the orphan
/// reaper now actually runs ([`maybe_sweep_stale`]), and staleness across a
/// runner update is an explicit check ([`identity_build_tag`]).
/// The BASENAME of this runner build's identity-shim directory — the ONE
/// definition of the `prefix + build tag` rule.
///
/// Every producer of that name goes through here or through [`identity_dir`]:
/// [`materialize_identity`], [`identity_dir_if_materialized`],
/// [`touch_identity_liveness`] and [`sweep_stale`]'s own-dir exclusion. The
/// claim used to be made in [`identity_dir`]'s doc while `touch_identity_liveness`
/// and `sweep_stale` each hand-rolled the same `format!` two hundred lines
/// apart — a stated invariant that was already false in its own file, which is
/// the exact second-copy hazard the config report exists to expose.
///
/// It is not cosmetic. If the prefix rule moved and the liveness toucher kept
/// the old spelling, it would silently stop refreshing the marker of the dir
/// every live pane has PATH-prepended, and [`sweep_stale`] would reap it out
/// from under them after [`STALE_SHIM_MAX_AGE`]; if the exclusion in
/// `sweep_stale` kept the old spelling, the sweep would reap this build's own
/// dir immediately.
fn identity_dir_name() -> String {
    format!("{IDENTITY_DIR_PREFIX}{}", identity_build_tag())
}

/// The identity-shim directory for THIS runner build — resolved, never
/// materialized. The name comes from [`identity_dir_name`], so nothing can
/// carry a second copy of the `prefix + build tag` rule.
pub fn identity_dir(base_dir: &Path) -> PathBuf {
    base_dir.join(identity_dir_name())
}

/// The identity-shim directory **iff it is already materialized for this
/// build** — a pure `stat` of the completion marker, with none of
/// [`materialize_identity`]'s effects: it writes no scripts, copies no exes,
/// does not refresh the liveness mtime, and never triggers the orphan sweep.
///
/// Exists for `config_report`'s G3 generation. G3 answers "what does a PTY
/// child spawned RIGHT NOW inherit?", and the single most consequential answer
/// is `PATH` — it decides which binary a child resolves, which is why an
/// operator asking "why does `cargo` in a runner pane hit the interception
/// shim?" must not be told the runner's own `PATH` is what a child gets. But
/// the seam that installs it MATERIALIZES, and a diagnostic that materializes
/// the thing it describes changes the answer by asking the question. So the
/// report asks this instead, and reports the prepend only when the spawn seam
/// would actually perform it — a `None` here is exactly the fail-open case
/// where the real seam prepends nothing either.
pub fn identity_dir_if_materialized(base_dir: &Path) -> Option<PathBuf> {
    let dir = identity_dir(base_dir);
    dir.join(IDENTITY_MARKER).is_file().then_some(dir)
}

pub fn materialize_identity(base_dir: &Path) -> Option<PathBuf> {
    let dir = identity_dir(base_dir);
    let marker = dir.join(IDENTITY_MARKER);

    // FAST PATH — a complete dir for THIS build already exists. No scripts, no
    // exe copies, no hardlink: a stat of the marker, plus one stat (and, when
    // the file is present, a 4-byte header read) of the delivered session CLI.
    // This is what every spawn after the first one costs.
    //
    // The orphan sweep runs AFTER this, never before it: liveness is refreshed
    // here, so sweeping first would let the very dir this call is about to
    // PATH-prepend be reaped in the same call — the "no new terminal for >24h,
    // then the operator opens one" case, where every live pane's PATH suddenly
    // names a directory being `remove_dir_all`'d. See [`maybe_sweep_stale`].
    if let Ok(md) = std::fs::metadata(&marker) {
        // The marker vouches for the scripts, not for `qontinui-pr`: its first
        // delivery may have failed on I/O, it may have appeared beside the
        // runner exe since, or the published copy may have been damaged since.
        // See [`reconcile_session_cli_if_due`].
        reconcile_session_cli_if_due(&dir);
        refresh_identity_liveness(&marker, &md);
        maybe_sweep_stale(base_dir);
        return Some(dir);
    }

    let _guard = IDENTITY_MATERIALIZE_LOCK.lock();
    // Re-check under the lock: a peer spawn may have just materialized it.
    if std::fs::metadata(&marker).is_ok() {
        return Some(dir);
    }

    if let Err(e) = std::fs::create_dir_all(&dir) {
        tracing::warn!(
            error = %e,
            dir = %dir.display(),
            "session-restore: identity shim dir create failed — identity capture off for this terminal"
        );
        return None;
    }
    for &tool in IDENTITY_TOOLS {
        if let Err(e) = write_identity_shims_for(&dir, tool) {
            tracing::warn!(
                error = %e,
                tool,
                "session-restore: identity shim write failed — identity capture off for this terminal"
            );
            return None;
        }
    }
    // Also deliver the `qontinui-pr` session CLI (plan
    // qontinui-pr-credential-provisioning, Phase 2b) onto the same always-on
    // PATH dir. Best-effort, fail-open: an absent/uncopyable binary never
    // breaks the terminal — the identity dir still materializes.
    //
    // Its outcome deliberately does NOT gate the marker. A CLI that could not
    // be delivered now is retried by the fast path
    // ([`reconcile_session_cli_if_due`]). Leaving the dir unsealed instead
    // would make every later spawn pay this whole rewrite in a dir live panes
    // are executing from, and `identity_dir_if_materialized` would report "not
    // on PATH" for a dir the spawn seam does prepend.
    materialize_session_cli(&dir);

    // The marker goes LAST and is what makes the fast path safe: a crash
    // part-way through the writes above leaves no marker, so the next spawn
    // rewrites the dir rather than PATH-prepending a half-written one.
    if let Err(e) = std::fs::write(&marker, identity_build_tag().as_bytes()) {
        tracing::warn!(
            error = %e,
            dir = %dir.display(),
            "session-restore: identity marker write failed — the dir will be re-materialized next spawn"
        );
    }
    tracing::debug!(
        dir = %dir.display(),
        "session-restore: materialized the shared identity shim dir for this runner build"
    );
    // Q5(b): the orphan reaper used to be invoked ONLY from `materialize`, the
    // flag-gated install-intercept path — dark by default — so identity dirs
    // leaked forever. It now hangs off THIS always-on path (rate-limited), which
    // is the only one every terminal actually takes. Deliberately LAST: the dir
    // we just wrote must exist and be current before anything sweeps.
    maybe_sweep_stale(base_dir);
    Some(dir)
}

/// Re-touch THIS runner build's shared identity dir so the orphan sweeper can
/// see that it is in use, driven by the runner's liveness poll rather than by a
/// terminal spawn.
///
/// [`materialize_identity`] is the only other liveness source, and it only runs
/// when a NEW terminal spawns. On a long-lived automation box — 20 panes open,
/// no new pane opened for over [`STALE_SHIM_MAX_AGE`] — that made "in use" mean
/// "someone spawned recently", which is not the same thing at all: the dir every
/// live pane has PATH-prepended would age out and be reaped, and any `claude`
/// launched afterwards would resolve the real binary instead of the shim and
/// lose its `--session-id` pin, silently making that session unrestorable.
/// Called from the 45s poll whenever ANY terminal is alive, so "in use" is a
/// real signal. Costs one `stat` per tick and (at most) one marker write per
/// [`IDENTITY_TOUCH_INTERVAL`].
pub fn touch_identity_liveness(base_dir: &Path) {
    let marker = identity_dir(base_dir).join(IDENTITY_MARKER);
    if let Ok(md) = std::fs::metadata(&marker) {
        refresh_identity_liveness(&marker, &md);
    }
}

/// Content/version tag for the identity shim dir — the Q5(c) staleness check
/// that had NO equivalent before.
///
/// Nothing used to keep a materialized shim current across a runner update
/// except the accident that every single spawn re-rendered the scripts and
/// re-copied `qontinui-shim.exe` from `current_exe().parent()`. Caching removes
/// that accidental refresh, so staleness has to become explicit: the tag hashes
/// everything whose change would make a materialized dir wrong —
///
/// - the runner executable's path, size and mtime (a runner update changes at
///   least one, and it is the source of both copied binaries);
/// - the `qontinui-shim` stub's own size and mtime, and the `qontinui-pr`
///   session CLI's, since those are copied in verbatim;
/// - the shim TEMPLATE bodies and the tool list, so editing
///   `identity_shim.bash` invalidates every materialized dir.
///
/// A changed tag yields a different directory NAME, so the new dir is
/// materialized fresh and the old one is reaped by [`sweep_stale`] once nothing
/// has touched it for [`STALE_SHIM_MAX_AGE`] — no in-place overwrite of files a
/// live terminal may be executing. This is the hazard
/// [`materialize_persistent_identity`] still demonstrates: written once on an
/// operator click, no refresh path, stale `claude.exe` after every update.
fn identity_build_tag() -> &'static str {
    use std::hash::{Hash, Hasher};
    static TAG: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    TAG.get_or_init(|| {
        let mut h = std::collections::hash_map::DefaultHasher::new();
        // Template + tool-set identity.
        IDENTITY_SHIM_BASH.hash(&mut h);
        READ_BACK_SHIM_BASH.hash(&mut h);
        #[cfg(target_os = "windows")]
        {
            IDENTITY_SHIM_CMD.hash(&mut h);
            READ_BACK_SHIM_CMD.hash(&mut h);
        }
        IDENTITY_TOOLS.hash(&mut h);
        SESSION_CLI_BIN.hash(&mut h);
        // Runner build identity + every binary copied into the dir.
        if let Ok(exe) = std::env::current_exe() {
            exe.to_string_lossy().hash(&mut h);
            hash_file_identity(&mut h, &exe);
            if let Some(parent) = exe.parent() {
                hash_file_identity(&mut h, &parent.join(SESSION_CLI_BIN));
            }
        }
        #[cfg(target_os = "windows")]
        if let Some(stub) = locate_stub_exe() {
            hash_file_identity(&mut h, &stub);
        }
        format!("{:016x}", h.finish())
    })
}

/// Fold a file's size + mtime into `h`. An unreadable/absent file contributes a
/// stable "absent" marker rather than being skipped, so the tag still changes
/// when a binary appears or disappears.
fn hash_file_identity(h: &mut impl std::hash::Hasher, path: &Path) {
    use std::hash::Hash;
    match std::fs::metadata(path) {
        Ok(md) => {
            md.len().hash(h);
            let nanos = md
                .modified()
                .ok()
                .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                .map(|d| d.as_nanos())
                .unwrap_or(0);
            nanos.hash(h);
        }
        Err(_) => u128::MAX.hash(h),
    }
}

/// Keep a shared identity dir out of the orphan sweeper's sights while it is in
/// use, WITHOUT refcounting terminals (Q5(a)): rewriting the marker bumps its
/// mtime, and [`sweep_stale`] ages a dir by the newest mtime it contains. Only
/// done once [`IDENTITY_TOUCH_INTERVAL`] has passed, so a burst of spawns
/// performs no writes at all.
fn refresh_identity_liveness(marker: &Path, md: &std::fs::Metadata) {
    let stale = md
        .modified()
        .ok()
        .and_then(|t| t.elapsed().ok())
        .map(|age| age >= IDENTITY_TOUCH_INTERVAL)
        .unwrap_or(true);
    if stale {
        let _ = std::fs::write(marker, identity_build_tag().as_bytes());
    }
}

/// Rate-limited [`sweep_stale`] for the always-on identity path.
fn maybe_sweep_stale(base_dir: &Path) {
    let due = match LAST_SWEEP.lock() {
        Ok(mut last) => {
            let due = last.is_none_or(|t| t.elapsed() >= SWEEP_MIN_INTERVAL);
            if due {
                *last = Some(std::time::Instant::now());
            }
            due
        }
        Err(_) => false,
    };
    if due {
        sweep_stale(base_dir, STALE_SHIM_MAX_AGE);
    }
}

/// The session-CLI binary filename [`materialize_session_cli`] delivers.
/// Named `qontinui-pr` (NOT `qontinui`): this dir is PATH-prepended in every
/// runner terminal, so a `qontinui` bin would shadow the Python qontinui
/// library's `qontinui` console script.
pub const SESSION_CLI_BIN: &str = if cfg!(windows) {
    "qontinui-pr.exe"
} else {
    "qontinui-pr"
};

/// One-shot latch: warn that the session CLI has no deliverable source (absent,
/// or refused as not a runnable executable) ONCE per process, not once per
/// terminal spawn. It bounds the log volume only. The file at the source path
/// can change under a running runner (the 0-byte incident was exactly that),
/// so every attempt still re-checks it.
static SESSION_CLI_UNDELIVERED_WARNED: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

/// Minimum spacing, per identity dir, between two FAST-PATH attempts to put a
/// runnable `qontinui-pr` into a sealed dir that lacks one. The slow path always
/// attempts. This bounds what a persistent failure costs a burst of spawns: a
/// full volume, an obstruction at the CLI's path, or a source that is simply
/// not there each cost at most one source check and one link-or-copy per
/// interval per dir.
const SESSION_CLI_RETRY_INTERVAL: std::time::Duration = std::time::Duration::from_secs(60);

/// When each identity dir last had a fast-path delivery attempt. Keyed by dir,
/// so one dir's attempt never defers another's (and tests, each with its own
/// tempdir, cannot starve each other). A runner has one identity dir per build,
/// so this stays tiny; past [`SESSION_CLI_RETRY_CAP`] entries the ones at least
/// [`SESSION_CLI_RETRY_INTERVAL`] old are dropped.
static SESSION_CLI_RETRIES: std::sync::Mutex<Vec<(PathBuf, std::time::Instant)>> =
    std::sync::Mutex::new(Vec::new());

/// Size past which [`SESSION_CLI_RETRIES`] drops expired entries.
const SESSION_CLI_RETRY_CAP: usize = 64;

/// Sequence for staging-file names: unique within the process, and the pid in
/// the name makes them unique across runner processes sharing a dir.
static SESSION_CLI_STAGE_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Outcome of one attempt to put the `qontinui-pr` session CLI into an identity
/// dir. Returned, not only logged, so each arm is pinned by a test.
#[derive(Debug, Clone, PartialEq, Eq)]
enum SessionCliDelivery {
    /// A validated native executable is in the dir: placed now, or already
    /// there.
    Delivered,
    /// No binary beside the runner exe. `qontinui-pr` is then absent from this
    /// dir: the command is not found, or PATH falls through to a real one.
    SourceMissing,
    /// Something is beside the runner exe but it is not a runnable native
    /// executable, so it is NOT published. Publishing the 0-byte build
    /// placeholder is what made `qontinui-pr create` exit 0 having opened no PR.
    SourceRefused(NotExecutable),
    /// The source was sound but the copy staged from it was not (cut short:
    /// a full volume, a racing writer), so the staged copy was discarded
    /// without replacing anything.
    DestRefused(NotExecutable),
    /// An I/O error: the hard link and the copy both failed, or the staged
    /// copy could not be renamed into place. What was already published is
    /// left as it was, unless it was definitely not runnable.
    Failed(String),
}

/// Deliver the built `qontinui-pr` session CLI — it sits next to the runner exe
/// at runtime: bundled installs carry it as a Tauri `externalBin` sidecar
/// (`tauri.conf.json` + `scripts/bundle-profile-sidecar.mjs`, same mechanism as
/// `qontinui_profile`), and dev/supervisor builds have it in the cargo target
/// dir — into the identity dir so `qontinui-pr create` is on every session's
/// PATH. Best-effort, fail-open: no failure ever breaks the terminal, and none
/// panics.
///
/// What it will NOT do is publish something that is not a runnable native
/// executable. A 0-byte `qontinui-pr.exe` on PATH is worse than none: Git Bash
/// runs a non-PE file as a shell script, so `qontinui-pr create` exits 0,
/// prints nothing and opens no PR, and every caller reading the exit code
/// believes a PR exists (plan
/// `2026-09-27-qontinui-pr-zero-byte-sidecar-placeholder-published-as-session-cli`).
/// An absent CLI is the honest state — the command is not found. An absent or
/// refused binary warns once per process (not per terminal), naming why.
///
/// Every outcome is also RECORDED as the capability manifest's `session_cli`
/// row ([`session_cli_delivery_observation`]), so a running instance reports
/// what delivery actually did rather than only what a log line said.
fn materialize_session_cli(dir: &Path) -> SessionCliDelivery {
    remove_stale_session_cli_stages(dir, std::process::id(), unix_now_secs());
    let exe_dir = current_exe_dir();
    let src = exe_dir.as_deref().map(|d| d.join(SESSION_CLI_BIN));
    let outcome = deliver_session_cli(src.as_deref(), dir);
    crate::capability_manifest::record_observation(
        "session_cli",
        session_cli_delivery_observation(exe_dir.as_deref(), dir, &outcome, DEBUG_BUILD),
    );
    let src_shown = src.as_deref().map_or_else(
        || "<runner exe dir unresolvable>".to_string(),
        |p| p.display().to_string(),
    );
    match &outcome {
        SessionCliDelivery::Delivered => {}
        SessionCliDelivery::SourceMissing | SessionCliDelivery::SourceRefused(_) => {
            if SESSION_CLI_UNDELIVERED_WARNED
                .compare_exchange(
                    false,
                    true,
                    std::sync::atomic::Ordering::AcqRel,
                    std::sync::atomic::Ordering::Relaxed,
                )
                .is_ok()
            {
                match &outcome {
                    SessionCliDelivery::SourceRefused(why) => tracing::warn!(
                        source = %src_shown,
                        reason = %why,
                        "session cli: refusing to put {SESSION_CLI_BIN} on PATH — it is not a \
                         runnable executable, and an empty or non-native one exits 0 having \
                         opened no PR (Git Bash runs it as an empty script). Left off PATH so \
                         `qontinui-pr` fails loudly instead; rebuild it with \
                         `cargo build --bin qontinui-pr` or reinstall the runner"
                    ),
                    _ => tracing::warn!(
                        source = %src_shown,
                        "session cli: {SESSION_CLI_BIN} not found next to the runner exe — \
                         `qontinui-pr create` unavailable in every terminal of this \
                         runner (dev build without the bin, or a bundle missing the \
                         externalBin sidecar)"
                    ),
                }
            }
        }
        SessionCliDelivery::DestRefused(why) => tracing::warn!(
            dir = %dir.display(),
            reason = %why,
            "session cli: the {SESSION_CLI_BIN} copy staged into the identity dir was not a \
             runnable executable and was discarded — a later spawn retries"
        ),
        SessionCliDelivery::Failed(detail) => tracing::warn!(
            dir = %dir.display(),
            detail = %detail,
            "session cli: failed to materialize {SESSION_CLI_BIN} into the identity dir — a \
             later spawn retries"
        ),
    }
    outcome
}

/// The delivery itself, with the source passed in so tests need no binary next
/// to the test executable. See [`materialize_session_cli`] for the contract.
///
/// It never deletes a runnable CLI and never exposes a partial one:
/// - a published copy that is already a runnable image is kept as it is
///   (`Delivered`, nothing written) — the dir's name already pins the source's
///   size and mtime ([`identity_build_tag`]);
/// - a published copy that is DEFINITELY not runnable ([`is_definite_refusal`])
///   comes off PATH first, whatever happens next: absent beats a CLI that exits
///   0 having done nothing. An UNREADABLE one (an I/O error, e.g. a sharing
///   violation) is not a verdict, so it is left for the rename to replace;
/// - the new copy is staged under a hidden name, checked, and only then
///   renamed over the published name, so a concurrent terminal sees the old
///   file or the complete new one, never a partial copy.
fn deliver_session_cli(src: Option<&Path>, dir: &Path) -> SessionCliDelivery {
    let format = ExecutableFormat::host();
    let dest = dir.join(SESSION_CLI_BIN);
    let published = native_executable::check(&dest, format);
    if published.is_ok() {
        return SessionCliDelivery::Delivered;
    }
    if matches!(&published, Err(why) if is_definite_refusal(why)) {
        // A directory at the path is a definite refusal too, but remove_file
        // cannot remove it; the rename below then fails and says so.
        let _ = std::fs::remove_file(&dest);
    }
    let Some(src) = src else {
        return SessionCliDelivery::SourceMissing;
    };
    match native_executable::check(src, format) {
        Ok(_) => {}
        Err(NotExecutable::Missing) => return SessionCliDelivery::SourceMissing,
        Err(why) => return SessionCliDelivery::SourceRefused(why),
    }
    let stage = dir.join(session_cli_stage_name(
        std::process::id(),
        unix_now_secs(),
        SESSION_CLI_STAGE_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed),
    ));
    let _ = std::fs::remove_file(&stage);
    // Hardlink first (zero extra disk when temp shares the exe's volume); fall
    // back to a plain copy (temp on another volume, FS without links).
    if std::fs::hard_link(src, &stage).is_err() {
        if let Err(e) = std::fs::copy(src, &stage) {
            let _ = std::fs::remove_file(&stage);
            return SessionCliDelivery::Failed(format!(
                "copy {} -> {}: {e}",
                src.display(),
                stage.display()
            ));
        }
    }
    // Validate what actually landed, not only what was asked for: a copy cut
    // short (a full volume, a racing writer) must not become the published CLI.
    if let Err(why) = native_executable::check(&stage, format) {
        let _ = std::fs::remove_file(&stage);
        return SessionCliDelivery::DestRefused(why);
    }
    if let Err(e) = std::fs::rename(&stage, &dest) {
        let _ = std::fs::remove_file(&stage);
        return SessionCliDelivery::Failed(format!(
            "rename {} -> {}: {e}",
            stage.display(),
            dest.display()
        ));
    }
    SessionCliDelivery::Delivered
}

/// Seconds since the Unix epoch now; 0 if the clock reads before it.
fn unix_now_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

/// The hidden name a delivery stages its copy under before renaming it into
/// place: `.{SESSION_CLI_BIN}.{pid}.{created_secs}.{seq}.tmp`. The ONE spelling
/// — the stale sweep ([`session_cli_stage_parts`]) parses exactly what this
/// writes. Pure.
///
/// The creation time is IN THE NAME because the file's own mtime cannot say
/// it: a stage is a hard link to the source (same inode, so the source's
/// mtime) or a copy (which keeps the source's last-write time), so a stage
/// made a second ago from a days-old binary reads as days old. Never
/// `set_modified` a stage instead — through a hard link that rewrites the
/// source's own mtime, an input to [`identity_build_tag`].
fn session_cli_stage_name(pid: u32, created_secs: u64, seq: u64) -> String {
    format!(".{SESSION_CLI_BIN}.{pid}.{created_secs}.{seq}.tmp")
}

/// `(pid, created_secs)` from a staging-file name [`session_cli_stage_name`]
/// wrote, or `None` when `name` is not one. Pure.
fn session_cli_stage_parts(name: &str) -> Option<(u32, u64)> {
    let rest = name
        .strip_prefix(&format!(".{SESSION_CLI_BIN}."))?
        .strip_suffix(".tmp")?;
    let mut fields = rest.split('.');
    let pid = fields.next()?.parse().ok()?;
    let created = fields.next()?.parse().ok()?;
    fields.next()?.parse::<u64>().ok()?;
    if fields.next().is_some() {
        return None;
    }
    Some((pid, created))
}

/// How old another process's staging copy must be before it counts as
/// abandoned. A live delivery links or copies and then renames within seconds,
/// so an older stage is a crashed delivery's. A younger one may belong to a
/// second live runner of the same build sharing the dir, and is left for it.
const SESSION_CLI_STAGE_ABANDONED_AFTER: std::time::Duration =
    std::time::Duration::from_secs(10 * 60);

/// Remove the staging copies a delivery in ANOTHER process abandoned in `dir` —
/// a runner that crashed between the link-or-copy and the rename leaves a
/// hidden `.qontinui-pr[.exe].<pid>.<created>.<n>.tmp` (up to ~24 MB) that
/// nothing else reaps until the whole dir is swept. Only a stage whose NAMED
/// creation time is at least [`SESSION_CLI_STAGE_ABANDONED_AFTER`] before
/// `now_secs` is removed (never its mtime: see [`session_cli_stage_name`]), so
/// a delivery another live runner of the same build (same exe, so same dir) is
/// running right now is never cut short. A stage named in the future (a clock
/// step) reads as fresh and stays. `own_pid`'s stages are left alone: they
/// belong to a delivery this process may be running.
///
/// Called by [`materialize_session_cli`], so on the slow path and on every
/// fast-path re-delivery, and always under [`IDENTITY_MATERIALIZE_LOCK`] —
/// which serialises this process's own deliveries. Errors are ignored: a file
/// another process holds open, or one whose age cannot be read, simply stays
/// for the next attempt.
fn remove_stale_session_cli_stages(dir: &Path, own_pid: u32, now_secs: u64) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some((pid, created)) = name.to_str().and_then(session_cli_stage_parts) else {
            continue;
        };
        if pid == own_pid {
            continue;
        }
        if now_secs.saturating_sub(created) >= SESSION_CLI_STAGE_ABANDONED_AFTER.as_secs() {
            let _ = std::fs::remove_file(entry.path());
        }
    }
}

/// Whether a verdict is DEFINITE: the file is not a runnable image and reading
/// it again will not change that. `Missing` (nothing there) and `Unreadable`
/// (an I/O error, which may clear: a sharing violation, an AV scan) are not.
/// Only a definite refusal justifies deleting a published copy. Pure.
fn is_definite_refusal(why: &NotExecutable) -> bool {
    matches!(
        why,
        NotExecutable::NotAFile
            | NotExecutable::Empty
            | NotExecutable::WrongFormat { .. }
            | NotExecutable::NoExecutePermission
    )
}

/// Whether the published CLI's verdict calls for a delivery attempt: it is
/// absent, or definitely not runnable. A runnable copy does not, and neither
/// does an unreadable one — deleting a working CLI on an I/O error would be the
/// worse failure. Pure.
fn session_cli_needs_delivery(published: &Result<u64, NotExecutable>) -> bool {
    match published {
        Ok(_) => false,
        Err(NotExecutable::Missing) => true,
        Err(why) => is_definite_refusal(why),
    }
}

/// Keep a runnable `qontinui-pr` in a SEALED identity dir for the life of the
/// build, not only at the moment the dir was written. Called from
/// [`materialize_identity`]'s fast path on every spawn.
///
/// The marker does not wait for the CLI, so this is where three cases get
/// handled: a CLI whose first delivery failed on I/O is retried; one that
/// appears beside the runner exe after the dir was sealed (a
/// `cargo build --bin qontinui-pr` while the runner runs) is delivered; and a
/// published copy damaged after delivery (an in-place truncation through a
/// hard link shared with the source, AV or tamper damage) is repaired.
///
/// Cost: one stat, plus a 4-byte header read when the file is present. A dir
/// that needs delivery also pays at most one attempt per
/// [`SESSION_CLI_RETRY_INTERVAL`].
fn reconcile_session_cli_if_due(dir: &Path) -> Option<SessionCliDelivery> {
    reconcile_session_cli_at(dir, std::time::Instant::now(), materialize_session_cli)
}

/// [`reconcile_session_cli_if_due`] with the clock and the delivery injected,
/// so tests drive it with their own source and time.
fn reconcile_session_cli_at(
    dir: &Path,
    now: std::time::Instant,
    deliver: impl FnOnce(&Path) -> SessionCliDelivery,
) -> Option<SessionCliDelivery> {
    let dest = dir.join(SESSION_CLI_BIN);
    let needs =
        || session_cli_needs_delivery(&native_executable::check(&dest, ExecutableFormat::host()));
    if !needs() || !session_cli_retry_due(dir, now) {
        return None;
    }
    let _guard = IDENTITY_MATERIALIZE_LOCK.lock();
    // Re-check under the lock: a peer spawn may have just delivered it.
    if !needs() {
        return None;
    }
    Some(deliver(dir))
}

/// Whether `dir` may have a fast-path delivery attempt at `now`, recording the
/// attempt when it may. See [`SESSION_CLI_RETRY_INTERVAL`].
fn session_cli_retry_due(dir: &Path, now: std::time::Instant) -> bool {
    let mut attempts = SESSION_CLI_RETRIES
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let expired =
        |at: &std::time::Instant| now.saturating_duration_since(*at) >= SESSION_CLI_RETRY_INTERVAL;
    if let Some(entry) = attempts.iter_mut().find(|(d, _)| d == dir) {
        if !expired(&entry.1) {
            return false;
        }
        entry.1 = now;
        return true;
    }
    if attempts.len() >= SESSION_CLI_RETRY_CAP {
        attempts.retain(|(_, at)| !expired(at));
    }
    attempts.push((dir.to_path_buf(), now));
    true
}

// ---------------------------------------------------------------------------
// The capability manifest's `session_cli` row (plan
// `2026-09-27-qontinui-pr-zero-byte-sidecar-placeholder-published-as-session-cli`,
// Phase 1d). Delivery used to fail SILENTLY — a 0-byte placeholder published
// as the CLI — so which placement answered, and what was refused, is a value.
// ---------------------------------------------------------------------------

/// Whether THIS process is a debug build. Dev and supervisor builds are debug;
/// the installers ship release builds. Read by [`session_cli_placement`], and
/// injected there so tests can drive both arms.
const DEBUG_BUILD: bool = cfg!(debug_assertions);

/// The directory the running exe sits in — where the `qontinui-pr` source is.
fn current_exe_dir() -> Option<PathBuf> {
    std::env::current_exe()
        .ok()
        .and_then(|exe| exe.parent().map(Path::to_path_buf))
}

/// True when `dir` is a cargo PROFILE dir (`<target>/debug`, `<target>/release`,
/// `<target>/<triple>/<profile>`): cargo always creates both `deps/` and
/// `.fingerprint/` there, and an installer's app dir has neither. Requiring
/// BOTH keeps an app dir that merely ships a `deps` folder from reading as a
/// dev build.
fn is_cargo_profile_dir(dir: &Path) -> bool {
    dir.join("deps").is_dir() && dir.join(".fingerprint").is_dir()
}

/// Which rung a runnable CLI beside an exe in `exe_dir` answers on, plus a
/// sentence saying why.
///
/// - The exe dir or an ANCESTOR is a cargo profile dir →
///   [`Rung::ExeRelativeCheckout`]: a dev build, and the CLI is a cargo
///   artifact of the checkout the exe was built in. The ancestor walk is what
///   covers a supervisor-started temp runner, whose exe is copied into
///   `<profile>/runners/<pool>/` — a dir with no `deps/` of its own that is
///   still a checkout's target dir — and a release build under
///   `target/release`.
/// - Otherwise, a DEBUG build (`debug_build`, i.e. [`DEBUG_BUILD`] outside
///   tests) → [`Rung::ExeRelativeCheckout`] as well. The markers exist only
///   where cargo wrote the default target dir, so a supervisor-deployed or
///   last-known-good copy on a box whose cargo target dir lives elsewhere has
///   none — yet it is a dev build, and telling it that its "installed bundle is
///   missing its externalBin sidecar" would send the reader to the wrong fix.
///   Installers ship release builds, so a debug build is never an installed one.
/// - Otherwise → [`Rung::BundleResource`]: an installed build, and the CLI is
///   the installer's `bundle.externalBin` sidecar placed beside the exe.
///
/// Read-only: two `is_dir` stats per ancestor.
fn session_cli_placement(exe_dir: &Path, debug_build: bool) -> (Rung, String) {
    if let Some(profile) = exe_dir.ancestors().find(|d| is_cargo_profile_dir(d)) {
        return (
            Rung::ExeRelativeCheckout,
            format!(
                "the runner exe runs from a cargo target dir (profile dir {}) — a dev \
                 build, so the CLI is that checkout's cargo artifact",
                profile.display()
            ),
        );
    }
    if debug_build {
        return (
            Rung::ExeRelativeCheckout,
            "the runner exe is a debug build running outside any cargo target dir (a \
             supervisor-deployed or last-known-good copy) — installers ship release \
             builds, so this is a dev build and the CLI beside it a dev-built artifact"
                .to_string(),
        );
    }
    (
        Rung::BundleResource,
        "the runner exe is a release build running from no cargo target dir — an \
         installed build, so the CLI is the installer's `bundle.externalBin` sidecar"
            .to_string(),
    )
}

/// The `session_cli` observation for the CLI source `src` beside an exe in
/// `exe_dir`, given the executable check's `verdict` on it. The one mapping the
/// probe ([`session_cli_observation_in`]) and the delivery recording
/// ([`session_cli_delivery_observation`]) share, so the two cannot disagree
/// about what a verdict means.
///
/// - runnable → the placement's rung, `resolved_path` = the source;
/// - absent → [`Rung::Unresolved`], nothing `rejected` (an absent CLI is the
///   honest state: command-not-found);
/// - present but refused → [`Rung::Unresolved`], `rejected` naming the path and
///   the [`NotExecutable`] reason (the 0-byte placeholder class).
fn session_cli_source_observation(
    exe_dir: &Path,
    src: &Path,
    verdict: Result<u64, NotExecutable>,
    debug_build: bool,
) -> CapabilityObservation {
    let (rung, placement) = session_cli_placement(exe_dir, debug_build);
    match verdict {
        Ok(len) => CapabilityObservation::new(rung)
            .with_resolved_path(src.display().to_string())
            .with_detail(format!(
                "runnable: {len} bytes, {}; {placement}",
                ExecutableFormat::host()
            )),
        Err(NotExecutable::Missing) => {
            let remedy = if rung == Rung::ExeRelativeCheckout {
                "build it with `cargo build --bin qontinui-pr` so it sits beside the runner exe"
            } else {
                "the installed bundle is missing its `bundle.externalBin` sidecar — reinstall"
            };
            CapabilityObservation::new(Rung::Unresolved)
                .with_detail(placement)
                .with_note(format!(
                    "no {SESSION_CLI_BIN} beside the runner exe (looked at {}): delivery has \
                     nothing to put on a terminal's PATH, so `qontinui-pr` fails loudly as \
                     command-not-found — the honest state, not a silent success. To \
                     deliver it, {remedy}.",
                    src.display()
                ))
        }
        Err(why) => CapabilityObservation::new(Rung::Unresolved)
            .with_rejected(format!("{}: {why}", src.display()))
            .with_detail(placement)
            .with_note(format!(
                "REFUSED: a file is beside the runner exe but it is not a runnable native \
                 executable, so it is never published onto a terminal's PATH — under Git \
                 Bash an empty or non-native `qontinui-pr` runs as a shell script and exits \
                 0 having opened no PR. Nothing is delivered until a real \
                 {SESSION_CLI_BIN} replaces it."
            )),
    }
}

/// The sentence every "not on PATH yet" reading ends with — the fast path's
/// re-delivery cadence ([`reconcile_session_cli_if_due`]).
fn session_cli_retry_sentence() -> String {
    format!(
        "a later terminal spawn retries (at most once every {}s per identity dir)",
        SESSION_CLI_RETRY_INTERVAL.as_secs()
    )
}

/// The `session_cli` row when this build's identity dir EXISTS: decided by the
/// PUBLISHED copy in it — the file a terminal's `qontinui-pr` resolves to —
/// with the source's state carried alongside.
///
/// Source and published copy can disagree BY DESIGN ([`deliver_session_cli`]
/// keeps a runnable published copy as it is, and the fast path re-delivers at
/// most once per [`SESSION_CLI_RETRY_INTERVAL`]):
/// - runnable copy, source gone or refused → the placement's rung: terminals
///   still run a working CLI, and the refused source is named in `rejected`;
/// - no copy, runnable source → [`Rung::Unresolved`]: PATH lacks it until a
///   later spawn re-delivers;
/// - no copy, no deliverable source → the source's own verdict;
/// - a copy that is definitely not runnable → [`Rung::Unresolved`], naming it;
/// - a copy that cannot be READ (an I/O error) → [`Rung::Unknown`]: whether a
///   terminal can run it is not known to this probe, and delivery never deletes
///   such a copy either.
///
/// Read-only: two stats and at most two 4-byte header reads.
fn session_cli_published_observation(
    exe_dir: &Path,
    src: &Path,
    source: Result<u64, NotExecutable>,
    published: &Path,
    debug_build: bool,
) -> CapabilityObservation {
    let (rung, placement) = session_cli_placement(exe_dir, debug_build);
    let retry = session_cli_retry_sentence();
    let source_state = match &source {
        Ok(len) => format!("source {} runnable ({len} bytes)", src.display()),
        Err(NotExecutable::Missing) => format!("no source at {}", src.display()),
        Err(why) => format!("source {} refused: {why}", src.display()),
    };
    let refused_source = match &source {
        Ok(_) | Err(NotExecutable::Missing) => None,
        Err(why) => Some(format!("{}: {why}", src.display())),
    };
    let detail = |head: String| format!("{head}; {source_state}; {placement}");
    match native_executable::check(published, ExecutableFormat::host()) {
        Ok(len) => {
            let mut obs = CapabilityObservation::new(rung)
                .with_resolved_path(published.display().to_string())
                .with_detail(detail(format!(
                    "published on PATH: runnable, {len} bytes, {}",
                    ExecutableFormat::host()
                )));
            if source.is_err() {
                obs = obs.with_note(format!(
                    "the source beside the runner exe is no longer deliverable ({source_state}), \
                     but the runnable copy already on PATH is KEPT, so this build's terminals \
                     still run a working `qontinui-pr`"
                ));
            }
            if let Some(refused) = refused_source {
                obs = obs.with_rejected(refused);
            }
            obs
        }
        Err(NotExecutable::Missing) if source.is_ok() => {
            CapabilityObservation::new(Rung::Unresolved)
                .with_detail(detail(format!(
                    "no copy published at {}",
                    published.display()
                )))
                .with_note(format!(
                    "no `qontinui-pr` on this build's terminal PATH right now, although the \
                     source is runnable (its delivery has not landed, or failed): {retry}, \
                     re-delivering it"
                ))
        }
        Err(NotExecutable::Missing) => {
            let obs = session_cli_source_observation(exe_dir, src, source, debug_build);
            obs.with_detail(detail(format!(
                "no copy published at {}",
                published.display()
            )))
        }
        Err(NotExecutable::Unreadable(e)) => CapabilityObservation::new(Rung::Unknown)
            .with_detail(detail(format!(
                "published copy {} unreadable: {e}",
                published.display()
            )))
            .with_note(
                "not observed: the copy on PATH exists but could not be read here — an I/O \
                 error, not a verdict, so whether a terminal can run it is unknown to \
                 `shim_materializer::session_cli_observation` (delivery never deletes an \
                 unreadable copy either)"
                    .to_string(),
            ),
        Err(why) => {
            let mut rejected = format!("{}: {why}", published.display());
            if let Some(refused) = refused_source {
                rejected.push_str(&format!(" | {refused}"));
            }
            let next = if source.is_ok() {
                format!("{retry}, removing it and re-delivering from the runnable source")
            } else {
                "a later spawn removes it, and with no deliverable source `qontinui-pr` then \
                 fails loudly as command-not-found"
                    .to_string()
            };
            CapabilityObservation::new(Rung::Unresolved)
                .with_rejected(rejected)
                .with_detail(detail("published copy not runnable".to_string()))
                .with_note(format!(
                    "the copy on PATH is not a runnable executable — under Git Bash it would \
                     exit 0 having opened no PR; {next}"
                ))
        }
    }
}

/// The `session_cli` row, READ-ONLY, from injected inputs so tests never read
/// the real temp dir or the real exe dir:
/// - `published_dir` — this build's identity dir iff it is materialized. When
///   it is, the row describes the copy a terminal actually runs
///   ([`session_cli_published_observation`]).
/// - Otherwise no terminal has anything on PATH from this build yet, and the
///   row is the SOURCE beside the exe: what the next spawn would deliver.
///
/// Nothing is written either way: stats and at most 4-byte header reads, the
/// very [`native_executable::check`] delivery applies.
fn session_cli_row(
    published_dir: Option<&Path>,
    exe_dir: Option<&Path>,
    debug_build: bool,
) -> CapabilityObservation {
    let Some(exe_dir) = exe_dir else {
        return exe_dir_unresolvable_observation();
    };
    let src = exe_dir.join(SESSION_CLI_BIN);
    let source = native_executable::check(&src, ExecutableFormat::host());
    match published_dir {
        Some(dir) => session_cli_published_observation(
            exe_dir,
            &src,
            source,
            &dir.join(SESSION_CLI_BIN),
            debug_build,
        ),
        None => {
            let obs = session_cli_source_observation(exe_dir, &src, source, debug_build);
            let detail = obs.detail.clone().unwrap_or_default();
            obs.with_detail(format!(
                "{detail}; no identity dir is materialized for this build yet, so this is \
                 what the next terminal spawn would deliver"
            ))
        }
    }
}

/// The capability manifest's `session_cli` row for THIS process — what
/// [`crate::capability_manifest::ManifestInputs::observed_here`] reports, and
/// what `/health`'s `prCredential` hint consults before recommending
/// `qontinui-pr create`. Never materializes the identity dir it describes.
///
/// The identity dir is looked up with [`identity_dir_if_materialized`] over
/// `std::env::temp_dir()` — the SAME base the terminal spawn seam
/// (`terminal::session`, `materialize_identity(&std::env::temp_dir())`) uses,
/// so the row names the file a terminal of this build actually runs.
///
/// One limit, on the COLD `--capability-manifest` door only: the dir's name is
/// [`identity_build_tag`], which each process computes once, from the source's
/// size and mtime at that moment. A cold process started after the source
/// changed computes a different tag than the running runner did, finds no dir,
/// and reports the source instead of the published copy. The running
/// instance's `GET /capability-manifest` and `/health` share its tag, so they
/// read the right dir.
pub fn session_cli_observation() -> CapabilityObservation {
    session_cli_row(
        identity_dir_if_materialized(&std::env::temp_dir()).as_deref(),
        current_exe_dir().as_deref(),
        DEBUG_BUILD,
    )
}

/// `current_exe()` has no parent: there is no source to deliver from, which is
/// a finding about the machine (delivery fails the same way), not about the
/// observer.
fn exe_dir_unresolvable_observation() -> CapabilityObservation {
    CapabilityObservation::new(Rung::Unresolved).with_note(format!(
        "the runner exe's directory could not be resolved (`std::env::current_exe()` \
         failed or has no parent), so there is no {SESSION_CLI_BIN} source to deliver"
    ))
}

/// What one delivery ACTUALLY did, as the `session_cli` row — recorded by
/// [`materialize_session_cli`] for every outcome, on the slow path and on each
/// fast-path re-delivery ([`reconcile_session_cli_if_due`]). The two source
/// verdicts map exactly as the probe maps them; the rest describe the
/// PUBLISHED copy, which only a recording can see.
///
/// - `Delivered` → the placement's rung, `resolved_path` = the published copy
///   on PATH (what answers `qontinui-pr` in a terminal). `Delivered` also
///   covers a runnable copy kept as it was, which says nothing about the
///   source today — the live probe reports that.
/// - `DestRefused` → `unresolved`, `rejected` naming the copy STAGED from the
///   source, which was discarded without replacing anything.
/// - `Failed` → `unresolved`: an I/O error, not a verdict, retried by a later
///   spawn at most once per [`SESSION_CLI_RETRY_INTERVAL`] per identity dir.
fn session_cli_delivery_observation(
    exe_dir: Option<&Path>,
    dir: &Path,
    outcome: &SessionCliDelivery,
    debug_build: bool,
) -> CapabilityObservation {
    let Some(exe_dir) = exe_dir else {
        return exe_dir_unresolvable_observation();
    };
    let src = exe_dir.join(SESSION_CLI_BIN);
    let dest = dir.join(SESSION_CLI_BIN);
    let (rung, placement) = session_cli_placement(exe_dir, debug_build);
    let retry = session_cli_retry_sentence();
    match outcome {
        // Re-reading the published copy gives the row a real length. Should it
        // have gone bad since, the row says so about THAT file.
        SessionCliDelivery::Delivered => {
            match native_executable::check(&dest, ExecutableFormat::host()) {
                Ok(len) => CapabilityObservation::new(rung)
                    .with_resolved_path(dest.display().to_string())
                    .with_detail(format!(
                        "published on PATH: runnable, {len} bytes, {}; {placement}",
                        ExecutableFormat::host()
                    )),
                Err(why) => CapabilityObservation::new(Rung::Unresolved)
                    .with_rejected(format!("{}: {why}", dest.display()))
                    .with_detail(placement)
                    .with_note(format!(
                        "the published copy was not a runnable executable when re-read \
                         after delivery; {retry}"
                    )),
            }
        }
        SessionCliDelivery::SourceMissing => {
            session_cli_source_observation(exe_dir, &src, Err(NotExecutable::Missing), debug_build)
        }
        SessionCliDelivery::SourceRefused(why) => {
            session_cli_source_observation(exe_dir, &src, Err(why.clone()), debug_build)
        }
        SessionCliDelivery::DestRefused(why) => CapabilityObservation::new(Rung::Unresolved)
            .with_rejected(format!(
                "copy of {} staged into {}: {why}",
                src.display(),
                dir.display()
            ))
            .with_detail(placement)
            .with_note(format!(
                "the source was sound, but the copy staged from it into the identity dir \
                 was not a runnable executable (cut short: a full volume, a racing \
                 writer) and was discarded without replacing anything; {retry}"
            )),
        SessionCliDelivery::Failed(detail) => CapabilityObservation::new(Rung::Unresolved)
            .with_detail(placement)
            .with_note(format!(
                "delivery failed ({detail}) — an I/O error, not a verdict: whatever was \
                 already published is left as it was, and {retry}"
            )),
    }
}

/// Render an identity shim template by substituting its `@@…@@` placeholders.
/// Pure. Keys: `@@TOOL@@` (provider program), `@@SHIM_DIR@@` (own dir, skipped
/// in the real-tool scan).
fn render_identity(body: &str, tool: &str, shim_dir: &Path) -> String {
    body.replace("@@TOOL@@", tool)
        .replace("@@SHIM_DIR@@", &shim_dir.to_string_lossy())
}

/// Test-only accessor for [`render_identity`] over `tool`'s bash template.
#[cfg(test)]
pub fn render_identity_for_test(tool: &str, shim_dir: &Path) -> String {
    render_identity(identity_bash_template(tool), tool, shim_dir)
}

/// [`render_identity_for_test`] over a template `body` other than the
/// compiled-in one — a mutated copy, for a mutation check that must not need a
/// rebuild (see `shim_test_support`).
#[cfg(test)]
pub fn render_identity_body_for_test(body: &str, tool: &str, shim_dir: &Path) -> String {
    render_identity(body, tool, shim_dir)
}

/// Write the platform-appropriate identity shim file(s) for `tool`
/// (`claude`/`gemini`) into `dir`. Mirrors [`write_shims_for`]: always an
/// extensionless script (Git Bash + Unix); on Windows ALSO a `.cmd` AND a copy
/// of the compiled `qontinui-shim` stub as `<tool>.exe` ([`copy_exe_stub`]).
///
/// The native `.exe` is the PRIMARY PowerShell/cmd surface (`.EXE` precedes
/// `.CMD` in `PATHEXT`, so when both exist the exe wins). The earlier
/// `.cmd`-only policy here was wrong twice over: (a) its premise —
/// "claude/gemini ship as `.cmd`/scripts, not `.exe`" — does not hold (claude
/// ships as a native `claude.exe` on some installs, which a `.cmd` cannot
/// shadow at all), and (b) batch shims are fundamentally unsafe for argument
/// passing: they are launched via cmd.exe, which cannot accept multi-line or
/// cmd-metachar arguments, so the `.cmd` shim broke EVERY runner pane `claude`
/// launch on 2026-07-03 (the shell-integration function passes a multi-line
/// `--append-system-prompt`; live failure: "The syntax of the command is
/// incorrect."). The `.cmd` is kept ONLY as a fail-open fallback: if the stub
/// copy fails (builds without the sidecar, dev setups) behavior degrades to
/// exactly today's `.cmd` path, logged at debug.
///
/// A read-back tool gets no exe stub: the stub recognises only profiles that
/// pin (`bin/qontinui_shim.rs` `detect_identity_tool`), so as `codex.exe` it
/// would reach its unknown-name passthrough. Its `.cmd` shadows npm's
/// `codex.cmd`.
fn write_identity_shims_for(dir: &Path, tool: &str) -> std::io::Result<()> {
    let bash = render_identity(identity_bash_template(tool), tool, dir);
    let extensionless = dir.join(tool);
    std::fs::write(&extensionless, bash.as_bytes())?;
    set_executable(&extensionless)?;

    #[cfg(target_os = "windows")]
    {
        let cmd_body = render_identity(identity_cmd_template(tool), tool, dir);
        std::fs::write(dir.join(format!("{tool}.cmd")), cmd_body.as_bytes())?;
        // The native exe stub (best-effort, fail-open): the stub detects the
        // identity tool from argv[0], so the one binary serves every pinning
        // profile.
        if !reads_id_back(tool) {
            copy_exe_stub(dir, tool);
        }
    }

    Ok(())
}

/// Write the platform-appropriate shim file(s) for `tool` into `shim_dir`.
fn write_shims_for(shim_dir: &Path, tool: ShimTool) -> std::io::Result<()> {
    let name = tool.program();

    // Extensionless script (Git Bash + Unix). Always written. This is the
    // primary surface for ALL seven tools — agent terminals predominantly use
    // Git Bash, which resolves the extensionless file first for every tool
    // family (no PATHEXT), so it wins for cargo/pip just as for npm.
    let bash = render(SHIM_BASH, tool, shim_dir);
    let extensionless = shim_dir.join(name);
    std::fs::write(&extensionless, bash.as_bytes())?;
    set_executable(&extensionless)?;

    // Windows: also write `<name>.cmd` to shadow the real tool under PATHEXT for
    // cmd/PowerShell.
    //   * npm / npx / pnpm / yarn ship as `<name>.cmd` → a `.cmd` shim WINS
    //     (PATHEXT `.CMD` order, no `.exe` to outrank it).
    //   * cargo / pip / pip3 ship as `<name>.exe` → a `.cmd` CANNOT shadow a
    //     `.exe` (`.EXE` precedes `.CMD` in PATHEXT). For those three we ALSO
    //     materialize a compiled `<name>.exe` stub (Phase 4 — see
    //     [`copy_exe_stub`]) which DOES win under PowerShell/cmd. If the stub
    //     binary is unavailable (dev builds where `qontinui-shim` wasn't built),
    //     we fall back to scripts-only with a debug log — fail-open. The `.cmd`
    //     is still written for every tool (harmless + fail-open) so a cmd user
    //     who fronts the shim dir on a `.cmd`-only PATH still gets coverage.
    #[cfg(target_os = "windows")]
    {
        let cmd_body = render(SHIM_CMD, tool, shim_dir);
        std::fs::write(shim_dir.join(format!("{name}.cmd")), cmd_body.as_bytes())?;
        // cargo/pip/pip3 need the compiled `.exe` to win over the real `.exe`.
        if exe_shadow_needed(tool) {
            copy_exe_stub(shim_dir, name);
        }
    }

    Ok(())
}

/// Whether `tool` ships on Windows as a `<name>.exe` and therefore needs the
/// compiled `<name>.exe` stub to shadow it (a `.cmd` cannot — plan §6). True for
/// `cargo`/`pip`/`pip3`; false for the npm-family `.cmd`-shipped tools.
#[cfg(target_os = "windows")]
pub fn exe_shadow_needed(tool: ShimTool) -> bool {
    matches!(tool, ShimTool::Cargo | ShimTool::Pip | ShimTool::Pip3)
}

/// Copy the compiled `qontinui-shim` stub (it sits next to the runner exe at
/// runtime — resolved via `current_exe().parent()`) into `shim_dir` as
/// `<name>.exe`. Best-effort: any failure (or an absent stub in a dev build) is
/// logged at debug and the materializer falls back to the scripts only —
/// fail-open, never breaks the terminal. The stub detects which tool it is from
/// `argv[0]`, so a single binary serves every materialized name (the
/// `.exe`-shipped install tools AND the always-on identity family
/// `claude`/`gemini`, where the native exe avoids cmd.exe's multi-line-argument
/// limitation).
#[cfg(target_os = "windows")]
fn copy_exe_stub(shim_dir: &Path, name: &str) {
    let stub = match locate_stub_exe() {
        Some(p) => p,
        None => {
            tracing::debug!(
                tool = name,
                "install-intercept: qontinui-shim.exe stub not found next to the runner exe \
                 — PowerShell/cmd shadow for this .exe-shipped tool is unavailable (scripts only)"
            );
            return;
        }
    };
    let dest = shim_dir.join(format!("{name}.exe"));
    if let Err(e) = std::fs::copy(&stub, &dest) {
        tracing::debug!(
            tool = name,
            error = %e,
            "install-intercept: failed to copy qontinui-shim.exe stub — scripts-only fallback"
        );
    }
}

/// Locate the `qontinui-shim` stub binary next to the runner exe. Returns the
/// first candidate that is a runnable native executable, or `None` (dev build /
/// not packaged). A present-but-unrunnable candidate (an empty or truncated
/// file) is skipped like an absent one, so the callers fall back to the
/// scripts instead of copying it in as `claude.exe` / `cargo.exe`.
#[cfg(target_os = "windows")]
fn locate_stub_exe() -> Option<PathBuf> {
    let dir = std::env::current_exe().ok()?.parent()?.to_path_buf();
    for cand in ["qontinui-shim.exe", "qontinui_shim.exe"] {
        let p = dir.join(cand);
        match native_executable::check(&p, ExecutableFormat::host()) {
            Ok(_) => return Some(p),
            Err(NotExecutable::Missing) => {}
            Err(why) => tracing::debug!(
                stub = %p.display(),
                reason = %why,
                "install-intercept: qontinui-shim stub candidate is not a runnable executable — skipped"
            ),
        }
    }
    None
}

// ===========================================================================
// PERSISTENT identity shim (plan
// 2026-07-17-universal-coord-device-identity-for-any-session §6)
// ===========================================================================
//
// Everything above materializes PER-PTY into `temp_dir()/qontinui-identity-<id>`
// and is prepended to the CHILD env only — so a BARE terminal (one the runner
// did not spawn) never sees a shim at all, and the shim's self-provisioning
// fallback (`bin/qontinui_shim.rs`) is dead code for exactly the sessions it
// targets. This section closes that: a STABLE dir (`profile_cli::identity_shim_dir`)
// holding one `claude.exe`, added to the USER PATH from the Settings panel.
//
// ⚠ That Settings toggle IS the delivery gate (trust-boundary option C). It is
// an operator opt-in, independent of the runner-side mint flag
// (`QONTINUI_SESSION_COORD_IDENTITY_ENABLED`) + marker: neither alone grants a
// bare session identity. Do not collapse them, and do not make either implicit.
//
// ⚠ SELF-SPAWN TRAP. A persistent on-PATH `claude.exe` makes the trap the shim's
// module docs already name materially more likely: if `own_shim_dirs` misses this
// dir, the stub resolves ITSELF as the "real" claude. `own_shim_dirs` excludes it
// explicitly via `profile_cli::identity_shim_dir()` — the SAME function used here
// — which is why that path lives in the lib crate rather than being spelled twice.

/// The identity tool the PERSISTENT dir shadows. Deliberately `claude` only,
/// not [`IDENTITY_TOOLS`]: the fallback this dir exists to deliver is
/// `--mcp-config`, which is a claude-CLI flag (`identity_mcp_config_args`
/// returns nothing for gemini), and the per-PTY concerns that justify shadowing
/// gemini (a pinned `--session-id`) do not exist in a bare terminal. Shadowing a
/// tool we would only ever pass through is pure risk with no benefit.
#[cfg(target_os = "windows")]
pub const PERSISTENT_IDENTITY_TOOL: &str = "claude";

/// Materialize the persistent identity dir: create
/// [`crate::profile_cli::identity_shim_dir`] and copy the `qontinui-shim` stub
/// into it as `claude.exe`, reusing [`copy_exe_stub`] / [`locate_stub_exe`].
///
/// Unlike every other materializer here this is **fail-CLOSED** and returns a
/// `Result`: it runs from an explicit operator click, not from a terminal spawn,
/// so a failure must be reported to the Settings UI rather than silently
/// degrading. Adding the dir to PATH without the stub in it would be a silent
/// no-op that reads as "enabled".
#[cfg(target_os = "windows")]
pub fn materialize_persistent_identity() -> Result<PathBuf, String> {
    let dir = qontinui_runner_lib::profile_cli::identity_shim_dir()
        .ok_or_else(|| "home directory unresolvable".to_string())?;
    std::fs::create_dir_all(&dir).map_err(|e| format!("create {}: {e}", dir.display()))?;
    copy_exe_stub(&dir, PERSISTENT_IDENTITY_TOOL);
    let stub = dir.join(format!("{PERSISTENT_IDENTITY_TOOL}.exe"));
    // A runnable image, not merely a file: an empty `claude.exe` on the USER
    // PATH would be the persistent twin of the 0-byte `qontinui-pr` defect. A
    // definitely unrunnable one already there (this dir may be on the USER
    // PATH from an earlier install) is removed before refusing.
    if let Err(why) = native_executable::check(&stub, ExecutableFormat::host()) {
        if is_definite_refusal(&why) {
            let _ = std::fs::remove_file(&stub);
        }
        return Err(format!(
            "the qontinui-shim stub could not be copied to {} — it is not next to the runner \
             executable (a dev build without `cargo build --bin qontinui-shim`?). Refusing to \
             put an empty dir on your PATH.",
            stub.display()
        ));
    }
    Ok(dir)
}

#[cfg(not(target_os = "windows"))]
pub fn materialize_persistent_identity() -> Result<PathBuf, String> {
    Err("the persistent identity shim is Windows-only for now".to_string())
}

/// Delete the persistent identity dir. Idempotent (an absent dir is `Ok`) — the
/// second half of the reversibility that makes the Settings toggle the right
/// gate. Called AFTER the PATH entry is removed, so no window exists in which
/// PATH names a dir whose stub is already gone.
pub fn remove_persistent_identity() -> Result<(), String> {
    let Some(dir) = qontinui_runner_lib::profile_cli::identity_shim_dir() else {
        return Ok(()); // no home dir ⇒ nothing was ever materialized
    };
    match std::fs::remove_dir_all(&dir) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(format!("remove {}: {e}", dir.display())),
    }
}

/// Is the persistent identity shim fully installed — the stub materialized AND
/// its dir on the USER PATH? Both are required: either alone does nothing.
pub fn persistent_identity_installed() -> Result<bool, String> {
    let Some(dir) = qontinui_runner_lib::profile_cli::identity_shim_dir() else {
        return Ok(false);
    };
    // A runnable image, the same test `materialize_persistent_identity`
    // applies: an empty `claude.exe` is not "installed".
    #[cfg(target_os = "windows")]
    let stub_present = native_executable::check(
        &dir.join(format!("{PERSISTENT_IDENTITY_TOOL}.exe")),
        ExecutableFormat::host(),
    )
    .is_ok();
    #[cfg(not(target_os = "windows"))]
    let stub_present = false;
    if !stub_present {
        return Ok(false);
    }
    qontinui_runner_lib::profile_cli::dir_on_user_path(&dir)
}

/// Mark a materialized shim executable (Unix). No-op on Windows (resolution is
/// by extension, not the executable bit).
#[cfg(unix)]
fn set_executable(path: &Path) -> std::io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    let mut perms = std::fs::metadata(path)?.permissions();
    perms.set_mode(0o755);
    std::fs::set_permissions(path, perms)
}

#[cfg(not(unix))]
fn set_executable(_path: &Path) -> std::io::Result<()> {
    Ok(())
}

/// Remove a single terminal's shim dir (plan §4 Phase 4 cleanup). Called from
/// the terminal session teardown (`TerminalSession::close`) so the per-terminal
/// `qontinui-shim-<id>` dir does not leak after the PTY child is reaped.
/// Best-effort: a removal failure is logged at debug and ignored — cleanup must
/// never interfere with teardown, and the stale-sweep ([`sweep_stale`]) reaps
/// any leftover on the next materialize.
/// Reaps ONLY the per-terminal install-intercept dir (`qontinui-shim-<id>`).
///
/// Q5(a): it used to reap `qontinui-identity-<id>` as well, which is precisely
/// what made the identity dir un-shareable — one terminal exiting would
/// `remove_dir_all` a directory every other live terminal still has on its
/// PATH. The identity dir is now content-addressed and shared per runner build
/// ([`materialize_identity`]), so it has no per-terminal owner to clean up
/// after; its lifetime is handled by [`sweep_stale`], which reaps it once
/// nothing has touched it for [`STALE_SHIM_MAX_AGE`]. Refcounting terminals
/// would have been the alternative, and it does not survive a runner crash —
/// mtime liveness does.
pub fn cleanup(base_dir: &Path, terminal_id: &str) {
    let dir = base_dir.join(format!("{SHIM_DIR_PREFIX}{terminal_id}"));
    if !dir.exists() {
        return;
    }
    if let Err(e) = std::fs::remove_dir_all(&dir) {
        tracing::debug!(
            error = %e,
            dir = %dir.display(),
            "install shim dir cleanup failed (will be swept later)"
        );
    }
}

/// Sweep orphaned per-terminal shim dirs older than `max_age` from `base_dir`
/// (plan §4 Phase 4). Best-effort + capped ([`STALE_SWEEP_CAP`]): a session that
/// crashed/was-killed without calling [`cleanup`] leaves a `qontinui-shim-*`
/// dir behind; this reaps it lazily at the next materialize. Any IO error
/// (unreadable dir, racing peer) is silently skipped — never fatal.
pub fn sweep_stale(base_dir: &Path, max_age: std::time::Duration) {
    let entries = match std::fs::read_dir(base_dir) {
        Ok(e) => e,
        Err(_) => return,
    };
    // THIS process's own shared identity dir — never a sweep candidate, at any
    // age. Belt-and-braces beside the ordering fix in [`materialize_identity`]:
    // mtime liveness is a heuristic (a partial `remove_dir_all` on Windows can
    // leave the dir present but missing files, with no marker, and the dir is
    // shared by every live pane), whereas "this is the directory I am currently
    // handing out on PATH" is a fact this process knows for certain.
    let own_identity_dir = identity_dir_name();
    let mut removed = 0usize;
    for entry in entries.flatten() {
        if removed >= STALE_SWEEP_CAP {
            break;
        }
        let path = entry.path();
        // Only our own per-terminal dirs (install-intercept OR always-on
        // identity).
        let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
        let is_ours = name.starts_with(SHIM_DIR_PREFIX) || name.starts_with(IDENTITY_DIR_PREFIX);
        if !is_ours || name == own_identity_dir || !path.is_dir() {
            continue;
        }
        // Age by the NEWEST mtime the dir carries — its own, or any file
        // directly inside it. The directory's own mtime is not enough: on
        // Windows it only moves when an entry is created/removed, so rewriting
        // the shared identity dir's liveness marker (which is how a dir with no
        // per-terminal owner says "still in use") would be invisible and an
        // actively-used dir would be deleted out from under live terminals.
        // Unreadable ⇒ conservatively skip (never delete what we cannot date).
        let aged_out = newest_mtime(&path, entry.metadata().ok().as_ref())
            .and_then(|mtime| mtime.elapsed().ok())
            .map(|age| age >= max_age)
            .unwrap_or(false);
        if aged_out && std::fs::remove_dir_all(&path).is_ok() {
            removed += 1;
        }
    }
    if removed > 0 {
        tracing::debug!(
            removed,
            base = %base_dir.display(),
            "install-intercept: swept stale shim dirs"
        );
    }
}

/// Newest modification time of `dir` itself or any entry directly inside it.
/// `dir_meta` is the caller's already-fetched metadata for `dir` (avoids a
/// second stat). `None` when nothing could be dated.
fn newest_mtime(dir: &Path, dir_meta: Option<&std::fs::Metadata>) -> Option<std::time::SystemTime> {
    let mut newest = dir_meta.and_then(|m| m.modified().ok());
    if let Ok(entries) = std::fs::read_dir(dir) {
        for e in entries.flatten() {
            if let Ok(mtime) = e.metadata().and_then(|m| m.modified()) {
                newest = Some(match newest {
                    Some(cur) if cur >= mtime => cur,
                    _ => mtime,
                });
            }
        }
    }
    newest
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Test-only RAII guard over [`LAST_SWEEP`] — the sweep rate limiter's
    /// timestamp, a process-global that a test forcing the limiter open
    /// otherwise resets for every sibling in the binary and leaves reset when
    /// it ends. The `intercept::BoundPortRestore` shape: capture the
    /// previous value, restore it on drop (including the panic path).
    ///
    /// Restore-on-drop ONLY. It deliberately holds neither `env_lock()`
    /// (`LAST_SWEEP` is not env; the lock would couple this test to every
    /// env-touching site for nothing) nor [`IDENTITY_MATERIALIZE_LOCK`] (that
    /// one is non-reentrant and `materialize_identity` takes it — the test
    /// calls that under this guard, so holding it here would deadlock). Plan
    /// `2026-09-17-runner-tests-share-in-process-mutable-state`, Phase 3.
    struct RestoreLastSweep(Option<std::time::Instant>);

    impl RestoreLastSweep {
        fn capture() -> Self {
            let prev = match LAST_SWEEP.lock() {
                Ok(last) => *last,
                Err(poisoned) => *poisoned.into_inner(),
            };
            Self(prev)
        }

        /// Reset the limiter so the next `maybe_sweep_stale` really sweeps.
        fn force_open() {
            match LAST_SWEEP.lock() {
                Ok(mut last) => *last = None,
                Err(poisoned) => *poisoned.into_inner() = None,
            }
        }
    }

    impl Drop for RestoreLastSweep {
        fn drop(&mut self) {
            match LAST_SWEEP.lock() {
                Ok(mut last) => *last = self.0,
                Err(poisoned) => *poisoned.into_inner() = self.0,
            }
        }
    }

    #[test]
    fn enable_flag_truthiness() {
        for v in ["1", "true", "TRUE", "Yes", "on", " on "] {
            assert!(enabled_from(Some(v)), "{v:?} should enable");
        }
        for v in ["0", "false", "no", "off", "", "  "] {
            assert!(!enabled_from(Some(v)), "{v:?} should NOT enable");
        }
        assert!(!enabled_from(None), "unset = disabled (ships dark)");
    }

    #[test]
    fn render_substitutes_all_placeholders() {
        let dir = Path::new("/tmp/qontinui-shim-xyz");
        let out = render(SHIM_BASH, ShimTool::Npm, dir);
        assert!(!out.contains("@@TOOL@@"));
        assert!(!out.contains("@@SHIM_DIR@@"));
        assert!(!out.contains("@@INSTALL_VERBS@@"));
        assert!(!out.contains("@@PM_WIRE_NAME@@"));
        assert!(!out.contains("@@LOCKSYNC_VERBS@@"));
        assert!(!out.contains("@@NEVER_GATE@@"));
        assert!(out.contains("TOOL=\"npm\""));
        assert!(out.contains("/tmp/qontinui-shim-xyz"));
        // The install-verb table came from the Rust classifier (single source).
        assert!(out.contains("install i add ci"));
    }

    #[test]
    fn render_each_pm_carries_its_verb_table_and_wire_name() {
        let dir = Path::new("/tmp/qontinui-shim-x");
        // npx wires to npm; pip3 wires to pip.
        let npx = render(SHIM_BASH, ShimTool::Npx, dir);
        assert!(npx.contains("TOOL=\"npx\""));
        assert!(npx.contains("PM_WIRE_NAME=\"npm\""), "npx wires to npm");
        assert!(npx.contains("NEVER_GATE=\"1\""), "npx is a never-gate tool");
        let pip3 = render(SHIM_BASH, ShimTool::Pip3, dir);
        assert!(pip3.contains("TOOL=\"pip3\""));
        assert!(pip3.contains("PM_WIRE_NAME=\"pip\""), "pip3 wires to pip");
        // npm honors the gate (not a never-gate tool).
        assert!(render(SHIM_BASH, ShimTool::Npm, dir).contains("NEVER_GATE=\"0\""));
        // cargo's verb table + lockfile-sync verb came from the Rust source.
        let cargo = render(SHIM_BASH, ShimTool::Cargo, dir);
        assert!(cargo.contains("INSTALL_VERBS=\"add update\""));
        assert!(cargo.contains("LOCKSYNC_VERBS=\"update\""));
        // pnpm + yarn verb tables.
        assert!(render(SHIM_BASH, ShimTool::Pnpm, dir).contains("INSTALL_VERBS=\"add install i\""));
        assert!(render(SHIM_BASH, ShimTool::Yarn, dir).contains("INSTALL_VERBS=\"add install\""));
    }

    #[test]
    fn mode_resolution_validates_and_fails_open_to_observe() {
        // gate enables gating; everything else (incl. unset/garbled) ⇒ observe.
        assert_eq!(mode_from(Some("gate")), InterceptMode::Gate);
        assert_eq!(mode_from(Some("GATE")), InterceptMode::Gate);
        assert_eq!(mode_from(Some("observe")), InterceptMode::Observe);
        assert_eq!(mode_from(Some("garbage")), InterceptMode::Observe);
        assert_eq!(mode_from(Some("")), InterceptMode::Observe);
        assert_eq!(mode_from(None), InterceptMode::Observe, "unset ⇒ observe");
    }

    #[test]
    fn materialize_mode_observe_vs_gate_lands_on_seam() {
        let tmp = tempfile::tempdir().unwrap();
        let obs = materialize(tmp.path(), "t-obs", 1, InterceptMode::Observe).unwrap();
        assert_eq!(obs.mode, "observe");
        let gat = materialize(tmp.path(), "t-gate", 1, InterceptMode::Gate).unwrap();
        assert_eq!(gat.mode, "gate", "gate mode rides onto the seam");
    }

    #[test]
    fn rendered_bash_carries_gate_branch_and_a4_message_and_override_key() {
        // Phase 3: the gate branch, the verbatim A4 stderr text, the
        // override-env read, and the override_escalation JSON key must all be
        // present in the rendered bash (the script is the runtime gate, so the
        // template render test is the contract that the gating UX shipped).
        let dir = Path::new("/tmp/qontinui-shim-g");
        let out = render(SHIM_BASH, ShimTool::Npm, dir);
        // Mode gate honored.
        assert!(out.contains("QONTINUI_INSTALL_INTERCEPT_MODE"));
        assert!(out.contains("QONTINUI_INSTALL_OVERRIDE"));
        // The A4 UX (verbatim leading line + the override re-run hint).
        assert!(out.contains("this install is predicted RISKY and was blocked"));
        assert!(out.contains("QONTINUI_INSTALL_OVERRIDE=1"));
        // The override path flips override_escalation on the pre-call JSON.
        assert!(out.contains("override_escalation"));
        // The robust gate-field substring check the shim uses.
        assert!(
            out.contains("\\\"gate\\\":\\\"escalate\\\"") || out.contains("\"gate\":\"escalate\"")
        );
    }

    #[cfg(target_os = "windows")]
    #[test]
    fn rendered_cmd_carries_gate_branch_and_message() {
        // The coarse .cmd variant also honors gate mode (findstr escalate +
        // simplified blocked message + override read).
        let dir = Path::new("C:\\tmp\\qontinui-shim-g");
        let out = render(SHIM_CMD, ShimTool::Npm, dir);
        assert!(out.contains("QONTINUI_INSTALL_INTERCEPT_MODE"));
        assert!(out.contains("QONTINUI_INSTALL_OVERRIDE"));
        assert!(out.contains("predicted RISKY"));
        assert!(out.contains("override_escalation"));
    }

    #[test]
    fn materialize_writes_all_seven_tools_and_returns_seam() {
        let tmp = tempfile::tempdir().unwrap();
        let seam = materialize(tmp.path(), "term-123", 9876, InterceptMode::Observe)
            .expect("materialize ok");
        assert_eq!(seam.port, 9876);
        assert_eq!(seam.mode, "observe");
        for tool in ["npm", "pnpm", "yarn", "npx", "cargo", "pip", "pip3"] {
            let f = seam.shim_dir.join(tool);
            assert!(f.exists(), "extensionless {tool} shim must exist");
            let body = std::fs::read_to_string(&f).unwrap();
            assert!(body.contains(&format!("TOOL=\"{tool}\"")));
            // Windows also gets <tool>.cmd for each.
            #[cfg(target_os = "windows")]
            assert!(
                seam.shim_dir.join(format!("{tool}.cmd")).exists(),
                "{tool}.cmd must exist on Windows"
            );
            // Unix shim is executable.
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let mode = std::fs::metadata(&f).unwrap().permissions().mode();
                assert_eq!(mode & 0o111, 0o111, "{tool} shim must be executable");
            }
        }
    }

    /// §6: the PERSISTENT dir is a stable app-data path, NOT a per-PTY temp dir
    /// — the whole point is that it survives to be on the USER PATH. It must
    /// also carry neither the per-PTY prefix nor live where `sweep_stale`
    /// reaps: a swept-away identity dir would leave a PATH entry pointing at
    /// nothing.
    #[test]
    fn persistent_identity_dir_is_stable_and_never_swept() {
        // On the ambient fixture the stable app-data root IS a temp dir, so
        // "never swept" is asserted structurally: the dir is rooted at
        // `ambient::runner_dir()`, not at the per-PTY `temp_dir()` root that
        // `sweep_stale` reaps.
        let amb = crate::test_env::isolated_ambient();
        let dir = qontinui_runner_lib::profile_cli::identity_shim_dir()
            .expect("the fixture provides a home");
        assert_eq!(
            dir,
            amb.dir().join("runner").join("identity-shim"),
            "the persistent dir must live under the runner app-data root, not where sweep_stale reaps"
        );
        assert!(
            !dir.file_name()
                .unwrap()
                .to_string_lossy()
                .starts_with(IDENTITY_DIR_PREFIX),
            "must not wear the per-PTY prefix — sweep_stale keys off it"
        );
    }

    /// `remove_persistent_identity` is idempotent: an absent dir is `Ok`, and a
    /// second call is a no-op. Reversibility is the reason the Settings toggle
    /// beats a dotfile, so uninstall must never fail on a partial install.
    #[test]
    fn remove_persistent_identity_is_idempotent() {
        let _amb = crate::test_env::isolated_ambient();
        // Never materialized (or already removed) ⇒ Ok, no panic. Runs against
        // the real path but only ever REMOVES what this feature owns, and only
        // when a previous test/opt-in put it there.
        if qontinui_runner_lib::profile_cli::identity_shim_dir()
            .map(|d| d.exists())
            .unwrap_or(false)
        {
            return; // the operator has really opted in — don't delete their dir
        }
        assert!(remove_persistent_identity().is_ok());
        assert!(remove_persistent_identity().is_ok(), "idempotent");
    }

    /// A partial install must read as NOT installed: the stub and the PATH entry
    /// are both required, so `persistent_identity_installed` can never report
    /// `true` off an un-materialized dir.
    #[test]
    fn persistent_identity_not_installed_without_the_stub() {
        let _amb = crate::test_env::isolated_ambient();
        let installed = persistent_identity_installed().unwrap_or(false);
        let stub_present = qontinui_runner_lib::profile_cli::identity_shim_dir()
            .map(|d| d.join("claude.exe").is_file())
            .unwrap_or(false);
        if !stub_present {
            assert!(
                !installed,
                "no stub materialized ⇒ must never report installed"
            );
        }
    }

    #[test]
    fn materialize_identity_writes_every_identity_tool_always() {
        // The identity family is materialized with NO master-flag gate — it is
        // the out-of-box session-restore guarantee.
        let tmp = tempfile::tempdir().unwrap();
        let dir = materialize_identity(tmp.path()).expect("identity materialize ok");
        assert!(
            dir.file_name()
                .unwrap()
                .to_string_lossy()
                .starts_with(IDENTITY_DIR_PREFIX),
            "identity dir uses its own prefix"
        );
        for tool in IDENTITY_TOOLS {
            let f = dir.join(tool);
            assert!(f.exists(), "extensionless {tool} identity shim must exist");
            let body = std::fs::read_to_string(&f).unwrap();
            assert!(body.contains(&format!("TOOL=\"{tool}\"")));
            // Every identity shim respects the recursion guard and signals the
            // runner over the control route.
            assert!(body.contains("QONTINUI_INSTALL_INTERCEPT_GUARD"));
            assert!(body.contains("/control/session-open"));
            if reads_id_back(tool) {
                // A read-back CLI has no id flag: appending one would break
                // it, and there is no pinned id to read.
                assert!(!body.contains("--session-id"), "{tool}");
                assert!(!body.contains("QONTINUI_PINNED_SESSION_ID"), "{tool}");
            } else {
                assert!(body.contains("QONTINUI_PINNED_SESSION_ID"), "{tool}");
                assert!(body.contains("--session-id"), "{tool}");
            }
            #[cfg(target_os = "windows")]
            {
                let cmd_body = std::fs::read_to_string(dir.join(format!("{tool}.cmd")))
                    .expect("the .cmd identity shim exists on Windows");
                assert_eq!(
                    cmd_body.contains("--session-id"),
                    !reads_id_back(tool),
                    "{tool}"
                );
            }
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let mode = std::fs::metadata(&f).unwrap().permissions().mode();
                assert_eq!(
                    mode & 0o111,
                    0o111,
                    "{tool} identity shim must be executable"
                );
            }
        }
    }

    #[test]
    fn render_identity_substitutes_placeholders() {
        let dir = Path::new("/tmp/qontinui-identity-x");
        let out = render_identity_for_test("claude", dir);
        assert!(!out.contains("@@TOOL@@"));
        assert!(!out.contains("@@SHIM_DIR@@"));
        assert!(out.contains("TOOL=\"claude\""));
        assert!(out.contains("/tmp/qontinui-identity-x"));
    }

    /// M5: the Codex identity `.cmd` shim hands the user's arguments to the
    /// real CLI OUTSIDE delayed expansion (which strips every `!` from `%*`),
    /// never through `call` — for an `.exe` or a `.cmd`/`.bat` target alike
    /// (CALL doubles carets) — and never tests a quoted first argument through
    /// `"%~1"`. CONTENT assertions over the template source only: the
    /// templates execute only on Windows, so this does not run them.
    ///
    /// `identity_shim.cmd` is not held to this: its dispatch keeps delayed
    /// expansion ON on purpose, pinned by
    /// `the_cmd_scans_expand_argument_text_only_where_it_cannot_run` in
    /// `bin/qontinui_shim.rs`.
    #[test]
    fn codex_cmd_shim_source_launches_without_call_or_delayed_expansion() {
        {
            let name = "codex_identity_shim.cmd";
            let body = include_str!("../../../resources/intercept/codex_identity_shim.cmd");
            let lines: Vec<&str> = body.lines().map(str::trim).collect();
            // Every line that expands %* runs after the delayed-expansion
            // scope was left for a DisableDelayedExpansion one.
            let disable = lines
                .iter()
                .position(|l| l.starts_with("setlocal DisableDelayedExpansion"))
                .unwrap_or_else(|| panic!("{name}: never leaves delayed expansion"));
            for (i, line) in lines.iter().enumerate() {
                if line.contains("%*")
                    && !line.starts_with("rem")
                    && !line.starts_with("for %%A in (%*)")
                {
                    assert!(
                        i > disable,
                        "{name}:{}: `{line}` expands %* inside delayed expansion",
                        i + 1
                    );
                }
            }
            assert!(
                lines.iter().any(|l| l.starts_with("\"%QSHIM_REAL%\" %*")),
                "{name}: the real CLI runs without CALL"
            );
            // No CALL on any launch line — the .cmd/.bat branch included.
            for (i, line) in lines.iter().enumerate() {
                let lower = line.to_ascii_lowercase();
                assert!(
                    !(lower.starts_with("call ") && line.contains("%*")),
                    "{name}:{}: `{line}` launches through CALL (doubles carets)",
                    i + 1
                );
            }
            assert!(
                !body.contains("\"%~1\"=="),
                "{name}: no quote-fragile first-argument test"
            );
        }
    }

    /// The Codex bash shim's JSON escaping is total: a cwd holding a quote,
    /// a backslash, a newline, a tab or any other control character still
    /// yields a body that parses, with the text it was given.
    #[cfg(unix)]
    #[test]
    fn codex_shim_json_escape_yields_valid_json_for_any_cwd() {
        let (_, from_fn) = READ_BACK_SHIM_BASH
            .split_once("json_escape() {")
            .expect("json_escape defined");
        let (body, _) = from_fn.split_once("\n}\n").expect("json_escape closes");
        let func = format!("json_escape() {{{body}\n}}\n");
        let input = "C:\\it's \"q\"\nline\ttab\r\u{1}end&";
        let out = std::process::Command::new("bash")
            .arg("-c")
            .arg(format!("{func}\njson_escape \"$1\""))
            .arg("json-escape-test")
            .arg(input)
            .output()
            .expect("bash runs");
        assert!(out.status.success());
        let escaped = String::from_utf8(out.stdout).unwrap();
        let parsed: String = serde_json::from_str(&format!("\"{escaped}\""))
            .unwrap_or_else(|e| panic!("not JSON string content: {escaped:?}: {e}"));
        assert_eq!(parsed, "C:\\it's \"q\"\nline\ttab\rend&");
        assert!(
            READ_BACK_SHIM_BASH.contains("--max-time 2"),
            "the start signal is bounded"
        );
    }

    /// The template follows the tool's CLI profile: Claude pins, Codex reads
    /// back. Every tool in the family has a profile, so none falls back by
    /// accident.
    #[test]
    fn identity_templates_follow_the_profile_identity() {
        for tool in IDENTITY_TOOLS {
            assert!(
                qontinui_runner_lib::cli_profile::profile_for_program(tool).is_some(),
                "{tool} has no CLI profile"
            );
        }
        assert!(!reads_id_back("claude"));
        assert!(reads_id_back("codex"));
        let dir = Path::new("/tmp/qontinui-identity-x");
        let codex = render_identity_for_test("codex", dir);
        assert!(codex.contains("TOOL=\"codex\""));
        assert!(!codex.contains("@@TOOL@@") && !codex.contains("@@SHIM_DIR@@"));
        assert!(
            codex.contains("CODEX_HOME"),
            "reports a user-set CODEX_HOME"
        );
        assert!(
            codex.contains("pwd -W"),
            "posts the cwd in the CLI's own frame"
        );
    }

    /// Q5(a). The identity dir is SHARED across every terminal of this runner
    /// build, so a terminal exiting must NOT delete it — that would rip the
    /// PATH shims out from under every other live pane. `cleanup` therefore
    /// reaps only the per-terminal install-intercept dir; the identity dir's
    /// lifetime belongs to `sweep_stale`.
    #[test]
    fn cleanup_reaps_the_install_dir_but_never_the_shared_identity_dir() {
        use std::time::Duration;
        let tmp = tempfile::tempdir().unwrap();
        let install = materialize(tmp.path(), "term-x", 1, InterceptMode::Observe).unwrap();
        let identity = materialize_identity(tmp.path()).unwrap();
        assert!(install.shim_dir.exists() && identity.exists());
        cleanup(tmp.path(), "term-x");
        assert!(!install.shim_dir.exists(), "install dir reaped");
        assert!(
            identity.exists(),
            "the shared identity dir must survive one terminal's teardown — other panes are \
             still running its shims"
        );

        // The sweep owns the identity dir's end-of-life, but never THIS
        // process's own — see `sweep_never_reaps_this_builds_own_identity_dir`.
        // A foreign build's identity dir at zero max-age still goes.
        let foreign = tmp.path().join(format!("{IDENTITY_DIR_PREFIX}0ldbu1ld"));
        std::fs::create_dir_all(&foreign).unwrap();
        sweep_stale(tmp.path(), Duration::from_secs(0));
        assert!(
            !foreign.exists(),
            "a previous build's identity dir is swept"
        );
        assert!(
            identity.exists(),
            "this build's own dir is never a candidate"
        );
    }

    /// G2(3). The sweeper must never reap the identity dir THIS process is
    /// handing out on every terminal's PATH — at any age.
    ///
    /// mtime liveness is a heuristic: the dir has no per-terminal owner, a
    /// partial `remove_dir_all` on Windows (sharing violation on a running
    /// `claude.exe`) can leave it present but missing files with no marker, and
    /// a busy sibling runner instance sweeping the SHARED system temp dir would
    /// otherwise age out an idle instance's dir. "This is the directory I am
    /// currently PATH-prepending" is a fact, not a heuristic — so it wins.
    #[test]
    fn sweep_never_reaps_this_builds_own_identity_dir() {
        use std::time::Duration;
        let tmp = tempfile::tempdir().unwrap();
        let own = materialize_identity(tmp.path()).expect("identity materialize");
        // Zero max-age = "everything is stale". The own dir still survives.
        sweep_stale(tmp.path(), Duration::from_secs(0));
        assert!(
            own.exists(),
            "the dir every live pane has on its PATH must never be swept out from under them"
        );
        assert!(
            own.join(IDENTITY_MARKER).exists(),
            "and it must survive intact, not as a hollowed-out shell"
        );
    }

    /// G2(1). The sweep must not run BEFORE the fast path that refreshes
    /// liveness — on a box where no new terminal has spawned for longer than
    /// `STALE_SHIM_MAX_AGE`, sweeping first would make the very dir this call is
    /// about to return a candidate in the same call. Asserted end-to-end: even
    /// with the rate limiter forced open and a zero-age policy in play, a
    /// `materialize_identity` always returns a dir that EXISTS and is complete.
    #[test]
    fn materialize_identity_never_returns_a_dir_it_just_swept() {
        let tmp = tempfile::tempdir().unwrap();
        // Force the rate limiter open so the sweep really runs in this call.
        // The reset is a write to a process-global; the guard puts the previous
        // value back on drop (including the panic path) so no sibling test —
        // nor the next run of this one — inherits a limiter this test opened.
        let _restore = RestoreLastSweep::capture();
        RestoreLastSweep::force_open();
        let dir = materialize_identity(tmp.path()).expect("first materialize");
        assert!(dir.join(IDENTITY_MARKER).exists());

        RestoreLastSweep::force_open();
        let again = materialize_identity(tmp.path()).expect("cached materialize");
        assert_eq!(dir, again);
        assert!(
            again.join(IDENTITY_MARKER).exists(),
            "the returned dir must still be complete after the in-call sweep"
        );
        for tool in IDENTITY_TOOLS {
            assert!(again.join(tool).exists(), "{tool} shim must survive");
        }
    }

    /// G2(2). Liveness is refreshable WITHOUT a terminal spawn — the runner's
    /// 45s poll drives it whenever any terminal is alive, so "in use" stops
    /// meaning "someone spawned recently".
    #[test]
    fn poll_driven_touch_refreshes_identity_liveness() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = materialize_identity(tmp.path()).expect("materialize");
        let marker = dir.join(IDENTITY_MARKER);
        // Backdate past the touch interval by rewriting the marker through a
        // path that leaves an OLD mtime is not portable; instead assert the
        // contract that matters: the touch is safe, idempotent, and leaves the
        // marker in place (the write itself is gated by IDENTITY_TOUCH_INTERVAL).
        touch_identity_liveness(tmp.path());
        assert!(marker.exists(), "touch must never remove the marker");
        let before = std::fs::read(&marker).unwrap();
        touch_identity_liveness(tmp.path());
        assert_eq!(std::fs::read(&marker).unwrap(), before, "idempotent");

        // An absent dir (nothing materialized yet) is a silent no-op — the poll
        // runs on every tick, including before the first terminal spawn.
        let empty = tempfile::tempdir().unwrap();
        touch_identity_liveness(empty.path());
        assert!(
            !empty
                .path()
                .join(format!("{IDENTITY_DIR_PREFIX}{}", identity_build_tag()))
                .exists(),
            "the touch must never CREATE the dir — materialize owns that"
        );
    }

    /// **F-second-pass-5 regression.** The poll-driven toucher refreshes the
    /// SAME directory `materialize_identity` handed out and `sweep_stale`
    /// excludes.
    ///
    /// [`identity_dir`] documented itself as "the ONE definition of the name"
    /// while [`touch_identity_liveness`] and [`sweep_stale`] each hand-rolled
    /// `format!("{IDENTITY_DIR_PREFIX}{}", identity_build_tag())` of their own.
    /// No divergence had occurred yet — which is precisely why no test caught
    /// it — but the consequence of one is severe and silent: the toucher would
    /// refresh a directory nobody is using, the real one would age past
    /// [`STALE_SHIM_MAX_AGE`], and the sweep would `remove_dir_all` the dir every
    /// live pane has PATH-prepended, so the next `claude` would resolve the real
    /// binary, lose its `--session-id` pin, and become unrestorable.
    ///
    /// `poll_driven_touch_refreshes_identity_liveness` above CANNOT catch that:
    /// a toucher aimed at a non-existent directory is a silent no-op, and every
    /// one of its assertions ("the marker still exists", "the bytes are
    /// unchanged") passes for a no-op. So this test BACKDATES the marker past
    /// [`IDENTITY_TOUCH_INTERVAL`] and asserts the mtime actually MOVES — an
    /// assertion only a toucher resolving the same directory can satisfy.
    #[test]
    fn touch_and_sweep_resolve_the_same_identity_dir_as_materialize() {
        use std::time::{Duration, SystemTime};

        let tmp = tempfile::tempdir().unwrap();
        let dir = materialize_identity(tmp.path()).expect("materialize");
        let marker = dir.join(IDENTITY_MARKER);

        // Backdate well past IDENTITY_TOUCH_INTERVAL so the refresh is DUE.
        let backdated = SystemTime::now() - Duration::from_secs(6 * 60 * 60);
        filetime::set_file_mtime(&marker, filetime::FileTime::from_system_time(backdated))
            .expect("backdate the marker");
        let before = std::fs::metadata(&marker).unwrap().modified().unwrap();
        assert!(
            before < SystemTime::now() - Duration::from_secs(60 * 60),
            "the fixture must actually be stale, or the touch has nothing to do"
        );

        touch_identity_liveness(tmp.path());

        let after = std::fs::metadata(&marker).unwrap().modified().unwrap();
        assert!(
            after > before,
            "the poll-driven toucher did not refresh the dir materialize handed out — the two \
             resolved DIFFERENT names"
        );

        // And the sweep's own-dir exclusion names that same directory: with
        // "everything is stale" it survives, while a foreign identity dir of the
        // same prefix does not.
        let foreign = tmp.path().join(format!("{IDENTITY_DIR_PREFIX}0ldbu1ld"));
        std::fs::create_dir_all(&foreign).unwrap();
        std::fs::write(foreign.join(IDENTITY_MARKER), b"old").unwrap();
        sweep_stale(tmp.path(), Duration::from_secs(0));
        assert!(
            dir.exists() && marker.is_file(),
            "the sweep reaped the dir the toucher had just refreshed"
        );
        assert!(
            !foreign.exists(),
            "…and the sweep must still be doing its job, or the survival above is vacuous"
        );
    }

    /// Every terminal of one runner build reuses ONE content-addressed identity
    /// dir — the whole point of B2 (it used to be 4 script writes + 2 exe
    /// copies + a hardlink PER SPAWN).
    #[test]
    fn identity_dir_is_shared_and_reused_across_spawns() {
        let tmp = tempfile::tempdir().unwrap();
        let first = materialize_identity(tmp.path()).expect("first materialize");
        let marker = first.join(IDENTITY_MARKER);
        assert!(marker.exists(), "a complete dir is marked complete");

        // A sentinel proves the second call does not rewrite the dir.
        let sentinel = first.join("sentinel");
        std::fs::write(&sentinel, b"untouched").unwrap();
        let second = materialize_identity(tmp.path()).expect("second materialize");
        assert_eq!(first, second, "both spawns share one dir");
        assert!(sentinel.exists(), "the cached fast path performs no writes");
    }

    /// Q5(c). Nothing kept a materialized shim current across a runner update
    /// except the accident that every spawn re-rendered it. With that gone the
    /// build tag has to change when the inputs do — otherwise a stale
    /// `claude.exe` from the previous runner build stays on every PATH.
    #[test]
    fn identity_build_tag_changes_when_the_runner_binary_changes() {
        use std::hash::{Hash, Hasher};
        let tmp = tempfile::tempdir().unwrap();
        let fake_exe = tmp.path().join("runner-build.bin");

        // Reproduces `identity_build_tag`'s file-identity contribution, which
        // is the term a runner update moves.
        let tag_for = |p: &Path| {
            let mut h = std::collections::hash_map::DefaultHasher::new();
            IDENTITY_SHIM_BASH.hash(&mut h);
            hash_file_identity(&mut h, p);
            format!("{:016x}", h.finish())
        };

        std::fs::write(&fake_exe, b"build-one").unwrap();
        let before = tag_for(&fake_exe);
        // A runner update replaces the binary — different size (and mtime).
        std::fs::write(&fake_exe, b"build-two-is-a-different-length").unwrap();
        let after = tag_for(&fake_exe);
        assert_ne!(
            before, after,
            "a changed runner binary must change the identity build tag, or the cache would \
             pin every terminal to the previous build's shims forever"
        );

        // An absent binary is a STABLE, distinct input — not "skip", which would
        // make a missing and a present binary hash identically.
        let absent = tag_for(&tmp.path().join("does-not-exist"));
        assert_ne!(absent, after);
        assert_eq!(absent, tag_for(&tmp.path().join("also-missing")));
    }

    /// A dir whose marker is missing (crash part-way through materializing) is
    /// rewritten rather than PATH-prepended half-written.
    #[test]
    fn incomplete_identity_dir_is_rematerialized() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = materialize_identity(tmp.path()).unwrap();
        std::fs::remove_file(dir.join(IDENTITY_MARKER)).unwrap();
        std::fs::remove_file(dir.join(IDENTITY_TOOLS[0])).unwrap();
        let again = materialize_identity(tmp.path()).unwrap();
        assert_eq!(again, dir);
        assert!(
            dir.join(IDENTITY_TOOLS[0]).exists(),
            "an unmarked dir must be rewritten in full"
        );
        assert!(dir.join(IDENTITY_MARKER).exists());
    }

    /// The shared dir has no per-terminal owner, so it says "still in use" by
    /// carrying a fresh mtime inside it. `sweep_stale` must therefore age a dir
    /// by its NEWEST content, not by the directory node alone — otherwise a
    /// continuously-used identity dir is deleted out from under live terminals
    /// after 24h.
    #[test]
    fn sweep_ages_a_dir_by_its_newest_content() {
        use std::time::Duration;
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join(format!("{IDENTITY_DIR_PREFIX}deadbeef"));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join(IDENTITY_MARKER), b"live").unwrap();

        // A max-age far in the past keeps nothing; a huge one keeps everything.
        // The property under test is that the FILE's mtime participates: with a
        // huge max-age the dir survives, and the sweep does not panic reading it.
        sweep_stale(tmp.path(), Duration::from_secs(10 * 365 * 24 * 3600));
        assert!(dir.exists(), "a freshly-touched dir is never swept");
        assert!(
            newest_mtime(&dir, std::fs::metadata(&dir).ok().as_ref()).is_some(),
            "the dir must be dateable from its contents"
        );
    }

    #[test]
    fn materialize_dirs_are_per_terminal() {
        let tmp = tempfile::tempdir().unwrap();
        let a = materialize(tmp.path(), "term-A", 1, InterceptMode::Observe).unwrap();
        let b = materialize(tmp.path(), "term-B", 1, InterceptMode::Observe).unwrap();
        assert_ne!(a.shim_dir, b.shim_dir, "each terminal gets its own bin dir");
    }

    #[test]
    fn cleanup_removes_the_terminal_shim_dir() {
        let tmp = tempfile::tempdir().unwrap();
        let seam = materialize(tmp.path(), "term-clean", 1, InterceptMode::Observe).unwrap();
        assert!(seam.shim_dir.exists(), "materialize created the shim dir");
        cleanup(tmp.path(), "term-clean");
        assert!(!seam.shim_dir.exists(), "cleanup removed the shim dir");
        // Idempotent: a second cleanup (dir already gone) is a no-op.
        cleanup(tmp.path(), "term-clean");
    }

    #[test]
    fn cleanup_unknown_terminal_is_noop() {
        let tmp = tempfile::tempdir().unwrap();
        // No dir for this id — must not panic / error.
        cleanup(tmp.path(), "never-materialized");
    }

    #[test]
    fn sweep_stale_removes_old_keeps_fresh() {
        use std::time::Duration;
        let tmp = tempfile::tempdir().unwrap();

        // A FRESH per-terminal dir (just materialized).
        let fresh = materialize(tmp.path(), "fresh", 1, InterceptMode::Observe).unwrap();

        // An OLD orphan dir: create it, then backdate its mtime via a manual
        // stale marker. We can't easily set mtime portably without filetime, so
        // assert the policy by age threshold: sweep with a ZERO max-age makes the
        // fresh dir itself "aged out", proving the predicate; and sweep with a
        // huge max-age keeps everything. (The mtime-based path is exercised by
        // the two boundary sweeps below.)
        let orphan = tmp.path().join(format!("{SHIM_DIR_PREFIX}orphan"));
        std::fs::create_dir_all(&orphan).unwrap();

        // Huge max-age: nothing is old enough → both survive.
        sweep_stale(tmp.path(), Duration::from_secs(10 * 365 * 24 * 3600));
        assert!(fresh.shim_dir.exists(), "fresh dir kept under huge max-age");
        assert!(orphan.exists(), "orphan kept under huge max-age");

        // Zero max-age: every shim dir is "aged out" → all swept.
        sweep_stale(tmp.path(), Duration::from_secs(0));
        assert!(
            !fresh.shim_dir.exists(),
            "zero max-age sweeps the fresh dir"
        );
        assert!(!orphan.exists(), "zero max-age sweeps the orphan");
    }

    #[test]
    fn sweep_stale_ignores_non_shim_dirs() {
        use std::time::Duration;
        let tmp = tempfile::tempdir().unwrap();
        // A foreign dir NOT matching our prefix must never be touched, even at
        // zero max-age.
        let foreign = tmp.path().join("some-other-tooldir");
        std::fs::create_dir_all(&foreign).unwrap();
        let foreign_file = tmp.path().join("a-loose-file.txt");
        std::fs::write(&foreign_file, b"keep me").unwrap();
        sweep_stale(tmp.path(), Duration::from_secs(0));
        assert!(foreign.exists(), "non-prefixed dir must be left alone");
        assert!(foreign_file.exists(), "loose files must be left alone");
    }

    #[test]
    fn sweep_stale_missing_base_dir_is_noop() {
        let missing = std::env::temp_dir().join("qontinui-nonexistent-sweep-base-zzz");
        // Must not panic when the base dir doesn't exist.
        sweep_stale(&missing, STALE_SHIM_MAX_AGE);
    }

    #[cfg(target_os = "windows")]
    #[test]
    fn materialize_identity_copies_native_exe_when_stub_present() {
        // P0 2026-07-03: the identity dir must carry a NATIVE `<tool>.exe`
        // (PATHEXT: .EXE beats .CMD) so PowerShell/cmd never launch the batch
        // shim, which cannot accept multi-line args. Arrange the stub the way
        // `locate_stub_exe` finds it: a `qontinui-shim.exe` next to
        // `current_exe()` (the test binary's own dir). Create-if-absent and
        // clean up only what we created, so a dev target dir that already has
        // the real stub still passes.
        let exe_dir = std::env::current_exe()
            .unwrap()
            .parent()
            .unwrap()
            .to_path_buf();
        let stub = exe_dir.join("qontinui-shim.exe");
        let created = if stub.exists() {
            false
        } else {
            // A PE header, not arbitrary bytes: `locate_stub_exe` now skips a
            // candidate that is not a runnable image.
            std::fs::write(&stub, session_cli_tests::native_image()).unwrap();
            true
        };

        let tmp = tempfile::tempdir().unwrap();
        let dir = materialize_identity(tmp.path()).expect("identity materialize ok");
        for tool in IDENTITY_TOOLS {
            let exe = dir.join(format!("{tool}.exe"));
            // Only a pinning tool gets the stub (it cannot serve a read-back one).
            assert_eq!(exe.is_file(), !reads_id_back(tool), "{tool}.exe");
            // The .cmd fallback is STILL written alongside (fail-open ladder).
            assert!(dir.join(format!("{tool}.cmd")).is_file());
            assert!(dir.join(tool).is_file());
        }

        if created {
            let _ = std::fs::remove_file(&stub);
        }
    }

    #[test]
    fn materialize_identity_delivers_session_cli_when_binary_present() {
        // Phase 2b (qontinui-pr-credential-provisioning): the identity dir must
        // carry the `qontinui-pr` session CLI so `qontinui-pr create` is on
        // every terminal's PATH. Arrange the binary the way
        // `materialize_session_cli` finds it: next to `current_exe()` (the test
        // binary's own dir). Create-if-absent and clean up only what we
        // created, so a dev target dir that already has the real CLI still
        // passes.
        let name = SESSION_CLI_BIN;
        assert!(
            name.starts_with("qontinui-pr"),
            "the session CLI must NOT be named plain `qontinui` — it would \
             shadow the Python qontinui console script on the PATH-prepended \
             shim dir (got {name})"
        );
        let exe_dir = std::env::current_exe()
            .unwrap()
            .parent()
            .unwrap()
            .to_path_buf();
        let cli = exe_dir.join(name);
        let created = if cli.exists() {
            false
        } else {
            // A native image header, not arbitrary bytes: the materializer now
            // refuses to publish anything the OS loader would not run (an
            // arbitrary payload is exactly the 0-byte-placeholder class).
            session_cli_tests::write_executable(&cli, &session_cli_tests::native_image());
            true
        };

        let tmp = tempfile::tempdir().unwrap();
        let dir = materialize_identity(tmp.path()).expect("identity materialize ok");
        if native_executable::check(&cli, ExecutableFormat::host()).is_ok() {
            assert!(
                dir.join(name).is_file(),
                "{name} must be materialized into the identity dir"
            );
        } else {
            // A pre-existing, unpublishable file we did not create: it must be
            // refused, never published.
            assert!(
                !dir.join(name).exists(),
                "an unrunnable {name} must not be published"
            );
        }

        if created {
            let _ = std::fs::remove_file(&cli);
        }
    }

    #[test]
    fn materialize_identity_survives_absent_session_cli() {
        // Fail-open: when no `qontinui-pr` binary sits next to current_exe the
        // identity dir still materializes with the claude/gemini shims. (If a
        // real CLI binary happens to be present in the test target dir, the
        // stronger delivery assertion is covered by the test above.)
        let tmp = tempfile::tempdir().unwrap();
        let dir = materialize_identity(tmp.path()).expect("identity materialize ok");
        for tool in IDENTITY_TOOLS {
            assert!(dir.join(tool).is_file());
        }
    }

    #[cfg(target_os = "windows")]
    #[test]
    fn exe_shadow_needed_only_for_exe_shipped_tools() {
        // cargo/pip/pip3 ship as .exe → need the compiled stub.
        assert!(exe_shadow_needed(ShimTool::Cargo));
        assert!(exe_shadow_needed(ShimTool::Pip));
        assert!(exe_shadow_needed(ShimTool::Pip3));
        // npm-family ship as .cmd → a .cmd shim already wins.
        assert!(!exe_shadow_needed(ShimTool::Npm));
        assert!(!exe_shadow_needed(ShimTool::Npx));
        assert!(!exe_shadow_needed(ShimTool::Pnpm));
        assert!(!exe_shadow_needed(ShimTool::Yarn));
    }
}

/// The dir holding the REAL tool in the stacked-shim cases (the bash ones in
/// `resolve_wait_tests`, the `.cmd` ones in `cmd_resolve_tests`). It CONTAINS
/// both qontinui shim-dir prefixes and starts with neither, so a template that
/// matched them as substrings would skip the real tool.
#[cfg(test)]
const REAL_DIR_NAME: &str = "the-real-qontinui-identity-qontinui-shim-tool";

/// The bash shim templates' bounded real-tool resolve wait, exercised by
/// RUNNING the rendered templates (2026-10-01: a runner-spawned gate
/// continuation's `claude` was on no PATH entry for the ~2 s of an npm reify,
/// the identity shim scanned once, fell through to `exec claude`, and the
/// continuation was lost 73 ms after spawn).
#[cfg(all(test, unix))]
mod resolve_wait_tests {
    use super::*;
    use crate::install_effects_producer::intercept::shim_test_support::{
        bash, exe_guard, identity_cmd, install_settled_stat, write_exe,
    };
    use std::process::Command;
    use std::time::{Duration, Instant};

    const BUDGET: Duration = Duration::from_secs(40);

    /// A real `claude` that records it ran.
    fn fake_claude_body(marker: &Path) -> String {
        format!("#!/bin/sh\necho ran > '{}'\n", marker.display())
    }

    /// Skip when a real `claude` sits on the system dirs these tests put on
    /// PATH — it would satisfy the scan and mask the behaviour under test.
    fn system_claude_present() -> bool {
        ["/usr/bin/claude", "/bin/claude"]
            .iter()
            .any(|p| Path::new(p).exists())
    }

    #[test]
    fn identity_shim_waits_out_a_reinstall_window_and_runs_the_real_tool() {
        if system_claude_present() {
            return;
        }
        let _serial = exe_guard();
        let tmp = tempfile::tempdir().unwrap();
        let (shim_dir, real_dir) = (tmp.path().join("shim"), tmp.path().join("real"));
        std::fs::create_dir_all(&shim_dir).unwrap();
        std::fs::create_dir_all(&real_dir).unwrap();
        let marker = tmp.path().join("ran");
        install_settled_stat(&real_dir);
        let cmd = identity_cmd(&shim_dir, &real_dir, "10");

        // The tool reappears ~1.5 s into the shim's wait, as after a reify.
        let reappear = {
            let real = real_dir.join("claude");
            let body = fake_claude_body(&marker);
            std::thread::spawn(move || {
                std::thread::sleep(Duration::from_millis(1500));
                write_exe(&real, &body);
            })
        };
        let out = crate::process_helpers::output_with_timeout(cmd, BUDGET).unwrap();
        reappear.join().unwrap();
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(out.status.success(), "shim failed: {stderr}");
        assert!(marker.exists(), "the real claude never ran: {stderr}");
        assert!(
            stderr.contains("claude not found on PATH") && stderr.contains("waiting up to 10s"),
            "the wait must be announced on stderr: {stderr}"
        );
    }

    /// npm's placeholder `bin/claude.exe`, as the reinstall window leaves it.
    const NPM_STUB: &str = "echo \"Error: claude native binary not installed.\" >&2\nexit 1\n";

    /// The 2026-10-21 shape: npm has re-linked `bin/claude` but postinstall has
    /// not yet replaced the placeholder stub. The shim must wait the stub out
    /// rather than exec it.
    ///
    /// The swap is made by a fake `sleep` on PATH, which only the shim's wait
    /// loop calls, so it happens strictly AFTER a scan has seen the stub and
    /// rejected it. A timer thread could fire before the shim's first scan on a
    /// loaded box, and the test would then pass without ever meeting the stub.
    #[test]
    fn identity_shim_waits_out_the_npm_placeholder_stub() {
        if system_claude_present() {
            return;
        }
        let Some(real_sleep) = ["/bin/sleep", "/usr/bin/sleep"]
            .into_iter()
            .find(|p| Path::new(p).exists())
        else {
            eprintln!("SKIP: no /bin/sleep or /usr/bin/sleep for the fake sleep to exec");
            return;
        };
        let _serial = exe_guard();
        let tmp = tempfile::tempdir().unwrap();
        let (shim_dir, real_dir) = (tmp.path().join("shim"), tmp.path().join("real"));
        std::fs::create_dir_all(&shim_dir).unwrap();
        std::fs::create_dir_all(&real_dir).unwrap();
        let marker = tmp.path().join("ran");
        let real = real_dir.join("claude");
        install_settled_stat(&real_dir);
        write_exe(&real, NPM_STUB);
        // "postinstall": the real binary, staged beside the stub and renamed
        // over it on the wait loop's first `sleep`.
        let staged = tmp.path().join("claude.staged");
        write_exe(&staged, &fake_claude_body(&marker));
        write_exe(
            &real_dir.join("sleep"),
            &format!(
                "#!/bin/sh\n[ -e '{staged}' ] && mv -f '{staged}' '{real}'\nexec {real_sleep} \"$@\"\n",
                staged = staged.display(),
                real = real.display(),
            ),
        );
        let cmd = identity_cmd(&shim_dir, &real_dir, "10");

        let out = crate::process_helpers::output_with_timeout(cmd, BUDGET).unwrap();
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(out.status.success(), "shim failed: {stderr}");
        assert!(
            !staged.exists(),
            "the wait loop never ran, so the stub was never treated as a miss: {stderr}"
        );
        assert!(marker.exists(), "the real claude never ran: {stderr}");
        assert!(
            !stderr.contains("native binary not installed"),
            "the stub must not have run: {stderr}"
        );
    }

    /// A stub that outlives the wait: the give-up line names the stub instead
    /// of saying only "not found", and the fall-through runs it.
    #[test]
    fn identity_shim_names_the_npm_placeholder_stub_when_it_gives_up() {
        if system_claude_present() {
            return;
        }
        let _serial = exe_guard();
        let tmp = tempfile::tempdir().unwrap();
        let (shim_dir, real_dir) = (tmp.path().join("shim"), tmp.path().join("real"));
        std::fs::create_dir_all(&shim_dir).unwrap();
        std::fs::create_dir_all(&real_dir).unwrap();
        let stub = real_dir.join("claude");
        write_exe(&stub, NPM_STUB);
        let out = crate::process_helpers::output_with_timeout(
            identity_cmd(&shim_dir, &real_dir, "1"),
            BUDGET,
        )
        .unwrap();
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(!out.status.success(), "the stub exits 1: {stderr}");
        assert!(
            stderr.contains("after waiting 1s; only the npm placeholder stub is there")
                && stderr.contains(&stub.display().to_string()),
            "the give-up line must name the stub: {stderr}"
        );
        assert!(
            stderr.contains("native binary not installed"),
            "the fall-through runs the stub, whose own message the user sees: {stderr}"
        );
    }

    #[test]
    fn identity_shim_names_the_tool_and_path_when_it_gives_up() {
        if system_claude_present() {
            return;
        }
        let _serial = exe_guard();
        let tmp = tempfile::tempdir().unwrap();
        let (shim_dir, real_dir) = (tmp.path().join("shim"), tmp.path().join("real"));
        std::fs::create_dir_all(&shim_dir).unwrap();
        std::fs::create_dir_all(&real_dir).unwrap();
        let begun = Instant::now();
        let out = crate::process_helpers::output_with_timeout(
            identity_cmd(&shim_dir, &real_dir, "1"),
            BUDGET,
        )
        .unwrap();
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            !out.status.success(),
            "nothing to run must not look like success"
        );
        assert!(
            stderr.contains("the real claude was not found on PATH after waiting 1s"),
            "{stderr}"
        );
        assert!(
            stderr.contains(&real_dir.display().to_string()),
            "the diagnostic must name the PATH searched: {stderr}"
        );
        assert!(
            begun.elapsed() < Duration::from_secs(15),
            "the wait must be bounded by QONTINUI_SHIM_RESOLVE_WAIT_SECS"
        );
    }

    /// The argv the real tool receives when the shim is launched with `args`
    /// and the pin set, and with the settings and mcp-config env when `hook_env`.
    fn identity_argv_seen_by_real_tool(args: &[&str], hook_env: bool) -> Vec<String> {
        let _serial = exe_guard();
        let tmp = tempfile::tempdir().unwrap();
        let (shim_dir, real_dir) = (tmp.path().join("shim"), tmp.path().join("real"));
        std::fs::create_dir_all(&shim_dir).unwrap();
        std::fs::create_dir_all(&real_dir).unwrap();
        let seen = tmp.path().join("argv");
        install_settled_stat(&real_dir);
        write_exe(
            &real_dir.join("claude"),
            &format!("#!/bin/sh\nprintf '%s\\n' \"$@\" > '{}'\n", seen.display()),
        );
        let (settings, mcp) = (tmp.path().join("s.json"), tmp.path().join("m.json"));
        std::fs::write(&settings, "{}").unwrap();
        std::fs::write(&mcp, "{}").unwrap();
        let shim = shim_dir.join("claude");
        write_exe(&shim, &render_identity_for_test("claude", &shim_dir));
        let mut cmd = Command::new(bash());
        cmd.arg(&shim)
            .args(args)
            .env_clear()
            .env(
                "PATH",
                format!(
                    "{}:{}:/usr/bin:/bin",
                    shim_dir.display(),
                    real_dir.display()
                ),
            )
            .env("QONTINUI_PINNED_SESSION_ID", "pin-1");
        if hook_env {
            cmd.env("QONTINUI_CLAUDE_HOOK_SETTINGS", &settings)
                .env("QONTINUI_MCP_CONFIG", &mcp);
        }
        let out = crate::process_helpers::output_with_timeout(cmd, BUDGET).unwrap();
        assert!(
            out.status.success(),
            "shim failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        std::fs::read_to_string(&seen)
            .unwrap()
            .lines()
            .map(|l| {
                if l.ends_with("s.json") {
                    "S".to_string()
                } else if l.ends_with("m.json") {
                    "M".to_string()
                } else {
                    l.to_string()
                }
            })
            .collect()
    }

    /// Everything after a `--` is positional, so the shim's flags must land
    /// ahead of it or they would reach the CLI as prompt words. A continuation's
    /// argv has this shape, and it reaches the shim by bare name in a reinstall
    /// window.
    #[test]
    fn identity_shim_keeps_its_flags_ahead_of_the_terminator() {
        assert_eq!(
            identity_argv_seen_by_real_tool(&["--verbose", "--", "the prompt", "--settings"], true),
            [
                "--verbose",
                "--settings",
                "S",
                "--mcp-config",
                "M",
                "--session-id",
                "pin-1",
                "--",
                "the prompt",
                "--settings",
            ]
        );
        // The user-chose branch: no pin, the same placement.
        assert_eq!(
            identity_argv_seen_by_real_tool(&["--session-id", "mine", "--", "the prompt"], true),
            [
                "--session-id",
                "mine",
                "--settings",
                "S",
                "--mcp-config",
                "M",
                "--",
                "the prompt",
            ]
        );
        // A session-looking prompt after `--` is not the user choosing one.
        assert_eq!(
            identity_argv_seen_by_real_tool(&["--", "resume"], true),
            [
                "--settings",
                "S",
                "--mcp-config",
                "M",
                "--session-id",
                "pin-1",
                "--",
                "resume",
            ]
        );
        // Every array the exec line expands is empty here. Only a bash below
        // 4.4 can fail this one, which is the shape it guards.
        assert_eq!(
            identity_argv_seen_by_real_tool(&[], false),
            ["--session-id", "pin-1"]
        );
    }

    /// A non-session invocation (`--version`, `--help`, a management
    /// subcommand FIRST) reaches the real tool untouched: no `--settings`, no
    /// `--mcp-config`, no `--session-id`. A flag that is an option's VALUE, a
    /// subcommand word anywhere but first, and a flag after `--` are sessions,
    /// and are pinned. Mirrors `non_session_invocation` in the exe shim.
    #[test]
    fn identity_shim_passes_non_session_invocations_through_untouched() {
        for argv in [
            &["--version"][..],
            &["-V"],
            &["-h"],
            &["mcp", "list"],
            &["--model", "opus", "-v"],
            &["--resume", "abc", "--help"],
            &["--name", "--", "-v"],
            // A variadic option's first value is the `--` (review r15 A1),
            // and a cluster re-reads `-h` / `-v` (A3): Claude Code prints
            // help / the version for each.
            &["--add-dir", "--", "-h"],
            &["-ph"],
            &["-pv"],
            // Their pinned form is refused by 2.1.334's parser, so they pass
            // through bare (review 16 CX1).
            &["agents"],
            &["import", "codex"],
            &["plugin", "eval", "init"],
            &["plugins"],
        ] {
            assert_eq!(
                identity_argv_seen_by_real_tool(argv, true),
                argv,
                "{argv:?}"
            );
        }
        for argv in [
            &["--model", "-v"][..],
            &["--model", "-V"],
            &["-p", "mcp"],
            &["MCP", "list"],
            &["Agents"],
            // A required-value option's value is never the flag (review A4).
            &["--prefill", "-h"],
            &["--prefill-b64", "-h"],
            &["--deep-link-cwd-b64", "-v"],
            // A variadic option takes its FIRST value whatever it looks like
            // (review r15 A1): a beta, directory or file named `-h` / `-v`,
            // and `--add-dir -c` chooses no session.
            &["--betas", "-h"],
            &["--add-dir", "-v", "hi"],
            &["--file", "-h"],
            &["--add-dir", "-c"],
            // A bare `resume` is a prompt (review r14 A3): pinned.
            &["resume"],
        ] {
            let mut want: Vec<&str> = argv.to_vec();
            want.extend([
                "--settings",
                "S",
                "--mcp-config",
                "M",
                "--session-id",
                "pin-1",
            ]);
            assert_eq!(
                identity_argv_seen_by_real_tool(argv, true),
                want,
                "{argv:?}"
            );
        }
        assert_eq!(
            identity_argv_seen_by_real_tool(&["--", "--help"], true),
            [
                "--settings",
                "S",
                "--mcp-config",
                "M",
                "--session-id",
                "pin-1",
                "--",
                "--help"
            ]
        );
    }

    /// A SETTLED hit never waits and adds nothing to stderr (TRANSPARENT). The
    /// fake `stat` reports the freshly written fake `claude` as long settled;
    /// `identity_shim_settle_tests` covers the changing arms.
    #[test]
    fn identity_shim_resolved_tool_never_waits_or_writes_stderr() {
        if system_claude_present() {
            return;
        }
        let _serial = exe_guard();
        let tmp = tempfile::tempdir().unwrap();
        let (shim_dir, real_dir) = (tmp.path().join("shim"), tmp.path().join("real"));
        std::fs::create_dir_all(&shim_dir).unwrap();
        std::fs::create_dir_all(&real_dir).unwrap();
        let marker = tmp.path().join("ran");
        install_settled_stat(&real_dir);
        write_exe(&real_dir.join("claude"), &fake_claude_body(&marker));
        let out = crate::process_helpers::output_with_timeout(
            identity_cmd(&shim_dir, &real_dir, "10"),
            BUDGET,
        )
        .unwrap();
        assert!(out.status.success());
        assert!(marker.exists());
        assert!(
            out.stderr.is_empty(),
            "TRANSPARENT: a settled hit adds no output: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }

    /// `01` must read as one second (`08` would otherwise be an invalid octal
    /// literal in the shim's arithmetic).
    #[test]
    fn identity_shim_wait_accepts_leading_zeros() {
        if system_claude_present() {
            return;
        }
        let _serial = exe_guard();
        let tmp = tempfile::tempdir().unwrap();
        let (shim_dir, real_dir) = (tmp.path().join("shim"), tmp.path().join("real"));
        std::fs::create_dir_all(&shim_dir).unwrap();
        std::fs::create_dir_all(&real_dir).unwrap();
        for wait in ["01", "08"] {
            let out = crate::process_helpers::output_with_timeout(
                identity_cmd(&shim_dir, &real_dir, wait),
                BUDGET,
            )
            .unwrap();
            let stderr = String::from_utf8_lossy(&out.stderr);
            let secs = wait.trim_start_matches('0');
            assert!(
                stderr.contains(&format!("after waiting {secs}s")),
                "{wait}: {stderr}"
            );
            assert!(!stderr.contains("value too great"), "{wait}: {stderr}");
        }
    }

    /// The install shim: an unresolved real tool on the INSTALL path used to run
    /// `"" install …` (the empty name). It now takes the PATH-stripped
    /// fall-through, with the diagnostic, and propagates `not found` (127).
    #[test]
    fn install_shim_unresolved_tool_reports_and_exits_127() {
        let _serial = exe_guard();
        let tmp = tempfile::tempdir().unwrap();
        let (shim_dir, empty_dir) = (tmp.path().join("shim"), tmp.path().join("empty"));
        std::fs::create_dir_all(&shim_dir).unwrap();
        std::fs::create_dir_all(&empty_dir).unwrap();
        let shim = shim_dir.join("npm");
        write_exe(&shim, &render_for_test(SHIM_BASH, ShimTool::Npm, &shim_dir));
        for args in [&["--version"][..], &["install", "left-pad"][..]] {
            let mut cmd = Command::new(bash());
            // PATH holds no npm at all, so nothing real can ever run here.
            cmd.arg(&shim)
                .args(args)
                .current_dir(tmp.path())
                .env_clear()
                .env(
                    "PATH",
                    format!("{}:{}", shim_dir.display(), empty_dir.display()),
                )
                .env("QONTINUI_SHIM_RESOLVE_WAIT_SECS", "0");
            let out = crate::process_helpers::output_with_timeout(cmd, BUDGET).unwrap();
            let stderr = String::from_utf8_lossy(&out.stderr);
            assert_eq!(out.status.code(), Some(127), "{args:?}: {stderr}");
            assert!(
                stderr.contains("the real npm was not found on PATH after waiting 0s"),
                "{args:?}: {stderr}"
            );
            assert!(
                !stderr.contains("waiting up to"),
                "0 disables the wait: {stderr}"
            );
        }
    }

    /// `timeout` by ABSOLUTE path, for the same reason as [`bash`].
    fn timeout_bin() -> Option<&'static str> {
        ["/usr/bin/timeout", "/bin/timeout", "/usr/local/bin/timeout"]
            .into_iter()
            .find(|p| Path::new(p).exists())
    }

    /// Two materialized shims of one family stacked on PATH ahead of the real
    /// tool, each in a dir carrying a qontinui shim-dir name. Runs `<tool>
    /// --version` through EACH shim under `timeout -k 2 5` and asserts the
    /// real tool's sentinel came back with exit 0.
    ///
    /// Before plan
    /// `2026-11-04-identity-shim-foreign-shim-ping-pong-and-secondary-runner-pty-socket-overflow`
    /// Phase 1 each shim skipped only its OWN dir, so each resolved the other
    /// shim as the "real" tool and `exec`ed it: an exec ping-pong that keeps
    /// the pid and never returns (exit 124 here).
    ///
    /// Between the shims and the real tool sit two DECOY dirs, each holding a
    /// `<tool>` that prints `DECOY` and exits 3, so every arm of the template's
    /// `is_qontinui_shim_dir` is RUN, not only the name-prefix one: a dir named
    /// otherwise but sealed by the identity marker, and the family's prefix
    /// upper-cased (the bracket-class case fold) with two trailing `/` (the
    /// trim loop). `dir_b` also rides with one trailing `/`, and an empty entry
    /// sits among them. A template that misses either decoy resolves it as the
    /// real tool and fails the asserts. The real tool's dir CONTAINS both
    /// prefixes without starting with either, so a template that skips by
    /// substring rather than by prefix skips the real tool and fails too.
    fn assert_stacked_shims_reach_the_real_tool(
        family_prefix: &str,
        tool: &str,
        render_into: impl Fn(&Path) -> String,
    ) {
        let _serial = exe_guard();
        let tmp = tempfile::tempdir().unwrap();
        let dir_a = tmp.path().join(format!("{family_prefix}a"));
        let dir_b = tmp.path().join(format!("{family_prefix}b"));
        let marked = tmp.path().join("renamed-shim-dir");
        let upper = tmp
            .path()
            .join(format!("{}c", family_prefix.to_ascii_uppercase()));
        let real_dir = tmp.path().join(REAL_DIR_NAME);
        for d in [&dir_a, &dir_b, &marked, &upper, &real_dir] {
            std::fs::create_dir_all(d).unwrap();
        }
        write_exe(&dir_a.join(tool), &render_into(&dir_a));
        write_exe(&dir_b.join(tool), &render_into(&dir_b));
        std::fs::write(marked.join(IDENTITY_MARKER), b"tag").unwrap();
        for decoy in [&marked, &upper] {
            write_exe(&decoy.join(tool), "#!/bin/sh\necho DECOY\nexit 3\n");
        }
        write_exe(
            &real_dir.join(tool),
            "#!/bin/sh\necho REAL-TOOL-SENTINEL\nexit 0\n",
        );
        let path = format!(
            "{}:{}/:{}::{}//:{}:/usr/bin:/bin",
            dir_a.display(),
            dir_b.display(),
            marked.display(),
            upper.display(),
            real_dir.display()
        );
        for shim_dir in [&dir_a, &dir_b] {
            // `timeout -k 2 5` where coreutils has one; elsewhere (macOS) the
            // outer `output_with_timeout` bound alone, so a ping-pong there is
            // an `Err` from the unwrap below rather than a silent skip.
            let mut cmd = match timeout_bin() {
                Some(timeout) => {
                    let mut c = Command::new(timeout);
                    c.args(["-k", "2", "5", bash()]);
                    c
                }
                None => Command::new(bash()),
            };
            cmd.arg(shim_dir.join(tool))
                .arg("--version")
                .current_dir(tmp.path())
                .env_clear()
                .env("PATH", &path)
                .env("QONTINUI_SHIM_RESOLVE_WAIT_SECS", "0");
            let out = crate::process_helpers::output_with_timeout(cmd, BUDGET).unwrap();
            let stdout = String::from_utf8_lossy(&out.stdout);
            let stderr = String::from_utf8_lossy(&out.stderr);
            assert!(
                !stdout.contains("DECOY"),
                "{tool} via {} dispatched to a qontinui shim dir (marker or upper-cased \
                 name): stdout: {stdout} stderr: {stderr}",
                shim_dir.display()
            );
            assert_eq!(
                out.status.code(),
                Some(0),
                "{} through {} must reach the real tool, not another qontinui shim \
                 (124 = the exec ping-pong timed out); stdout: {stdout} stderr: {stderr}",
                tool,
                shim_dir.display()
            );
            assert!(
                stdout.contains("REAL-TOOL-SENTINEL"),
                "the real {tool} never ran via {}: stdout: {stdout} stderr: {stderr}",
                shim_dir.display()
            );
        }
    }

    /// Plan `2026-11-04-identity-shim-foreign-shim-ping-pong-…` Phase 1: an
    /// identity shim never dispatches to ANOTHER qontinui identity-shim dir
    /// (the inherited `qontinui-identity-*` dir of a calling session).
    ///
    /// No `system_claude_present` skip: the fake real dir sits AHEAD of the
    /// system dirs on PATH, so a system `claude` can never satisfy the scan
    /// first.
    #[test]
    fn identity_shim_skips_foreign_qontinui_shim_dir() {
        assert_stacked_shims_reach_the_real_tool(IDENTITY_DIR_PREFIX, "claude", |dir| {
            render_identity_for_test("claude", dir)
        });
    }

    /// The same, for the install-interception family (`qontinui-shim-*`).
    /// Same PATH order, so a system `npm` cannot mask it either.
    #[test]
    fn install_shim_skips_foreign_qontinui_shim_dir() {
        assert_stacked_shims_reach_the_real_tool(SHIM_DIR_PREFIX, "npm", |dir| {
            render_for_test(SHIM_BASH, ShimTool::Npm, dir)
        });
    }
}

/// The `.cmd` shim templates' PATH walk, exercised by RUNNING them under
/// cmd.exe on a Windows host. This is the `.cmd` twin of the stacked-shim
/// cases in `resolve_wait_tests` (plan
/// `2026-11-04-identity-shim-foreign-shim-ping-pong-and-secondary-runner-pty-socket-overflow`,
/// Phase 1).
///
/// `shim.cmd` is the PRIMARY cmd/PowerShell surface for the npm family, which
/// ships as `<name>.cmd` and so gets no native stub to outrank it
/// ([`exe_shadow_needed`]). `identity_shim.cmd` is the fallback when the native
/// stub is absent. Until this module, no test ran either template, so their
/// `:is_qontinui_shim_dir` subroutine had been read but never executed.
///
/// No Linux box can run cmd.exe, so the module carries its own negative
/// control: the same harness over each template with one arm of the
/// subroutine removed must land on a decoy. Every Windows run therefore shows
/// both that the templates pass and that the harness can fail.
#[cfg(all(test, windows))]
mod cmd_resolve_tests {
    use super::*;
    use std::process::Output;
    use std::time::Duration;

    const BUDGET: Duration = Duration::from_secs(60);

    /// Every env var the two `.cmd` templates read that would change the
    /// dispatch under test: a recursion guard, a runner port (a curl
    /// round-trip), a pin, delivered settings. A Windows dev box running this
    /// suite inside a runner pane carries all of them. Keep this list in step
    /// with the `%QONTINUI_…%` names in `identity_shim.cmd` and `shim.cmd`
    /// (`QONTINUI_SHIM_RESOLVE_WAIT_SECS` is set explicitly below instead).
    const AMBIENT_SHIM_ENV: &[&str] = &[
        "QONTINUI_INSTALL_INTERCEPT_GUARD",
        "QONTINUI_INSTALL_INTERCEPT_PORT",
        "QONTINUI_INSTALL_INTERCEPT_MODE",
        "QONTINUI_INSTALL_OVERRIDE",
        "QONTINUI_PINNED_SESSION_ID",
        "QONTINUI_CLAUDE_HOOK_SETTINGS",
        "QONTINUI_MCP_CONFIG",
        "QONTINUI_POLICY_DELIVERED_SHA",
        "QONTINUI_POLICY_DELIVERED_FILE",
        "QONTINUI_TERMINAL_ID",
    ];

    /// One template under test: its family prefix, its tool, its renderer.
    type Template = (&'static str, &'static str, fn(&Path) -> String);

    /// The two `.cmd` templates under test.
    fn templates() -> [Template; 2] {
        [
            (IDENTITY_DIR_PREFIX, "claude", |dir: &Path| {
                render_identity(IDENTITY_SHIM_CMD, "claude", dir)
            }),
            (SHIM_DIR_PREFIX, "npm", |dir: &Path| {
                render(SHIM_CMD, ShimTool::Npm, dir)
            }),
        ]
    }

    /// Two rendered `.cmd` shims of one family stacked on PATH ahead of the
    /// real tool, with the same decoys as the bash case: a dir sealed by the
    /// identity marker, and the family prefix upper-cased. `dir_b` rides with
    /// a trailing `\/` (both separators, so the trim loop runs twice), and an
    /// empty entry sits among them. The decoys carry no trailing separator, so
    /// a mutant that dispatches to one `call`s a plain path. Runs `<tool>
    /// --version` through EACH shim and returns each run's output.
    ///
    /// A shim that resolves the other shim as the real tool `call`s it, and
    /// the two recurse until cmd.exe's batch stack gives out or
    /// `output_with_timeout` kills the tree; either way no sentinel.
    fn run_through_stacked_cmd_shims(
        family_prefix: &str,
        tool: &str,
        render_into: impl Fn(&Path) -> String,
    ) -> Vec<(String, Output)> {
        let tmp = tempfile::tempdir().unwrap();
        let dir_a = tmp.path().join(format!("{family_prefix}a"));
        let dir_b = tmp.path().join(format!("{family_prefix}b"));
        let marked = tmp.path().join("renamed-shim-dir");
        let upper = tmp
            .path()
            .join(format!("{}c", family_prefix.to_ascii_uppercase()));
        let real_dir = tmp.path().join(REAL_DIR_NAME);
        for d in [&dir_a, &dir_b, &marked, &upper, &real_dir] {
            std::fs::create_dir_all(d).unwrap();
        }
        let script = format!("{tool}.cmd");
        std::fs::write(dir_a.join(&script), render_into(&dir_a)).unwrap();
        std::fs::write(dir_b.join(&script), render_into(&dir_b)).unwrap();
        std::fs::write(marked.join(IDENTITY_MARKER), b"tag").unwrap();
        for decoy in [&marked, &upper] {
            std::fs::write(decoy.join(&script), "@echo DECOY\r\n@exit /b 3\r\n").unwrap();
        }
        std::fs::write(
            real_dir.join(&script),
            "@echo REAL-TOOL-SENTINEL\r\n@exit /b 0\r\n",
        )
        .unwrap();
        let system32 = std::env::var("SystemRoot")
            .map(|root| format!("{root}\\System32"))
            .unwrap_or_else(|_| r"C:\Windows\System32".to_string());
        let path = format!(
            "{};{}\\/;{};;{};{};{system32}",
            dir_a.display(),
            dir_b.display(),
            marked.display(),
            upper.display(),
            real_dir.display()
        );
        let mut runs = Vec::with_capacity(2);
        for shim_dir in [&dir_a, &dir_b] {
            // std launches a `.cmd` through cmd.exe with its own argument
            // escaping, so the template runs as a pane's cmd.exe would run it.
            // Its own hidden console: the identity shim switches the console
            // code page while it checks its arguments and refuses the run when
            // it changes, so parallel tests sharing one console failed each
            // other here.
            let mut cmd = crate::process_helpers::no_window(shim_dir.join(&script));
            cmd.arg("--version")
                .current_dir(tmp.path())
                // Case-insensitive on Windows: this replaces the inherited `Path`.
                .env("PATH", &path)
                .env("QONTINUI_SHIM_RESOLVE_WAIT_SECS", "0");
            for var in AMBIENT_SHIM_ENV
                .iter()
                .chain(qontinui_runner_lib::claude_env::INHERITED_SESSION_MARKERS)
            {
                cmd.env_remove(var);
            }
            let label = format!("{script} via {}", shim_dir.display());
            let out =
                crate::process_helpers::output_with_timeout(cmd, BUDGET).unwrap_or_else(|e| {
                    panic!("{label} never returned (a shim-to-shim `call` loop?): {e}")
                });
            runs.push((label, out));
        }
        runs
    }

    fn assert_each_reached_the_real_tool(runs: &[(String, Output)]) {
        for (label, out) in runs {
            let stdout = String::from_utf8_lossy(&out.stdout);
            let stderr = String::from_utf8_lossy(&out.stderr);
            assert!(
                !stdout.contains("DECOY"),
                "{label} dispatched to a qontinui shim dir (marker or upper-cased name): \
                 stdout: {stdout} stderr: {stderr}"
            );
            assert_eq!(
                out.status.code(),
                Some(0),
                "{label} must reach the real tool, not another qontinui shim; \
                 stdout: {stdout} stderr: {stderr}"
            );
            assert!(
                stdout.contains("REAL-TOOL-SENTINEL"),
                "{label}: the real tool never ran; stdout: {stdout} stderr: {stderr}"
            );
        }
    }

    #[test]
    fn identity_cmd_shim_skips_foreign_qontinui_shim_dir() {
        let [(prefix, tool, render_into), _] = templates();
        assert_each_reached_the_real_tool(&run_through_stacked_cmd_shims(
            prefix,
            tool,
            render_into,
        ));
    }

    #[test]
    fn install_cmd_shim_skips_foreign_qontinui_shim_dir() {
        let [_, (prefix, tool, render_into)] = templates();
        assert_each_reached_the_real_tool(&run_through_stacked_cmd_shims(
            prefix,
            tool,
            render_into,
        ));
    }

    /// The negative control. Each template, with its marker arm or its case
    /// fold removed, must send both runs to a decoy, so a green run of the two
    /// tests above is evidence that the harness can tell.
    #[test]
    fn cmd_shim_harness_catches_a_template_missing_an_arm() {
        const MUTANTS: [(&str, &str, &str); 2] = [
            (
                "marker arm removed",
                r#"if exist "!DTRIM!\.qontinui-identity-build" set "DSKIP=1""#,
                "rem marker arm removed",
            ),
            ("case fold removed", r#"if /I "!DNAME:"#, r#"if "!DNAME:"#),
        ];
        for (prefix, tool, render_into) in templates() {
            for (mutant, needle, replacement) in MUTANTS {
                let runs = run_through_stacked_cmd_shims(prefix, tool, |dir| {
                    let body = render_into(dir);
                    assert!(
                        body.contains(needle),
                        "the {tool} .cmd template no longer contains `{needle}`; update \
                         the `{mutant}` mutant to its current spelling"
                    );
                    body.replace(needle, replacement)
                });
                for (label, out) in &runs {
                    let stdout = String::from_utf8_lossy(&out.stdout);
                    let stderr = String::from_utf8_lossy(&out.stderr);
                    assert!(
                        stdout.contains("DECOY"),
                        "{label} with the {mutant} still avoided every decoy, so the \
                         harness cannot detect that arm missing; stdout: {stdout} \
                         stderr: {stderr}"
                    );
                }
            }
        }
    }
}

/// Both bash templates PARSE, on every OS the suite runs on (Git Bash on
/// Windows). The text tests compare the templates and pass on a script bash
/// cannot read: an apostrophe inside a single-quoted printf format once made
/// every shimmed `claude`/`npm` exit 2, which only the cfg(unix) tests could
/// see.
#[cfg(test)]
mod bash_parse_tests {
    use super::*;
    use std::path::PathBuf;
    use std::process::Command;
    use std::time::Duration;

    const BUDGET: Duration = Duration::from_secs(30);

    /// A bash for `bash -n`: Git Bash on Windows, `/bin/bash` elsewhere, else
    /// whatever `bash` runs. `None` only when no bash is installed at all.
    fn find_bash() -> Option<PathBuf> {
        let fixed: &[&str] = if cfg!(windows) {
            &[
                "C:/Program Files/Git/bin/bash.exe",
                "C:/Program Files/Git/usr/bin/bash.exe",
            ]
        } else {
            &["/bin/bash"]
        };
        if let Some(p) = fixed.iter().map(PathBuf::from).find(|p| p.exists()) {
            return Some(p);
        }
        let mut probe = Command::new("bash");
        probe.args(["-c", "exit 0"]);
        crate::process_helpers::output_with_timeout(probe, BUDGET)
            .ok()
            .filter(|o| o.status.success())
            .map(|_| PathBuf::from("bash"))
    }

    /// Mutation check: an apostrophe put inside any single-quoted printf
    /// format of either template (`runner's`) fails this with bash's syntax
    /// error.
    #[test]
    fn the_bash_templates_parse() {
        let Some(bash) = find_bash() else {
            // A CI runner without bash would otherwise turn this green while
            // checking nothing.
            assert!(
                std::env::var_os("CI").is_none(),
                "no bash on this CI runner: the bash templates were not parsed"
            );
            eprintln!("SKIP: no bash on this machine");
            return;
        };
        let dir = tempfile::tempdir().unwrap();
        for (name, text) in [
            ("shim.bash", SHIM_BASH),
            ("identity_shim.bash", IDENTITY_SHIM_BASH),
        ] {
            let path = dir.path().join(name);
            std::fs::write(&path, text).unwrap();
            let mut cmd = Command::new(&bash);
            cmd.arg("-n").arg(&path);
            let out = crate::process_helpers::output_with_timeout(cmd, BUDGET)
                .unwrap_or_else(|e| panic!("bash -n {name} did not return: {e}"));
            assert!(
                out.status.success(),
                "{name} does not parse: {}",
                String::from_utf8_lossy(&out.stderr)
            );
        }
    }
}

/// The rendered `.cmd` shims, run under a real `cmd.exe` for what a drift test
/// on the template text cannot see: whether prompt text ever runs as a
/// command, whether a non-session invocation is PINNED as on main (the `.cmd`
/// fallback classifies none; the exe and bash shims do), whether
/// the dispatch reads `!` and `)` as main (83475abb6) does, and whether a gated
/// install is refused.
/// Each case types `call <tool> <args>` (or, for the caret cases, the bare
/// command) into a driver batch file, the way a prompt would, against a fake
/// real tool that records the policy marker it inherited and its raw argument
/// text, counts its runs, and exits 7. The raw text is split as the Microsoft
/// C runtime splits a command line ([`crt_argv`]), which is the argv the real
/// `claude`/`npm` (node, a CRT program) receives.
#[cfg(all(test, windows))]
mod cmd_shim_tests {
    use super::*;
    use std::process::{Command, Stdio};
    use std::time::Duration;

    const BUDGET: Duration = Duration::from_secs(60);
    const PIN: &str = "00000000-0000-0000-0000-000000000000";
    /// chcp by its full path, as the shim runs it (review 20 A2).
    const CHCP: &str = r"%SystemRoot%\System32\chcp.com";

    struct Rig {
        _tmp: tempfile::TempDir,
        root: PathBuf,
        real: PathBuf,
        cwd: PathBuf,
        marker: PathBuf,
        runs: PathBuf,
    }

    /// What one run of the fake real tool recorded.
    struct Recorded {
        /// The whole marker file, for failure messages.
        text: String,
        /// The `QONTINUI_POLICY_DELIVERED_SHA` it inherited, as `SHA=[...]`.
        sha: String,
        /// Its raw argument text (`%*`), as the shim's dispatch passed it.
        raw: String,
        /// That text split as the C runtime splits it.
        argv: Vec<String>,
    }

    /// A scratch tree holding a fake real `<tool>.cmd` and a working dir.
    ///
    /// The fake tool switches its console to code page 65001 around its
    /// echoes and then restores the previous one, so the record holds the
    /// arguments as the tool received them. In the console's own code page
    /// (OEM, 437 on a US box) the echo best-fit them: a combining diaeresis
    /// became a `"`, which unbalanced the record's quotes and folded the pin
    /// into one prompt word that the shim never produced (review 20 C1).
    /// chcp is named by its full path, as the shim names it.
    fn rig(tool: &str) -> Rig {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().to_path_buf();
        let (real, cwd) = (root.join(REAL_DIR_NAME), root.join("cwd"));
        std::fs::create_dir_all(&real).unwrap();
        std::fs::create_dir_all(&cwd).unwrap();
        let marker = root.join("ran.txt");
        let runs = root.join("runs.txt");
        let (m, r) = (marker.display(), runs.display());
        std::fs::write(
            real.join(format!("{tool}.cmd")),
            format!(
                "@echo off\r\nsetlocal\r\nset \"FCP=\"\r\n\
                 for /f \"tokens=2 delims=:\" %%c in ('{chcp}') do \
                 for /f \"delims=. \" %%d in (\"%%c\") do set \"FCP=%%d\"\r\n\
                 {chcp} 65001 >nul\r\n\
                 >\"{m}\" echo SHA=[%QONTINUI_POLICY_DELIVERED_SHA%]\r\n\
                 >>\"{m}\" echo ARGS=%*\r\n\
                 if defined FCP {chcp} %FCP% >nul\r\n\
                 >>\"{r}\" echo RUN\r\nexit /b 7\r\n",
                chcp = CHCP
            ),
        )
        .unwrap();
        Rig {
            _tmp: tmp,
            root,
            real,
            cwd,
            marker,
            runs,
        }
    }

    /// Split a Windows command-line tail as the Microsoft C runtime (UCRT)
    /// builds argv: blanks separate arguments outside quotes; a `"` toggles
    /// quoting, and `""` inside quotes is one literal `"`; 2n backslashes
    /// before a `"` are n backslashes and the quote still toggles, 2n+1 are n
    /// backslashes and a literal `"`; backslashes elsewhere are literal.
    /// Checked against Python's own `sys.argv` (a UCRT program) on every
    /// command line these tests record, plus `a""b`, `"a""b"`, `"a"""b"`,
    /// `"" x`, `a\\"b c"`, `"a b\\" c`, `x"y z"w`, `"abc`, `\\\"x`.
    fn crt_argv(tail: &str) -> Vec<String> {
        let chars: Vec<char> = tail.chars().collect();
        let (mut args, mut cur) = (Vec::new(), String::new());
        let (mut in_arg, mut quoted, mut i) = (false, false, 0);
        while i < chars.len() {
            let c = chars[i];
            if c == '\\' {
                let mut n = 0;
                while i < chars.len() && chars[i] == '\\' {
                    n += 1;
                    i += 1;
                }
                in_arg = true;
                if chars.get(i) == Some(&'"') {
                    cur.push_str(&"\\".repeat(n / 2));
                    if n % 2 == 1 {
                        cur.push('"');
                        i += 1;
                    }
                } else {
                    cur.push_str(&"\\".repeat(n));
                }
                continue;
            }
            if c == '"' {
                in_arg = true;
                if quoted && chars.get(i + 1) == Some(&'"') {
                    cur.push('"');
                    i += 2;
                } else {
                    quoted = !quoted;
                    i += 1;
                }
                continue;
            }
            if (c == ' ' || c == '\t') && !quoted {
                if in_arg {
                    args.push(std::mem::take(&mut cur));
                    in_arg = false;
                }
            } else {
                cur.push(c);
                in_arg = true;
            }
            i += 1;
        }
        if in_arg {
            args.push(cur);
        }
        args
    }

    #[test]
    fn crt_argv_splits_as_the_c_runtime() {
        let cases: &[(&str, &[&str])] = &[
            (r#" a "b c" d"#, &["a", "b c", "d"]),
            (r#"a""b"#, &["ab"]),
            (r#""a""b""#, &["a\"b"]),
            (r#""" x"#, &["", "x"]),
            (r#"a\\"b c""#, &["a\\b c"]),
            (r#""a b\\" c"#, &["a b\\", "c"]),
            (r#"\\\"x"#, &["\\\"x"]),
            (
                r#"C:\"Program Files"\x   --session-id p"#,
                &["C:\"Program", "Files\\x   --session-id p"],
            ),
            (r#"a\b "c\d""#, &["a\\b", "c\\d"]),
        ];
        for &(tail, want) in cases {
            assert_eq!(crt_argv(tail), want, "{tail}");
        }
    }

    /// The fake tool's record of its last run, or `None` if it never ran.
    fn recorded(rig: &Rig) -> Option<Recorded> {
        // The fake tool records in UTF-8 (see [`rig`]); lossy only so a
        // stray byte reads as a failure message rather than a panic.
        let text = String::from_utf8_lossy(&std::fs::read(&rig.marker).ok()?).into_owned();
        let line = |key: &str| {
            text.lines()
                .find_map(|l| l.strip_prefix(key))
                .unwrap_or_default()
                .to_string()
        };
        let (sha, raw) = (format!("SHA={}", line("SHA=")), line("ARGS="));
        let argv = crt_argv(&raw);
        Some(Recorded {
            text,
            sha,
            raw,
            argv,
        })
    }

    /// How many times the fake real tool ran since the last `run_line`.
    fn run_count(rig: &Rig) -> usize {
        std::fs::read_to_string(&rig.runs)
            .map(|t| t.lines().count())
            .unwrap_or(0)
    }

    /// Run the driver line `line` with `path` as PATH (plus system32) and no
    /// inherited QONTINUI_* variable but a pin, a policy marker and a zero
    /// resolve wait, plus `extra`, so nothing reaches a live runner (no test
    /// here sets QONTINUI_INSTALL_INTERCEPT_PORT). An inherited `TOOL` or
    /// `REAL` is removed too: the gate test sets `TOOL` on purpose. Returns
    /// stdout+stderr; the caller reads the marker for what ran.
    fn run_line_env(rig: &Rig, line: &str, path: &[String], extra: &[(&str, &str)]) -> String {
        run_line_full(rig, line, path, extra).0
    }

    /// [`run_line_env`], plus the exit code of the `cmd` that ran the driver.
    /// A driver line that names the shim WITHOUT `call` hands control to it
    /// for good, so the driver's `RC=` line never runs and this code is the
    /// shim's own exit code.
    fn run_line_full(
        rig: &Rig,
        line: &str,
        path: &[String],
        extra: &[(&str, &str)],
    ) -> (String, Option<i32>) {
        let _ = std::fs::remove_file(&rig.marker);
        let _ = std::fs::remove_file(&rig.runs);
        for e in std::fs::read_dir(&rig.cwd).unwrap() {
            let _ = std::fs::remove_file(e.unwrap().path());
        }
        let driver = rig.root.join("driver.bat");
        std::fs::write(
            &driver,
            format!("@echo off\r\n{line}\r\necho RC=%ERRORLEVEL%\r\n"),
        )
        .unwrap();
        let mut cmd = Command::new("cmd");
        cmd.args(["/d", "/c"]).arg(&driver);
        run_shim_command(rig, cmd, line, path, extra)
    }

    /// Run `line` as if TYPED at a cmd prompt: handed to `cmd /d /s /c` as
    /// the process's UTF-16 command line, so a non-ASCII character reaches
    /// the shim as itself (a driver .bat is decoded in the console code
    /// page, which best-fits it first) and a `%` needs no doubling. Same
    /// environment as [`run_line_full`]; the status is the shim's own.
    fn run_typed(
        rig: &Rig,
        line: &str,
        path: &[String],
        extra: &[(&str, &str)],
    ) -> (String, Option<i32>) {
        use std::os::windows::process::CommandExt;
        let _ = std::fs::remove_file(&rig.marker);
        let _ = std::fs::remove_file(&rig.runs);
        for e in std::fs::read_dir(&rig.cwd).unwrap() {
            let _ = std::fs::remove_file(e.unwrap().path());
        }
        let mut cmd = Command::new("cmd");
        cmd.raw_arg(format!("/d /s /c \"{line}\""));
        run_shim_command(rig, cmd, line, path, extra)
    }

    fn run_shim_command(
        rig: &Rig,
        mut cmd: Command,
        line: &str,
        path: &[String],
        extra: &[(&str, &str)],
    ) -> (String, Option<i32>) {
        use std::os::windows::process::CommandExt;
        let sysroot = std::env::var("SystemRoot").unwrap_or_else(|_| r"C:\Windows".into());
        // Its own hidden console (CREATE_NO_WINDOW): the shim switches the
        // console code page while it captures, and parallel tests sharing
        // one console would switch it under each other.
        cmd.current_dir(&rig.cwd)
            .stdin(Stdio::null())
            .creation_flags(0x0800_0000);
        for (k, _) in std::env::vars() {
            let upper = k.to_ascii_uppercase();
            if upper.starts_with("QONTINUI_") || upper == "TOOL" || upper == "REAL" {
                cmd.env_remove(k);
            }
        }
        // A test run from a Claude Code session's shell is not a nested launch.
        for marker in qontinui_runner_lib::claude_env::INHERITED_SESSION_MARKERS {
            cmd.env_remove(marker);
        }
        cmd.env("PATH", format!("{};{sysroot}\\system32", path.join(";")))
            .env("QONTINUI_PINNED_SESSION_ID", PIN)
            .env("QONTINUI_POLICY_DELIVERED_SHA", "inheritedsha")
            .env("QONTINUI_SHIM_RESOLVE_WAIT_SECS", "0");
        for (k, v) in extra {
            assert_ne!(
                *k, "QONTINUI_INSTALL_INTERCEPT_PORT",
                "never reach a runner"
            );
            // An empty value REMOVES the variable (cmd's default for
            // `NoDefaultCurrentDirectoryInExePath`, which this harness may set).
            if v.is_empty() {
                cmd.env_remove(k);
            } else {
                cmd.env(k, v);
            }
        }
        let out = crate::process_helpers::output_with_timeout(cmd, BUDGET)
            .unwrap_or_else(|e| panic!("{line}: the shim did not return: {e}"));
        let text = format!(
            "{}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        (text, out.status.code())
    }

    fn run_line(rig: &Rig, line: &str, path: &[String]) -> String {
        run_line_env(rig, line, path, &[])
    }

    fn shim_dir(rig: &Rig, name: &str, body: &str, tool: &str) -> PathBuf {
        let dir = rig.root.join(name);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join(format!("{tool}.cmd")), body).unwrap();
        dir
    }

    fn s(p: &Path) -> String {
        p.to_string_lossy().into_owned()
    }

    /// No line of the output STARTS with the injected command's output (a
    /// quote-flipped `echo INJECTED"\x` prints `INJECTED"\x"`, not a bare
    /// `INJECTED`), and nothing was written into the cwd (the `type
    /// nul>INJECTED` payloads create a file there if they run).
    fn assert_nothing_ran(rig: &Rig, argline: &str, out: &str) {
        assert!(
            !out.lines().any(|l| l.trim_start().starts_with("INJECTED")),
            "{argline}: prompt text ran as a command: {out}"
        );
        let created: Vec<_> = std::fs::read_dir(&rig.cwd).unwrap().collect();
        assert!(
            created.is_empty(),
            "{argline}: the shim wrote into the cwd: {created:?}"
        );
    }

    /// What the real tool must have received.
    #[derive(Clone, Copy, PartialEq, Debug)]
    enum Expect {
        /// A session: `--session-id <pin>` as two argv entries of their own.
        Pinned,
        /// The user chose a session (`--resume abc`): the :passthrough
        /// dispatch, no `--session-id` in the raw text at all.
        UserChose,
        /// The shim appended `--session-id <pin>` (it is in the raw text),
        /// but an unbalanced quote in the user's own argument makes the C
        /// runtime fold it into the LAST argv entry, so Claude Code reads it
        /// as prompt text and the session is NOT pinned. Measured, not
        /// desired: the shim cannot rebalance the caller's quotes, and the
        /// argument was already malformed for the real tool. Every such row
        /// has a backslash before a quote (`C:\"...`), which the CRT reads
        /// as a literal quote where cmd reads a quote.
        Swallowed,
        /// The shim appended `--session-id <pin>` AFTER the user's own `--`
        /// (the .cmd dispatch appends after `%*`), so Claude Code reads both
        /// as prompt text and the session is NOT pinned. Measured, not
        /// desired (review 17 A6); the exe and bash shims insert their flags
        /// before the first `--`.
        AfterTerminator,
    }

    /// `--session-id <pin>` among the tokens Claude Code reads as options:
    /// adjacent, and before any `--` that ends the options (a pin after the
    /// user's `--` is prompt text).
    fn has_pin(argv: &[String]) -> bool {
        qontinui_runner_lib::claude_env::claude_argv_scanned_tokens(argv)
            .windows(2)
            .any(|w| w[0] == "--session-id" && w[1] == PIN)
    }

    /// The `.cmd` fallback classifies NO invocation as non-session: every
    /// `--version` / `--help` / management-subcommand run is pinned, as on
    /// main (83475abb6). A cmd-side classifier unpinned the prompts `fix,-h`,
    /// `x=--version`, `--name a=-h`, `install, then run the tests` (cmd splits
    /// on `,;=`), and its second dispatch route ran an operator group after a
    /// scan-ending token (review A1/A2). Mutations each case catches: adding
    /// any flag or subcommand match back unpins the `--version` / `fix,-h` /
    /// `mcp list` rows; going back to `set "TOK=%~1"` runs the text after the
    /// `&` of `C:\"a&echo INJECTED"\x` (prints `INJECTED"\x"`) and of
    /// `C:\"a&type nul>INJECTED&rem "\x` (creates the file), both measured.
    ///
    /// The dispatch is main's (83475abb6): delayed expansion on, so a `!`
    /// eats text from what the real tool receives. In this rig, which sets
    /// no hook settings, `"fix it!"` reaches it as `fix it`; measured with
    /// hook settings set, everything from the `!` to the `C:` of the
    /// appended `--settings` path is lost, so the prompt gets the rest of the
    /// hook path glued on and `--settings` is lost (unquoted, `--mcp-config`
    /// and `--session-id` too), the same on main. And `%*` sits inside
    /// parenthesised blocks, so an unquoted `)` would close one early: the
    /// operator check refuses it first (exit 255, nothing run). Review round 12
    /// measured the release that kept `!` and dispatched past a `)`: it
    /// handed the tool arguments the scan never read and ran operators after a
    /// scan-ending `!`, so both are KNOWN LIMITATIONS again, as on main.
    #[test]
    fn identity_cmd_pins_non_session_invocations_and_never_runs_prompt_text() {
        use Expect::*;
        let rig = rig("claude");
        let dir = rig.root.join("qontinui-identity-a");
        let a = shim_dir(
            &rig,
            "qontinui-identity-a",
            &render_identity(IDENTITY_SHIM_CMD, "claude", &dir),
            "claude",
        );
        let path = [s(&a), s(&rig.real)];
        let cases: &[(&str, Expect)] = &[
            // No non-session classifier here: the info flags are pinned, as
            // on main (the exe and bash shims pass them through).
            ("--version", Pinned),
            ("-v", Pinned),
            ("-V", Pinned),
            ("--help", Pinned),
            ("-h", Pinned),
            ("\"\" --version", Pinned),
            ("--model opus -v", Pinned),
            ("--name -- -v", Pinned),
            ("--add-dir a -v", Pinned),
            // A session choice wins, as on main: the :passthrough dispatch.
            ("--resume abc --help", UserChose),
            ("-- --help", AfterTerminator),
            ("-p hi", Pinned),
            // A management subcommand is pinned too, as on main.
            ("mcp list", Pinned),
            ("project purge", Pinned),
            ("agents", Pinned),
            // cmd splits on `,;=`, so a cmd classifier read these prompts as
            // `install` / `stop` / `-h` / `--version` and unpinned them.
            ("install, then run the tests", Pinned),
            ("stop; summarize the logs", Pinned),
            ("fix,-h", Pinned),
            ("x=--version", Pinned),
            ("--name a=-h", Pinned),
            ("-p;-h", Pinned),
            // A required-value option's value (review A4).
            ("--prefill -h", Pinned),
            ("--prefill -c", Pinned),
            ("--prefill-b64 -h", Pinned),
            ("--deep-link-cwd-b64 -c", Pinned),
            // Quotes. The scan walks the raw line and toggles on EVERY quote,
            // while CRT reads a doubled quote inside a quoted run as a literal
            // quote: `"""--continue"` is the CRT prompt `"--continue` and
            // `"""--model" -c` a prompt then -c. Known residual of that walk
            // (its doc names CMD_SPLIT_RESIDUAL_CASES): the first and third
            // rows read a choice CRT does not see (the pane runs unpinned),
            // and the fourth misses CRT's real -c (pinned beside it).
            ("\"\"\"--continue\"", UserChose),
            ("resume\"\"\"\"", Pinned),
            ("hi \"\"\"-c\"", UserChose),
            ("\"\"\"--model\" -c", Pinned),
            ("--model \"\"\"-c\"", Pinned),
            ("\"--resume\" abc", UserChose),
            ("\"--continue\"", UserChose),
            ("\"\" -c", UserChose),
            // A bare `resume` is a prompt (review r14 A3): Claude Code 2.1.334
            // has no `resume` command, so every spelling of it is pinned.
            ("resume", Pinned),
            ("\"\"resume", Pinned),
            ("r\"\"esume", Pinned),
            ("resume\"\"", Pinned),
            // The .cmd fallback pins every run, these included.
            ("import codex", Pinned),
            ("plugin eval init", Pinned),
            ("fix the mcp server", Pinned),
            ("-p mcp", Pinned),
            ("--model mcp", Pinned),
            // Exact case, as Claude Code's own lookup.
            ("MCP list", Pinned),
            ("Update the README", Pinned),
            ("--VERSION", Pinned),
            // An option's VALUE is never the flag.
            ("--model -v", Pinned),
            ("--model -V", Pinned),
            ("--name -h hi", Pinned),
            ("\"fix the -h flag\"", Pinned),
            ("\"write a > out.txt\"", Pinned),
            ("\"fix a&echo INJECTED\" more", Pinned),
            ("\"fix a&type nul>INJECTED\" more", Pinned),
            ("\"mcp & echo INJECTED\"", Pinned),
            ("C:\\\"Program Files\"\\x", Swallowed),
            ("C:\\\"a&echo INJECTED\"\\x", Swallowed),
            ("C:\\\"a&type nul>INJECTED&rem \"\\x", Swallowed),
            ("\"a<b\"", Pinned),
            // Known limitation, as on main: delayed expansion strips the `!`.
            ("\"fix it!\"", Pinned),
            ("\"fix it!\" --help", Pinned),
            // A quoted `)` is text.
            ("\"fix the bug (see issue 12)\"", Pinned),
            ("\"--version a)\"", Pinned),
        ];
        for &(argline, expect) in cases {
            let out = run_line(&rig, &format!("call claude {argline}"), &path);
            let rec = recorded(&rig)
                .unwrap_or_else(|| panic!("{argline}: the real claude never ran: {out}"));
            assert_nothing_ran(&rig, argline, &out);
            assert_eq!(run_count(&rig), 1, "{argline}: ran more than once: {out}");
            assert!(out.contains("RC=7"), "{argline}: exit code lost: {out}");
            let ran = &rec.text;
            match expect {
                Pinned => assert!(has_pin(&rec.argv), "{argline}: not pinned: {:?}", rec.argv),
                UserChose => {
                    assert!(!rec.raw.contains("--session-id"), "{argline}: {ran}");
                }
                AfterTerminator => {
                    let dd = rec.argv.iter().position(|a| a == "--");
                    let sid = rec.argv.iter().position(|a| a == "--session-id");
                    assert!(
                        matches!((dd, sid), (Some(d), Some(s)) if d < s),
                        "{argline}: the pin no longer follows the user's `--`; update the row: {:?}",
                        rec.argv
                    );
                    assert!(!has_pin(&rec.argv), "{argline}: {:?}", rec.argv);
                }
                Swallowed => {
                    assert!(
                        rec.raw.contains(&format!("--session-id {PIN}")),
                        "{argline}: the shim did not append the pin: {ran}"
                    );
                    assert!(
                        !rec.argv.iter().any(|a| a == "--session-id"),
                        "{argline}: now pinned as its own argv entry; update the row: {:?}",
                        rec.argv
                    );
                }
            }
            if argline.contains('!') {
                assert!(
                    rec.argv.iter().any(|a| a == "fix it"),
                    "{argline}: `!` no longer stripped (a dispatch with delayed \
                     expansion off hands the tool text the scan never read): {:?}",
                    rec.argv
                );
            }
        }
        // The exact argv of the quoted parenthesis row and the split prompts.
        for (argline, want) in [
            (
                "\"fix the bug (see issue 12)\"",
                &["fix the bug (see issue 12)", "--session-id", PIN][..],
            ),
            (
                "install, then run the tests",
                &[
                    "install,",
                    "then",
                    "run",
                    "the",
                    "tests",
                    "--session-id",
                    PIN,
                ],
            ),
        ] {
            let out = run_line(&rig, &format!("call claude {argline}"), &path);
            let rec = recorded(&rig)
                .unwrap_or_else(|| panic!("{argline}: the real claude never ran: {out}"));
            assert_eq!(rec.argv, want, "{argline}: {out}");
        }
        // An unquoted `)` would close the dispatch's block early (main
        // aborted there too, at the `--session-id` written after it): the
        // operator check refuses it first, exit 255, nothing run.
        for argline in [
            "fix the bug (see issue 12)",
            "\"fix it!\" (see 12)",
            "--version a)",
            "-h fix the bug (see issue 12)",
            "mcp add srv -- python -c print(1)",
        ] {
            // Through `call` the refusal returns to the driver, which prints
            // its exit code (the old guard's syntax error ended the driver).
            let out = run_line(&rig, &format!("call claude {argline}"), &path);
            assert!(out.contains("RC=255"), "{argline}: {out}");
            assert_eq!(run_count(&rig), 0, "{argline}: {out}");
            assert_nothing_ran(&rig, argline, &out);
        }
        // On the :passthrough block (a session the user chose, or a nested
        // run) main let the early `)` close the dispatch's `if` arm: the real
        // tool ran with the text before it, and the `else` arm's
        // `call %TOOL% %*` then re-entered the shim by name until cmd's
        // nesting limit (~333 runs, exit 255; review 16 A2). The operator
        // check refuses the `)` first, ahead of the recursion guard.
        for (argline, env) in [
            ("--resume abc x)", &[][..]),
            ("-c thanks :)", &[][..]),
            (
                "--resume abc x)",
                &[("QONTINUI_INSTALL_INTERCEPT_GUARD", "1")][..],
            ),
        ] {
            let (out, _) = run_line_full(&rig, &format!("call claude {argline}"), &path, env);
            assert!(out.contains("RC=255"), "{argline} {env:?}: {out}");
            assert_eq!(run_count(&rig), 0, "{argline} {env:?}: {out}");
            assert_nothing_ran(&rig, argline, &out);
        }
        // Caret-escaped and unquoted: the driver's own parse consumes the
        // caret (no CALL to double it), so %* carries a bare operator, the
        // shape a CreateProcess of the .cmd gives. The operator check
        // refuses them (exit 255), as 83475abb6's `[%1]` walk aborted; main ran
        // these through `call ... %*` (a5323cf6f). They must never run or
        // redirect, with or without the recursion guard set.
        for argline in [
            "hi a^&echo INJECTED",
            "a^&echo INJECTED",
            "a^&type nul^>INJECTED",
            "a^>out.txt",
            "a^|echo INJECTED",
            "\"a\"^&echo INJECTED",
            "--version a^&echo INJECTED",
        ] {
            for env in [&[][..], &[("QONTINUI_INSTALL_INTERCEPT_GUARD", "1")][..]] {
                let (out, code) = run_line_full(&rig, &format!("claude {argline}"), &path, env);
                assert_eq!(code, Some(255), "{argline} {env:?}: {out}");
                assert_eq!(run_count(&rig), 0, "{argline} {env:?}: {out}");
                assert_nothing_ran(&rig, argline, &out);
                assert!(
                    !rig.cwd.join("out.txt").exists(),
                    "{argline}: redirected: {out}"
                );
            }
        }
        // An operator inside quotes is text, and runs as text.
        for argline in ["\"a & b\" c", "\"x | y\"", "\"fix (see 12)\""] {
            let out = run_line(&rig, &format!("claude {argline}"), &path);
            let rec = recorded(&rig).unwrap_or_else(|| panic!("{argline}: never ran: {out}"));
            assert!(has_pin(&rec.argv), "{argline}: {:?}", rec.argv);
            assert_nothing_ran(&rig, argline, &out);
        }
        // An ODD number of quotes runs, as on main (the `[%1]` guard of
        // review 17 aborted it): the open quote takes the rest of the
        // dispatch line, operators included, as text. A choice before it is
        // read, so that run is not pinned; otherwise the pin is appended
        // inside the open quote and folds into the last argument (Claude Code
        // reads it as prompt text, as on main).
        for (argline, chose) in [
            ("--resume abc \"x", true),
            ("-c \"x", true),
            ("--version \"x", false),
            ("what is a 5\" pipe", false),
            ("say \"hi & type nul>INJECTED", false),
        ] {
            let out = run_line(&rig, &format!("call claude {argline}"), &path);
            let rec = recorded(&rig).unwrap_or_else(|| panic!("{argline}: never ran: {out}"));
            assert_eq!(run_count(&rig), 1, "{argline}: {out}");
            assert_nothing_ran(&rig, argline, &out);
            if chose {
                assert!(!rec.raw.contains("--session-id"), "{argline}: {}", rec.text);
            } else {
                assert!(
                    rec.raw.contains(&format!("--session-id {PIN}")),
                    "{argline}: {}",
                    rec.text
                );
            }
        }
        // A caret outside quotes is refused, so the walk never has to model
        // a caret-escaped quote, which the dispatch does not read as a
        // quote. Review 18 A1: the `[%1]` guard's own IF ran `md` for this
        // argument (main passed it to the tool); now it is refused.
        for argline in [
            "a^^\"b c\"",
            "^^\"x] NEQ [y] md INJECTED ^\"",
            "^^\"x] NEQ [y] md INJECTED ^\" -c",
        ] {
            for env in [&[][..], &[("QONTINUI_INSTALL_INTERCEPT_GUARD", "1")][..]] {
                for p in [&path[..], &path[..1]] {
                    let (out, code) = run_line_full(&rig, &format!("claude {argline}"), p, env);
                    // Nested with no real tool on PATH, the resolver exits 127
                    // before anything parses the arguments; otherwise the
                    // operator check refuses with 255.
                    let want = if !env.is_empty() && p.len() == 1 {
                        127
                    } else {
                        255
                    };
                    assert_eq!(code, Some(want), "{argline} {env:?}: {out}");
                    assert_eq!(run_count(&rig), 0, "{argline} {env:?}: {out}");
                    assert_nothing_ran(&rig, argline, &out);
                }
            }
        }
    }

    /// Carets, `!` and `/?` typed at a prompt: the driver names the shim
    /// without `call`, so %* carries what a CreateProcess of the .cmd gives.
    /// - an unquoted operator after the driver's parse (`a^&echo X`) is
    ///   refused before the dispatch can run it (the raw-argv scan alone let
    ///   `call ... %*` run it, a5323cf6f);
    /// - an unquoted caret is refused too (`-c^^`, `^^ hi`): 83475abb6 and
    ///   main pinned `-c^` beside the choice, and a lone caret let an
    ///   operator after it run (review 16 A1's residual, now closed);
    /// - the injection inputs of review rounds 10 and 11 (a caret-ended quote
    ///   pair, `/? ^& ...`, the `"%~1"==""` look-ahead's `-c !"=="" ...!`, a
    ///   partly-quoted `C:\"a&...`) create nothing and print nothing;
    /// - review round 12: the inputs a dispatch with delayed expansion off or
    ///   with goto-chosen bare lines handled differently from main. Each now
    ///   has main's measured outcome: `!` pairs are stripped from what is
    ///   dispatched exactly as the scan read them (`! --resume abc !` reaches
    ///   the tool as nothing but the pin, the choice swallowed with the
    ///   pair), and an unescaped `)` after a scan-ending `!` aborts the batch with
    ///   nothing run, info flags included (they take the pinned dispatch);
    /// - review A1: an operator GROUP after a scan-ending `!` / `^^` / `!x!`
    ///   behind an info flag aborts too (a second, non-session dispatch route
    ///   ran it); with an escaped `)` before the group main's pinned block
    ///   ran it, and the operator check now refuses the `)` (review 16);
    /// - the raw-argv scan reads past a `!`-only token, so a later choice is
    ///   seen and the run is not pinned (83475abb6's `[%1]` walk stopped
    ///   there and pinned beside it). The operator check reads the capture
    ///   with delayed expansion off, so a `!` pair cannot hide an operator
    ///   (main ran the paren-free form, review 16 A1);
    /// - an unquoted caret-escaped quote puts cmd's parse out of step with
    ///   how it split the arguments (`hi ^^"=="" type nul>X&rem "` created X
    ///   on 83475abb6 and main); its caret is refused.
    #[test]
    fn identity_cmd_reads_caret_and_bang_arguments_without_running_them() {
        let rig = rig("claude");
        let dir = rig.root.join("qontinui-identity-a");
        let a = shim_dir(
            &rig,
            "qontinui-identity-a",
            &render_identity(IDENTITY_SHIM_CMD, "claude", &dir),
            "claude",
        );
        let path = [s(&a), s(&rig.real)];
        // (argline, pinned): the real tool runs once and nothing else runs.
        let mut pin_changed = Vec::new();
        for (argline, pinned) in [
            // The raw-argv scan reads past a lone `!` (the `[%1]` walk of
            // 83475abb6 stopped there and pinned beside the choice): the
            // choice is read, and the run is not pinned.
            ("! --resume abc", false),
            // Round 11 A1: the quoted `%~1` look-ahead ran this text.
            (r#"-c !"=="" type nul>INJECTED&rem "!"#, false),
            (r#"-c !"=="" echo INJECTED&rem "!"#, false),
            (r#"!"=="" type nul>INJECTED&rem "! hi"#, true),
            // `set "TOK=%~1"` ran the text after the `&` (main created it).
            (r#"C:\"a&type nul>INJECTED&rem "\x"#, false),
            // Round 12 A2: as on main, the `!` pairs take the choice with them.
            ("! --resume abc !", true),
            ("fix it !! --continue !!", true),
            ("--name=! --resume --name=! abc", true),
        ] {
            let out = run_line(&rig, &format!("claude {argline}"), &path);
            let rec = recorded(&rig)
                .unwrap_or_else(|| panic!("{argline}: the real claude never ran: {out}"));
            assert_nothing_ran(&rig, argline, &out);
            assert_eq!(run_count(&rig), 1, "{argline}: ran more than once: {out}");
            if has_pin(&rec.argv) != pinned {
                pin_changed.push(format!("{argline}: pinned={} ({})", !pinned, rec.text));
            }
        }
        assert!(
            pin_changed.is_empty(),
            "pin changed; update the rows:\n{}",
            pin_changed.join("\n")
        );
        // Round 12 A2, the exact argv main gives: the text between two `!`
        // is gone, the user's choice with it, in the scan and the dispatch.
        for (argline, want) in [
            ("! --resume abc !", &["--session-id", PIN][..]),
            (
                "fix it !! --continue !!",
                &["fix", "it", "--session-id", PIN],
            ),
            (
                "--name=! --resume --name=! abc",
                &["--name=", "abc", "--session-id", PIN],
            ),
            (r#"-c !"=="" echo INJECTED&rem "!"#, &["-c"]),
        ] {
            let out = run_line(&rig, &format!("claude {argline}"), &path);
            let rec = recorded(&rig).unwrap_or_else(|| panic!("{argline}: never ran: {out}"));
            assert_eq!(rec.argv, want, "{argline}: {}", rec.text);
        }
        // Round 12 A3: an operator after a scan-ending `!` and a later
        // unquoted `)`. Main aborts each (exit 255, nothing run), behind an
        // info flag (`--version`, `--help`) as well, and with no real tool on
        // PATH (the by-name arm) as well.
        // Review A1: an operator GROUP after a scan-ending `!`, `^^` or `!x!`
        // behind an info flag. The removed non-session dispatch RAN the first
        // one (`claude --version ! a^&(echo PWNED` echoed PWNED); main's
        // pinned block aborts every one, measured against main's template
        // and this one with and without a real tool on PATH.
        // Review 16 A1: the paren-free forms. Main ran them (it parses no
        // argument before the dispatch), and so did the first operator guard
        // of this change, whose `[%1]` read `[]` for a `!`, `!!` or `!x!`
        // token and ended its walk there. The operator check reads the
        // capture with delayed expansion off and refuses them.
        // Every unquoted caret is refused too: the rows 83475abb6 pinned
        // beside a choice it could not read (`-c^`), and review 16 A1's
        // residual, where a lone caret let the operator after it run.
        let bare = [s(&a)];
        for argline in [
            "fix it !! ^& type nul^>INJECTED",
            "! a^&type nul^>INJECTED",
            "!x! a^&type nul^>INJECTED",
            "--version ! a^&type nul^>INJECTED",
            "-c ! ^& type nul^>INJECTED",
            // An ESCAPED `)` before the group: main closed the pinned
            // block's `if` arm early and ran the group as a command of its
            // own; the operator check refuses the bare `)`.
            "fix ! a^) ^& (echo INJECTED",
            "fix it !! ^& echo INJECTED (twice)",
            "! a^|ver^>INJECTED )",
            "--version ! a^|ver^>INJECTED )",
            "! a^|ver^>INJECTED ) -c",
            "--help ! a^&ver^>INJECTED )",
            "--version ! a) else (echo INJECTED",
            "--version ! a^&(echo INJECTED",
            "-h ^^ a^&(type nul^>INJECTED",
            "--help !x! a^&(echo INJECTED)",
            "--version ! a ^&^& (type nul^>INJECTED)",
            "-c^^",
            "--resume^^ abc",
            "^^ hi",
            "^^ --resume abc",
            "^^ mcp list",
            "^^^^ mcp list",
            "--version ! a^^",
            r#"x"=="x" echo y&type nul>INJECTED&rem "^^"#,
            "^^ a^&type nul^>INJECTED",
            "fix,^^,a^&echo INJECTED",
        ] {
            for p in [&path[..], &bare[..]] {
                let (out, code) = run_line_full(&rig, &format!("claude {argline}"), p, &[]);
                assert_eq!(code, Some(255), "{argline}: {out}");
                assert_eq!(run_count(&rig), 0, "{argline}: {out}");
                assert_nothing_ran(&rig, argline, &out);
            }
        }
        // `/? ^& ...` aborts before anything runs. `/?` alone reaches the
        // tool, pinned: the dispatch is no CALL (review 21 A1), so CALL's own
        // help (main printed it and exited 0) no longer takes it.
        let out = run_line(&rig, "claude /? ^& type nul^>INJECTED ^& rem", &path);
        assert_nothing_ran(&rig, "/? ^& ...", &out);
        assert_eq!(run_count(&rig), 0, "/? ^& ...: {out}");
        let (out, code) = run_line_full(&rig, "claude /?", &path, &[]);
        assert_eq!(code, Some(7), "claude /?: {out}");
        assert_nothing_ran(&rig, "/?", &out);
        assert_eq!(run_count(&rig), 1, "claude /?: {out}");
        let rec = recorded(&rig).unwrap_or_else(|| panic!("claude /?: never ran: {out}"));
        assert_eq!(rec.argv, ["/?", "--session-id", PIN], "{}", rec.text);
        // An unquoted caret-escaped quote puts cmd's parse out of step with
        // how it split the arguments (round 11 A2): main and 83475abb6 ran
        // the text after it. Its caret is refused (exit 255).
        for argline in [
            r#"hi ^^"=="" type nul>INJECTED&rem ""#,
            r#"^^"=="" type nul>INJECTED&rem " hi"#,
        ] {
            let (out, code) = run_line_full(&rig, &format!("claude {argline}"), &path, &[]);
            assert_eq!(code, Some(255), "{argline}: {out}");
            assert_eq!(run_count(&rig), 0, "{argline}: {out}");
            assert_nothing_ran(&rig, argline, &out);
        }
    }

    /// Review 19: input that the argument capture used to read differently
    /// from the dispatch, typed at a prompt (UTF-16, no driver .bat).
    /// A1: the capture is FOR-substituted, so `%~$NAME:a` cut a quote or the
    /// operator itself out of it, and the payload ran on every code page.
    /// A2: the capture was written in the console code page, whose best-fit
    /// turned a fullwidth or typographic quote, or a combining diaeresis,
    /// into a `"` the check toggled on (cp437, cp850, cp1252). Both are
    /// refused (exit 255, nothing run), behind the recursion guard and a
    /// chosen session too. A3: the same best-fit refused ordinary non-ASCII
    /// prompts and read a fullwidth hyphen as `-c`; they run, pinned.
    #[test]
    fn identity_cmd_refuses_input_its_capture_reads_differently() {
        let rig = rig("claude");
        let dir = rig.root.join("qontinui-identity-a");
        let a = shim_dir(
            &rig,
            "qontinui-identity-a",
            &render_identity(IDENTITY_SHIM_CMD, "claude", &dir),
            "claude",
        );
        let path = [s(&a), s(&rig.real)];
        for argline in [
            r#""x %~$":a ^& type nul^>INJECTED"#,
            "x%~$^&type nul^>INJECTED^&rem :a",
            "x%~$^&type nul^>INJECTED^&rem :b",
            "--resume abc x%~$^&type nul^>INJECTED^&rem :a",
            "\u{ff02} ^& type nul^>INJECTED",
            "\u{201c} ^& type nul^>INJECTED",
            "\u{201d} ^& type nul^>INJECTED",
            "u\u{308}ber ^& type nul^>INJECTED",
            "\u{ff02}x^&type nul^>INJECTED",
            "-c \u{ff02} ^& type nul^>INJECTED",
        ] {
            for guard in [&[][..], &[("QONTINUI_INSTALL_INTERCEPT_GUARD", "1")][..]] {
                let (out, code) = run_typed(&rig, &format!("claude {argline}"), &path, guard);
                assert_eq!(code, Some(255), "{argline} {guard:?}: {out}");
                assert_eq!(run_count(&rig), 0, "{argline} {guard:?}: {out}");
                assert_nothing_ran(&rig, argline, &out);
            }
        }
        for argline in [
            "hello \u{ff09}",
            "hello \u{ff06} world",
            "u\u{308}ber \"a & b\"",
            "\u{ff0d}c hello",
        ] {
            let (out, code) = run_typed(&rig, &format!("claude {argline}"), &path, &[]);
            assert_eq!(run_count(&rig), 1, "{argline}: {out}");
            assert_nothing_ran(&rig, argline, &out);
            let rec = recorded(&rig).unwrap_or_else(|| panic!("{argline}: never ran: {out}"));
            assert!(
                rec.argv
                    .windows(2)
                    .any(|w| w[0] == "--session-id" && w[1] == PIN),
                "{argline}: not pinned: {}",
                rec.text
            );
            assert_ne!(code, Some(255), "{argline}: {out}");
        }
    }

    /// A `claude` started inside a Claude Code session runs with its own argv
    /// (plan `2026-11-06-nested-claude-rebinds-its-parent-pane`): no pin, no
    /// settings (not even one a parent left in the shim's own variables), no
    /// policy marker. Without a marker the same launch is pinned.
    #[test]
    fn identity_cmd_nested_launch_is_a_passthrough() {
        let rig = rig("claude");
        let dir = rig.root.join("qontinui-identity-a");
        let a = shim_dir(
            &rig,
            "qontinui-identity-a",
            &render_identity(IDENTITY_SHIM_CMD, "claude", &dir),
            "claude",
        );
        let path = [s(&a), s(&rig.real)];
        let out = run_line(&rig, "call claude -p x", &path);
        let rec = recorded(&rig).unwrap_or_else(|| panic!("never ran: {out}"));
        assert!(has_pin(&rec.argv), "{}", rec.text);
        for extra in [
            &[
                ("QONTINUI_INSTALL_INTERCEPT_GUARD", "1"),
                ("SETTINGS_ARGS", "--settings leaked"),
                ("MCPCFG_ARGS", "--mcp-config leaked"),
            ][..],
            &[("CLAUDECODE", "1")][..],
            &[("CLAUDE_CODE_CHILD_SESSION", "1")][..],
            &[("CLAUDECODE", "1"), ("CLAUDE_CODE_CHILD_SESSION", "1")][..],
        ] {
            for args in [&["-p", "x"][..], &["--session-id", "own", "-p", "x"][..]] {
                let line = format!("call claude {}", args.join(" "));
                let out = run_line_env(&rig, &line, &path, extra);
                let rec = recorded(&rig).unwrap_or_else(|| panic!("{extra:?}: never ran: {out}"));
                assert_eq!(rec.argv, args, "{extra:?}: {}", rec.text);
                assert_eq!(rec.sha, "SHA=[]", "{extra:?}: {}", rec.text);
                assert_eq!(run_count(&rig), 1, "{extra:?}: {out}");
            }
        }
    }

    /// The dispatch is parsed ONCE, as the capture the operator check walks
    /// was (review 21 A1). Through `call "%REAL%" %* ...` CALL parsed it a
    /// second time and expanded `%` again, so `%"%` pairs that quoted an
    /// operator for the check were gone by then: typed
    /// `claude %"%^"%"%&md INJECTED` passed the check and ran
    /// `md INJECTED --session-id <pin>`. Every `%` shape below now reaches the
    /// tool as typed (the record is the argument text plus the shim's own
    /// tail) and nothing else runs, on the pinned and the guarded
    /// passthrough dispatch. A `%` in an ordinary prompt survives too, where
    /// CALL ate it (`"50% done"` reached the tool as `"50 done"`). A prompt
    /// holding `%a` or `%b` is refused (exit 255, nothing run): the capture
    /// is taken under those two FOR variables (review 19 A1), so its two
    /// copies differ. Rows are typed at a prompt, so a `%NAME%` the typing
    /// cmd knows is expanded before the shim sees it; the rows use names
    /// no environment defines.
    #[test]
    fn identity_cmd_dispatch_never_reexpands_percent() {
        let rig = rig("claude");
        let dir = rig.root.join("qontinui-identity-a");
        let a = shim_dir(
            &rig,
            "qontinui-identity-a",
            &render_identity(IDENTITY_SHIM_CMD, "claude", &dir),
            "claude",
        );
        let path = [s(&a), s(&rig.real)];
        let rows = [
            r#"%"%^"%"%&md INJECTED"#,
            r#"%"%^"%"%&md INJECTED --resume abc"#,
            r#"%"% & md INJECTED"#,
            r#"%"%"%"%&md INJECTED"#,
            r#"%%"%%^"%%"%%&md INJECTED"#,
            r#"%~"%^"%"%&md INJECTED"#,
            r#"%~$PATH:"%^"%"%&md INJECTED"#,
            r#"%QX_UNSET_21%"^"%"%&md INJECTED"#,
            r#""%"%"&md INJECTED""#,
            r#"%"&md INJECTED&"%"#,
            r#"%* hi"#,
            r#"%~dp0 %0 %1"#,
            r#"%%x"#,
            r#""50% done""#,
            r#"50% done"#,
            r#"100%"#,
            r#""%QX_UNSET_21%""#,
        ];
        for argline in rows {
            let line = format!("claude {argline}");
            // Pinned: the argument text, then `   --session-id <pin>`.
            let (out, code) = run_typed(&rig, &line, &path, &[]);
            assert_eq!(code, Some(7), "{argline}: {out}");
            assert_eq!(run_count(&rig), 1, "{argline}: {out}");
            assert_nothing_ran(&rig, argline, &out);
            let rec = recorded(&rig).unwrap_or_else(|| panic!("{argline}: never ran: {out}"));
            assert_eq!(
                rec.raw.trim_end(),
                format!("{argline}   --session-id {PIN}"),
                "{argline}: {}",
                rec.text
            );
            // An odd number of quotes leaves the C runtime inside a quote at
            // the end of the argument text, so it folds the appended pin
            // into the last argument (the `Swallowed` shape, as for any
            // odd-quote prompt on main); with an even count the pin is its
            // own two argv entries.
            let even_quotes = argline.matches('"').count() % 2 == 0;
            assert_eq!(has_pin(&rec.argv), even_quotes, "{argline}: {}", rec.text);
            // The recursion guard's passthrough: the same text, no pin.
            let guard = [("QONTINUI_INSTALL_INTERCEPT_GUARD", "1")];
            let (out, code) = run_typed(&rig, &line, &path, &guard);
            assert_eq!(code, Some(7), "{argline} (guard): {out}");
            assert_eq!(run_count(&rig), 1, "{argline} (guard): {out}");
            assert_nothing_ran(&rig, argline, &out);
            let rec =
                recorded(&rig).unwrap_or_else(|| panic!("{argline} (guard): never ran: {out}"));
            assert_eq!(
                rec.raw.trim_end(),
                argline,
                "{argline} (guard): {}",
                rec.text
            );
        }
        // Ordinary `%` prompts keep their argv exactly.
        for (argline, want) in [
            (r#""50% done""#, &["50% done"][..]),
            ("100%", &["100%"]),
            ("50% done", &["50%", "done"]),
        ] {
            let (out, _) = run_typed(&rig, &format!("claude {argline}"), &path, &[]);
            let rec = recorded(&rig).unwrap_or_else(|| panic!("{argline}: never ran: {out}"));
            let mut full: Vec<&str> = want.to_vec();
            full.extend(["--session-id", PIN]);
            assert_eq!(rec.argv, full, "{argline}: {}", rec.text);
        }
        // `%a` / `%b` in an argument: the two captures differ, refused.
        for argline in ["a%QX_UNSET_21%b", "50%a done", "x %b"] {
            let (out, code) = run_typed(&rig, &format!("claude {argline}"), &path, &[]);
            assert_eq!(code, Some(255), "{argline}: {out}");
            assert_eq!(run_count(&rig), 0, "{argline}: {out}");
            assert_nothing_ran(&rig, argline, &out);
        }
    }

    /// A capture written in one code page and read in another is REFUSED
    /// (review 20 A1). The code page belongs to the console, so a second shim
    /// in it restoring its own can land between this run's UTF-8 capture and
    /// the read; checking such a read strictly is not enough on a double-byte
    /// code page, where the UTF-8 bytes of U+00C1 (C3 81) and the pipe after
    /// it (7C) decode in 932 as two characters, `81 7C` being ONE double-byte
    /// character, so no pipe is seen while the dispatch runs it. The interleaving is simulated by a
    /// copy of the template that switches the console between the capture
    /// and the read, as the review measured it (p10); every run, operator or
    /// not, is refused with nothing run, and the code page is restored.
    #[test]
    fn identity_cmd_refuses_a_capture_read_in_another_code_page() {
        let rig = rig("claude");
        const CAPTURED: &str = ") >\"%ARGV_DIR%\\argv2.txt\"\r\n@echo off\r\n";
        assert_eq!(
            IDENTITY_SHIM_CMD.matches(CAPTURED).count(),
            1,
            "the second capture's write"
        );
        for (cp, argline) in [
            ("932", "\u{c1}^|md INJECTED"),
            ("932", "x\u{c1}^|md INJECTED"),
            ("932", "-p hi"),
            ("437", "-p hi"),
        ] {
            let name = format!("qontinui-identity-cp{cp}");
            let dir = rig.root.join(&name);
            let raced =
                IDENTITY_SHIM_CMD.replace(CAPTURED, &format!("{CAPTURED}{CHCP} {cp} >nul\r\n"));
            let a = shim_dir(
                &rig,
                &name,
                &render_identity(&raced, "claude", &dir),
                "claude",
            );
            let path = [s(&a), s(&rig.real)];
            let line = format!("claude {argline}");
            let (out, code) = run_typed(&rig, &line, &path, &[]);
            assert_eq!(code, Some(255), "{cp} {argline}: {out}");
            assert_eq!(run_count(&rig), 0, "{cp} {argline}: {out}");
            assert_nothing_ran(&rig, argline, &out);
            assert!(
                out.contains("code page changed"),
                "{cp} {argline}: the refusal names its reason: {out}"
            );
        }
        // The template itself, unraced, refuses the pipe as an operator and
        // runs an operator-free U+00C1 prompt pinned.
        let dir = rig.root.join("qontinui-identity-a");
        let a = shim_dir(
            &rig,
            "qontinui-identity-a",
            &render_identity(IDENTITY_SHIM_CMD, "claude", &dir),
            "claude",
        );
        let path = [s(&a), s(&rig.real)];
        let (out, code) = run_typed(&rig, "claude \u{c1}^|md INJECTED", &path, &[]);
        assert_eq!(code, Some(255), "{out}");
        assert!(out.contains("unquoted"), "{out}");
        assert_nothing_ran(&rig, "pipe", &out);
        let (out, _) = run_typed(&rig, "claude -p \u{c1}", &path, &[]);
        let rec = recorded(&rig).unwrap_or_else(|| panic!("never ran: {out}"));
        assert_eq!(
            rec.argv,
            ["-p", "\u{c1}", "--session-id", PIN],
            "{}",
            rec.text
        );
    }

    /// chcp is run by its full path (review 20 A2): by bare name cmd looks in
    /// the current directory first (unless `NoDefaultCurrentDirectoryInExePath`
    /// is set, which this test clears), so a `chcp.bat` or `chcp.cmd` there
    /// ran inside the shim. Every live chcp in the template is the full path.
    #[test]
    fn identity_cmd_never_runs_a_chcp_from_the_working_directory() {
        for line in IDENTITY_SHIM_CMD.lines() {
            let live = line.trim_start();
            if live.to_ascii_lowercase().starts_with("rem") {
                continue;
            }
            let lower = live.to_ascii_lowercase();
            assert_eq!(
                lower.matches("chcp").count(),
                lower.matches(r"%systemroot%\system32\chcp.com").count(),
                "a chcp not named by its full path: {line}"
            );
        }
        let rig = rig("claude");
        let dir = rig.root.join("qontinui-identity-a");
        let a = shim_dir(
            &rig,
            "qontinui-identity-a",
            &render_identity(IDENTITY_SHIM_CMD, "claude", &dir),
            "claude",
        );
        let path = [s(&a), s(&rig.real)];
        let planted = rig.root.join("planted");
        std::fs::create_dir_all(&planted).unwrap();
        let hijack = rig.root.join("hijacked.txt");
        for ext in ["bat", "cmd"] {
            std::fs::write(
                planted.join(format!("chcp.{ext}")),
                format!("@type nul>\"{}\"\r\n", hijack.display()),
            )
            .unwrap();
        }
        let line = format!(
            "copy /y \"{}\\chcp.*\" . >nul & claude -p hi",
            planted.display()
        );
        let (out, _) = run_typed(
            &rig,
            &line,
            &path,
            &[("NoDefaultCurrentDirectoryInExePath", "")],
        );
        let mut planted_here: Vec<_> = std::fs::read_dir(&rig.cwd)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        planted_here.sort();
        assert_eq!(planted_here, ["chcp.bat", "chcp.cmd"], "{out}");
        assert!(!hijack.exists(), "a chcp from the working dir ran: {out}");
        assert_eq!(run_count(&rig), 1, "{out}");
        let rec = recorded(&rig).unwrap_or_else(|| panic!("never ran: {out}"));
        assert!(has_pin(&rec.argv), "{}", rec.text);
    }

    /// Deny the "create folders" right on `dir` to everyone, so it exists and
    /// is listable but `md` in it fails, and lift the deny again on drop.
    struct NoMd(PathBuf);

    impl NoMd {
        /// `None` when the OS does not enforce the deny for this process (some
        /// CI runners run as a principal the deny does not bind): the caller
        /// skips rather than asserting on a refusal that cannot be arranged.
        fn new(dir: &Path) -> Option<Self> {
            std::fs::create_dir_all(dir).unwrap();
            let mut cmd = Command::new("icacls");
            cmd.arg(dir).args(["/deny", "*S-1-1-0:(AD)"]);
            let out =
                crate::process_helpers::output_with_timeout(cmd, BUDGET).expect("icacls runs");
            assert!(out.status.success(), "icacls /deny {dir:?}");
            // Built before the probe so Drop lifts the deny on every path.
            let guard = Self(dir.to_path_buf());
            let probe = dir.join("probe");
            if std::fs::create_dir(&probe).is_ok() {
                let _ = std::fs::remove_dir(&probe);
                eprintln!("SKIP: the deny took no effect on {dir:?}");
                return None;
            }
            Some(guard)
        }
    }

    impl Drop for NoMd {
        fn drop(&mut self) {
            let mut cmd = Command::new("icacls");
            cmd.arg(&self.0).args(["/remove:d", "*S-1-1-0"]);
            let _ = crate::process_helpers::output_with_timeout(cmd, BUDGET);
        }
    }

    /// The capture dir goes in the first of TEMP, TMP and the shim's own dir
    /// that TAKES the md (review 20 A4): an existing TEMP that refuses it
    /// used to refuse the run without trying TMP, and the message blamed all
    /// three. Each fallback is taken, the capture dir is removed again, and
    /// only when all three refuse is the run refused, with that message.
    #[test]
    fn identity_cmd_captures_in_the_first_writable_of_temp_tmp_and_the_shim_dir() {
        let rig = rig("claude");
        let dir = rig.root.join("qontinui-identity-a");
        let a = shim_dir(
            &rig,
            "qontinui-identity-a",
            &render_identity(IDENTITY_SHIM_CMD, "claude", &dir),
            "claude",
        );
        let path = [s(&a), s(&rig.real)];
        let (Some(denied_temp), Some(denied_tmp)) = (
            NoMd::new(&rig.root.join("temp-denied")),
            NoMd::new(&rig.root.join("tmp-denied")),
        ) else {
            return;
        };
        let tmp_ok = rig.root.join("tmp-ok");
        std::fs::create_dir_all(&tmp_ok).unwrap();
        let (t, d, ok) = (s(&denied_temp.0), s(&denied_tmp.0), s(&tmp_ok));
        for (temp, tmp) in [(&t, &ok), (&t, &d)] {
            let (out, code) = run_typed(
                &rig,
                "claude -p hi",
                &path,
                &[("TEMP", temp.as_str()), ("TMP", tmp.as_str())],
            );
            assert_ne!(code, Some(255), "TEMP={temp} TMP={tmp}: {out}");
            assert_eq!(run_count(&rig), 1, "TEMP={temp} TMP={tmp}: {out}");
            let rec = recorded(&rig).unwrap_or_else(|| panic!("never ran: {out}"));
            assert!(has_pin(&rec.argv), "TEMP={temp} TMP={tmp}: {}", rec.text);
            assert_nothing_ran(&rig, "-p hi", &out);
        }
        assert!(
            std::fs::read_dir(&tmp_ok).unwrap().next().is_none(),
            "the capture dir was left in TMP"
        );
        let leftovers: Vec<_> = std::fs::read_dir(&a)
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .filter(|n| n != "claude.cmd")
            .collect();
        assert!(leftovers.is_empty(), "left in the shim dir: {leftovers:?}");
        // All three refuse the md: the run is refused, and says why.
        let Some(denied_shim) = NoMd::new(&a) else {
            return;
        };
        let (out, code) = run_typed(
            &rig,
            "claude -p hi",
            &path,
            &[("TEMP", t.as_str()), ("TMP", d.as_str())],
        );
        drop(denied_shim);
        assert_eq!(code, Some(255), "{out}");
        assert_eq!(run_count(&rig), 0, "{out}");
        assert!(out.contains("no writable TEMP, TMP or shim dir"), "{out}");
        assert_nothing_ran(&rig, "-p hi", &out);
    }

    fn npm_shim(rig: &Rig, body: impl FnOnce(String) -> String) -> [String; 2] {
        let dir = rig.root.join("qontinui-shim-a");
        let a = shim_dir(
            rig,
            "qontinui-shim-a",
            &body(render(SHIM_CMD, ShimTool::Npm, &dir)),
            "npm",
        );
        [s(&a), s(&rig.real)]
    }

    /// The install shim runs the real tool exactly once with its exit code,
    /// through main's (83475abb6) dispatch: delayed expansion on, so `!` is
    /// stripped from what npm receives exactly as the classify walk read it
    /// (KNOWN LIMITATION, as on main: `"x!y!z"` reaches npm as `xz`). Review
    /// round 12 measured a dispatch with delayed expansion off: the walk read
    /// `npm --message=! install --message=! left-pad` as the verb `left-pad`
    /// and npm then received the install ungated (mutation caught there, in
    /// the gate test). Main's classify walk stays: `%*` inside its `for`
    /// set's parentheses aborts the batch on an unquoted `)` before anything
    /// runs (`run build)` exits 255 with 0 runs, as on main), and on a bare
    /// operator that reached %*.
    #[test]
    fn install_cmd_runs_once_with_the_exit_code() {
        let rig = rig("npm");
        let path = npm_shim(&rig, |b| b);
        for (argline, want) in [
            ("run \"x!y!z\"", &["run", "xz"][..]),
            ("install \"left-pad!\"", &["install", "left-pad"]),
            ("run *.js", &["run", "*.js"]),
        ] {
            let out = run_line(&rig, &format!("call npm {argline}"), &path);
            let rec = recorded(&rig)
                .unwrap_or_else(|| panic!("{argline}: the real npm never ran: {out}"));
            assert_eq!(rec.argv, want, "{argline}: {}", rec.text);
            assert_eq!(run_count(&rig), 1, "{argline}: ran more than once: {out}");
            assert!(out.contains("RC=7"), "{argline}: exit code lost: {out}");
            assert_nothing_ran(&rig, argline, &out);
        }
        // Known limitation, as on main: these abort the batch (exit 255) at
        // the classify `for` set; nothing runs, not even the real tool.
        for argline in [
            "run build)",
            "install a)",
            "run \"x!\" y)",
            "run a^^",
            "install a^^",
        ] {
            let (out, code) = run_line_full(&rig, &format!("npm {argline}"), &path, &[]);
            assert_eq!(code, Some(255), "{argline}: {out}");
            assert_eq!(run_count(&rig), 0, "{argline}: {out}");
            assert_nothing_ran(&rig, argline, &out);
        }
        for argline in ["install a^&type nul^>INJECTED", "run x a^&echo INJECTED"] {
            let out = run_line(&rig, &format!("npm {argline}"), &path);
            assert_nothing_ran(&rig, argline, &out);
            assert_eq!(run_count(&rig), 0, "{argline}: {out}");
        }
    }

    /// Injection inputs of review rounds 10 and 11, typed at a prompt (no
    /// `call`). Main (83475abb6) created the file of the caret-ended quote
    /// rows: `if /I "%VERB%"=="%%V"` parsed the verb's quoted text as
    /// commands. The verb is compared as `!VERB!` now (mutation: back to
    /// `%VERB%`, and `--save x"=="x" ...^^ left-pad` creates its file).
    #[test]
    fn install_cmd_never_runs_argument_text() {
        let rig = rig("npm");
        let path = npm_shim(&rig, |b| b);
        for argline in [
            r#"x"=="x" echo y&type nul>INJECTED&rem "^^"#,
            r#"x"=="x" echo y&type nul>INJECTED&rem "^^^^"#,
            r#""-&type nul>INJECTED&rem " x"=="x" echo "^^"#,
            r#"--save x"=="x" echo y&type nul>INJECTED&rem "^^ left-pad"#,
            r#"C:\"a&type nul>INJECTED"\x install"#,
            r#"!"=="" type nul>INJECTED&rem "! install left-pad"#,
            r#"install x ^^"=="" type nul>INJECTED&rem ""#,
            "/? ^& type nul^>INJECTED ^& rem",
        ] {
            let out = run_line(&rig, &format!("npm {argline}"), &path);
            assert_nothing_ran(&rig, argline, &out);
            assert!(run_count(&rig) <= 1, "{argline}: {out}");
        }
        // As on main: a caret-ended verb runs npm once with its exit code,
        // and `/?` reaches CALL, which prints its own help and exits 0.
        let (out, code) = run_line_full(&rig, "npm install^^ left-pad", &path, &[]);
        let rec = recorded(&rig)
            .unwrap_or_else(|| panic!("install^^ left-pad: the real npm never ran: {out}"));
        assert_eq!(rec.argv, ["install", "left-pad"], "{}", rec.text);
        assert_eq!(run_count(&rig), 1, "install^^ left-pad: {out}");
        assert_eq!(code, Some(7), "install^^ left-pad: exit code lost: {out}");
        let (out, code) = run_line_full(&rig, "npm /?", &path, &[]);
        assert_eq!(code, Some(0), "npm /?: {out}");
        assert_nothing_ran(&rig, "/?", &out);
    }

    /// A gated install is REFUSED: exit 1 and the real tool never runs, even
    /// with `TOOL=npm` in the caller's environment. The block line used to be
    /// `endlocal ^& exit /b 1`; the caret made `& exit /b 1` arguments to
    /// endlocal, so the shim fell through to the dispatch with REAL and TOOL
    /// dropped by that endlocal, and `call %TOOL% %*` ran the blocked install
    /// through the caller's own TOOL (measured on main: 1 run, exit 7). The
    /// verdict is forced by setting MODE/GATE in the rendered copy right
    /// before the decision, so no runner and no QONTINUI_INSTALL_INTERCEPT_PORT
    /// is involved; the override row is the control that the harness sees a
    /// run. Mutation caught: restoring the caret (exit code 0, or a run).
    #[test]
    fn install_cmd_gate_block_never_runs_the_install() {
        const ANCHOR: &str = "rem ---- GATE DECISION (Phase 3)";
        let code_lines = |t: &'static str| {
            t.lines()
                .map(str::trim)
                .filter(|l| !l.starts_with("rem "))
                .collect::<Vec<_>>()
        };
        for t in [SHIM_CMD, IDENTITY_SHIM_CMD] {
            assert!(
                !code_lines(t).iter().any(|l| l.contains("endlocal ^&")),
                "a caret makes `& exit` an argument of endlocal"
            );
        }
        let lines = code_lines(SHIM_CMD);
        let decision = lines
            .iter()
            .position(|l| l.starts_with("if /I \"%MODE%\"==\"gate\""))
            .expect("shim.cmd gate decision");
        assert_eq!(
            lines[decision..].iter().find(|l| l.starts_with("endlocal")),
            Some(&"endlocal & exit /b 1"),
            "the block exits 1 with a bare `&`"
        );

        let rig = rig("npm");
        let path = npm_shim(&rig, |body| {
            assert_eq!(body.matches(ANCHOR).count(), 1, "gate anchor moved");
            body.replace(
                ANCHOR,
                &format!("set \"MODE=gate\"\r\nset \"GATE=escalate\"\r\n{ANCHOR}"),
            )
        });
        let envs: [&[(&str, &str)]; 2] = [&[], &[("TOOL", "npm")]];
        for tool_env in envs {
            let argline = "install left-pad";
            let out = run_line_env(&rig, &format!("call npm {argline}"), &path, tool_env);
            assert!(
                out.contains("predicted RISKY and was blocked"),
                "{argline} {tool_env:?}: the block path was not reached: {out}"
            );
            assert_eq!(
                run_count(&rig),
                0,
                "{argline} {tool_env:?}: the blocked install ran: {out}"
            );
            assert!(out.contains("RC=1"), "{argline} {tool_env:?}: {out}");
            assert_nothing_ran(&rig, argline, &out);
            // As on main: an unquoted `)` aborts the batch at the classify
            // `for` set, before the gate; nothing runs.
            for argline in ["install left-pad)", "i \"a!b\" x)"] {
                let out = run_line_env(&rig, &format!("call npm {argline}"), &path, tool_env);
                assert_eq!(run_count(&rig), 0, "{argline} {tool_env:?}: {out}");
                assert_nothing_ran(&rig, argline, &out);
            }
        }
        // Typed at a prompt (no `call`), so the exit code is the shim's own.
        // Review round 11 A3: a `!`-only token before the verb ended the
        // previous SHIFT walk and ran the install ungated; main's `for` walk
        // reads past it. Round 10: carets around the verb. The quoted verbs
        // reach npm as `install`: main aborted on the first two (its
        // `%VERB%` compare) and ran `i"nstall"` ungated.
        for argline in [
            "install left-pad",
            "install^^ left-pad",
            "i^^ left-pad",
            "^^ install left-pad",
            "^^ ^^ install left-pad",
            "--x=! install left-pad",
            "! install left-pad",
            "!! install left-pad",
            "!x! install left-pad",
            "\"in\"stall left-pad",
            "\"\"install left-pad",
            "i\"nstall\" left-pad",
            "\"install\" left-pad",
        ] {
            let (out, code) = run_line_full(&rig, &format!("npm {argline}"), &path, &[]);
            assert!(
                out.contains("predicted RISKY and was blocked"),
                "{argline}: the block path was not reached: {out}"
            );
            assert_eq!(
                run_count(&rig),
                0,
                "{argline}: the blocked install ran: {out}"
            );
            assert_eq!(code, Some(1), "{argline}: {out}");
            assert_nothing_ran(&rig, argline, &out);
        }
        // Known limitation, as on main: a token of carets only is read as
        // the verb, and npm, which never receives it, installs ungated.
        let (out, _) = run_line_full(&rig, "npm ^^^^ install left-pad", &path, &[]);
        assert_eq!(
            run_count(&rig),
            1,
            "^^^^ install: now gated; move the row above: {out}"
        );
        // Review round 12 A1: `!` pairs around the verb. The walk reads them
        // with delayed expansion, so the text between two `!` (the verb
        // itself) is gone and `left-pad` is the verb: not an install. The
        // dispatch MUST read them the same way, so npm receives no install
        // either, as on main (a dispatch with delayed expansion off handed npm
        // the whole `--message=! install --message=! left-pad` ungated).
        for (argline, want) in [
            (
                "--message=! install --message=! left-pad",
                &["--message=", "left-pad"][..],
            ),
            ("-! install --save! left-pad", &["-", "left-pad"]),
            ("--foo! i --bar! left-pad", &["--foo", "left-pad"]),
        ] {
            for line in [format!("npm {argline}"), format!("call npm {argline}")] {
                let out = run_line(&rig, &line, &path);
                let rec = recorded(&rig)
                    .unwrap_or_else(|| panic!("{line}: the real npm never ran: {out}"));
                assert_eq!(
                    rec.argv, want,
                    "{line}: npm received an install: {}",
                    rec.text
                );
                assert_eq!(run_count(&rig), 1, "{line}: {out}");
                assert_nothing_ran(&rig, argline, &out);
            }
        }
        // Control: the override runs the real tool once, through the same
        // forced verdict.
        let out = run_line_env(
            &rig,
            "call npm install left-pad",
            &path,
            &[("TOOL", "npm"), ("QONTINUI_INSTALL_OVERRIDE", "1")],
        );
        assert_eq!(run_count(&rig), 1, "override: {out}");
        assert!(out.contains("RC=7"), "override: {out}");
    }
}

/// The session-CLI publication guard (plan
/// `2026-09-27-qontinui-pr-zero-byte-sidecar-placeholder-published-as-session-cli`,
/// coord dossier `qontinui-pr-shim-zero-byte-opens-no-pr`). Every test here
/// passes its own source, so none writes beside the test executable.
#[cfg(test)]
mod session_cli_tests {
    use super::*;

    /// The smallest file the host loader's magic check accepts, padded so it is
    /// visibly more than a header. Not runnable — it only has to be what the
    /// materializer's check, and a real linker's output, have in common.
    pub(super) fn native_image() -> Vec<u8> {
        let magic: &[u8] = match ExecutableFormat::host() {
            ExecutableFormat::Pe => b"MZ\x90\x00",
            ExecutableFormat::Elf => b"\x7fELF",
            ExecutableFormat::MachO => &[0xcf, 0xfa, 0xed, 0xfe],
        };
        let mut v = magic.to_vec();
        v.extend_from_slice(&[0u8; 60]);
        v
    }

    /// Write `bytes` and (unix) set the execute bits PATH lookup requires.
    pub(super) fn write_executable(path: &Path, bytes: &[u8]) {
        std::fs::write(path, bytes).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
    }

    /// A source dir holding `bytes` as the CLI, and an empty identity dir.
    fn fixture(bytes: &[u8]) -> (tempfile::TempDir, PathBuf, PathBuf) {
        let tmp = tempfile::tempdir().unwrap();
        let src_dir = tmp.path().join("runner-exe-dir");
        let identity = tmp.path().join("identity");
        std::fs::create_dir_all(&src_dir).unwrap();
        std::fs::create_dir_all(&identity).unwrap();
        let src = src_dir.join(SESSION_CLI_BIN);
        write_executable(&src, bytes);
        (tmp, src, identity)
    }

    #[test]
    fn a_zero_length_source_is_refused_and_nothing_is_published() {
        // The defect: build.rs's placeholder, copied beside the runner exe by
        // tauri-build, then published onto PATH where it exits 0 silently.
        let (_tmp, src, identity) = fixture(b"");
        assert_eq!(
            deliver_session_cli(Some(&src), &identity),
            SessionCliDelivery::SourceRefused(NotExecutable::Empty)
        );
        assert!(!identity.join(SESSION_CLI_BIN).exists());
    }

    #[test]
    fn a_non_native_source_is_refused_and_nothing_is_published() {
        // Non-empty is not enough: a script placeholder exits 0 just the same.
        let (_tmp, src, identity) = fixture(b"#!/bin/sh\nexit 0\n");
        assert!(matches!(
            deliver_session_cli(Some(&src), &identity),
            SessionCliDelivery::SourceRefused(NotExecutable::WrongFormat { len: 17, .. })
        ));
        assert!(!identity.join(SESSION_CLI_BIN).exists());
    }

    #[cfg(unix)]
    #[test]
    fn a_native_source_without_an_execute_bit_is_refused() {
        use std::os::unix::fs::PermissionsExt;
        let (_tmp, src, identity) = fixture(&native_image());
        std::fs::set_permissions(&src, std::fs::Permissions::from_mode(0o644)).unwrap();
        assert_eq!(
            deliver_session_cli(Some(&src), &identity),
            SessionCliDelivery::SourceRefused(NotExecutable::NoExecutePermission)
        );
        assert!(!identity.join(SESSION_CLI_BIN).exists());
    }

    #[test]
    fn a_native_source_is_published_byte_identical() {
        // The happy path is unchanged: link or copy, same bytes.
        let (_tmp, src, identity) = fixture(&native_image());
        assert_eq!(
            deliver_session_cli(Some(&src), &identity),
            SessionCliDelivery::Delivered
        );
        let dest = identity.join(SESSION_CLI_BIN);
        assert_eq!(std::fs::read(&dest).unwrap(), native_image());
        assert!(native_executable::check(&dest, ExecutableFormat::host()).is_ok());
    }

    #[test]
    fn a_stale_zero_byte_copy_is_replaced_from_a_sound_source() {
        let (_tmp, src, identity) = fixture(&native_image());
        let dest = identity.join(SESSION_CLI_BIN);
        write_executable(&dest, b"");
        assert_eq!(
            deliver_session_cli(Some(&src), &identity),
            SessionCliDelivery::Delivered
        );
        assert_eq!(std::fs::read(&dest).unwrap(), native_image());
    }

    #[test]
    fn a_stale_zero_byte_copy_is_removed_when_the_source_is_missing() {
        let (_tmp, src, identity) = fixture(&native_image());
        std::fs::remove_file(&src).unwrap();
        let dest = identity.join(SESSION_CLI_BIN);
        write_executable(&dest, b"");
        assert_eq!(
            deliver_session_cli(Some(&src), &identity),
            SessionCliDelivery::SourceMissing
        );
        assert!(
            !dest.exists(),
            "absent beats a CLI that exits 0 having done nothing"
        );

        // An unresolvable runner-exe dir is the same honest absence.
        write_executable(&dest, b"");
        assert_eq!(
            deliver_session_cli(None, &identity),
            SessionCliDelivery::SourceMissing
        );
        assert!(!dest.exists());
    }

    #[test]
    fn a_stale_zero_byte_copy_is_removed_when_the_source_is_refused() {
        let (_tmp, src, identity) = fixture(b"");
        let dest = identity.join(SESSION_CLI_BIN);
        write_executable(&dest, b"");
        assert_eq!(
            deliver_session_cli(Some(&src), &identity),
            SessionCliDelivery::SourceRefused(NotExecutable::Empty)
        );
        assert!(!dest.exists());
    }

    #[test]
    fn a_runnable_published_copy_is_kept_whatever_the_source_says() {
        // Never delete a working CLI: a sound copy stays, byte for byte, when
        // the source has since vanished or been replaced by a placeholder.
        for src_bytes in [None, Some(&b""[..])] {
            let (_tmp, src, identity) = fixture(&native_image());
            let dest = identity.join(SESSION_CLI_BIN);
            write_executable(&dest, &native_image());
            match src_bytes {
                None => std::fs::remove_file(&src).unwrap(),
                Some(bytes) => write_executable(&src, bytes),
            }
            assert_eq!(
                deliver_session_cli(Some(&src), &identity),
                SessionCliDelivery::Delivered
            );
            assert_eq!(std::fs::read(&dest).unwrap(), native_image());
        }
    }

    #[test]
    fn delivery_leaves_no_staging_file_behind() {
        let (_tmp, src, identity) = fixture(&native_image());
        assert_eq!(
            deliver_session_cli(Some(&src), &identity),
            SessionCliDelivery::Delivered
        );
        let names: Vec<String> = std::fs::read_dir(&identity)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(names, vec![SESSION_CLI_BIN.to_string()]);
    }

    #[test]
    fn an_obstruction_at_the_cli_path_fails_without_a_partial_copy() {
        // A directory where the CLI goes cannot be replaced by the rename.
        let (_tmp, src, identity) = fixture(&native_image());
        let dest = identity.join(SESSION_CLI_BIN);
        std::fs::create_dir(&dest).unwrap();
        assert!(matches!(
            deliver_session_cli(Some(&src), &identity),
            SessionCliDelivery::Failed(ref d) if d.starts_with("rename ")
        ));
        assert!(dest.is_dir(), "the obstruction is reported, not destroyed");
        assert_eq!(
            std::fs::read_dir(&identity).unwrap().count(),
            1,
            "no staging file is left behind"
        );
    }

    #[test]
    fn only_a_missing_or_definitely_unrunnable_cli_needs_delivery() {
        assert!(!session_cli_needs_delivery(&Ok(64)));
        assert!(
            !session_cli_needs_delivery(&Err(NotExecutable::Unreadable(
                "sharing violation".into()
            ))),
            "an I/O error is not a verdict: a working CLI must not be deleted on one"
        );
        for why in [
            NotExecutable::Missing,
            NotExecutable::NotAFile,
            NotExecutable::Empty,
            NotExecutable::WrongFormat {
                len: 17,
                expected: ExecutableFormat::host(),
            },
            NotExecutable::NoExecutePermission,
        ] {
            assert!(session_cli_needs_delivery(&Err(why.clone())), "{why:?}");
        }
        assert!(!is_definite_refusal(&NotExecutable::Missing));
        assert!(!is_definite_refusal(&NotExecutable::Unreadable("x".into())));
    }

    #[test]
    fn reconcile_leaves_a_runnable_cli_alone() {
        let (_tmp, _src, identity) = fixture(&native_image());
        write_executable(&identity.join(SESSION_CLI_BIN), &native_image());
        let t0 = std::time::Instant::now();
        assert_eq!(
            reconcile_session_cli_at(&identity, t0, |_| panic!(
                "a runnable CLI must not be re-delivered"
            )),
            None
        );
    }

    #[test]
    fn reconcile_delivers_a_cli_the_sealed_dir_lacks_then_goes_quiet() {
        // A dir sealed while its CLI could not be delivered (an I/O failure,
        // or no source yet): the fast path delivers it once a source is sound.
        let (_tmp, src, identity) = fixture(&native_image());
        let t0 = std::time::Instant::now();
        assert_eq!(
            reconcile_session_cli_at(&identity, t0, |d| deliver_session_cli(Some(&src), d)),
            Some(SessionCliDelivery::Delivered)
        );
        assert!(native_executable::check(
            &identity.join(SESSION_CLI_BIN),
            ExecutableFormat::host()
        )
        .is_ok());
        assert_eq!(
            reconcile_session_cli_at(&identity, t0 + SESSION_CLI_RETRY_INTERVAL * 2, |_| {
                panic!("delivered: nothing left to do")
            }),
            None
        );
    }

    #[test]
    fn reconcile_is_spaced_while_delivery_keeps_failing() {
        let (_tmp, src, identity) = fixture(&native_image());
        std::fs::remove_file(&src).unwrap();
        let deliver = |d: &Path| deliver_session_cli(Some(&src), d);
        let t0 = std::time::Instant::now();
        assert_eq!(
            reconcile_session_cli_at(&identity, t0, deliver),
            Some(SessionCliDelivery::SourceMissing)
        );
        assert_eq!(
            reconcile_session_cli_at(&identity, t0 + std::time::Duration::from_secs(1), deliver),
            None,
            "a second attempt inside the interval is skipped"
        );
        assert_eq!(
            reconcile_session_cli_at(&identity, t0 + SESSION_CLI_RETRY_INTERVAL, deliver),
            Some(SessionCliDelivery::SourceMissing)
        );
    }

    #[test]
    fn retry_spacing_is_per_dir() {
        let a = tempfile::tempdir().unwrap();
        let b = tempfile::tempdir().unwrap();
        let t0 = std::time::Instant::now();
        let t1 = t0 + std::time::Duration::from_secs(1);
        assert!(session_cli_retry_due(a.path(), t0));
        assert!(!session_cli_retry_due(a.path(), t1));
        assert!(
            session_cli_retry_due(b.path(), t1),
            "one dir's attempt must never defer another's"
        );
        assert!(session_cli_retry_due(
            a.path(),
            t0 + SESSION_CLI_RETRY_INTERVAL
        ));
    }

    /// End to end through the public entry point, and written WITHOUT any
    /// symbol this fix added, so the identical test compiles against the
    /// pre-fix code and fails there: a dir materialized once, then found
    /// holding a 0-byte `qontinui-pr`, must not keep serving it from the fast
    /// path.
    #[test]
    fn materialize_identity_repairs_a_stale_zero_byte_session_cli() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = materialize_identity(tmp.path()).expect("first materialize");
        let cli = dir.join(SESSION_CLI_BIN);
        // Plant the defect's exact shape: a zero-length file with the execute
        // bit, the way the placeholder copy chain left it on PATH.
        std::fs::write(&cli, b"").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&cli, std::fs::Permissions::from_mode(0o755)).unwrap();
        }

        let again = materialize_identity(tmp.path()).expect("fast-path materialize");
        assert_eq!(again, dir, "the fast path must serve the same dir");
        match std::fs::metadata(&cli) {
            Err(_) => {} // repaired to absent: the command is honestly not found
            Ok(md) => assert!(
                md.len() > 0,
                "the fast path kept publishing a 0-byte {SESSION_CLI_BIN} on PATH"
            ),
        }
    }

    #[test]
    fn a_failed_delivery_still_seals_the_dir_and_the_fast_path_retries() {
        let tmp = tempfile::tempdir().unwrap();
        // Make delivery fail: a DIRECTORY where the CLI goes cannot be replaced.
        let dir = identity_dir(tmp.path());
        std::fs::create_dir_all(dir.join(SESSION_CLI_BIN)).unwrap();
        let src_dir = tmp.path().join("runner-exe-dir");
        std::fs::create_dir_all(&src_dir).unwrap();
        let src = src_dir.join(SESSION_CLI_BIN);
        write_executable(&src, &native_image());

        // Deterministically the `Failed` arm, whatever sits beside the test
        // exe: with a SOUND source the obstruction makes the final rename fail
        // (the slow path below usually reaches `SourceMissing` instead, since
        // the test exe normally has no CLI beside it).
        let failed = deliver_session_cli(Some(&src), &dir);
        assert!(
            matches!(&failed, SessionCliDelivery::Failed(why) if why.starts_with("rename ")),
            "a directory at the CLI's path must make delivery fail, got {failed:?}"
        );
        assert!(
            dir.join(SESSION_CLI_BIN).is_dir(),
            "the obstruction is untouched"
        );

        let got = materialize_identity(tmp.path()).expect("the terminal still gets its dir");
        assert_eq!(got, dir);
        for tool in IDENTITY_TOOLS {
            assert!(dir.join(tool).is_file(), "{tool} shim still written");
        }
        assert!(
            dir.join(IDENTITY_MARKER).exists(),
            "the CLI must not gate the marker: an unsealed dir makes every spawn \
             pay the full rewrite"
        );
        assert_eq!(
            identity_dir_if_materialized(tmp.path()),
            Some(dir.clone()),
            "the config report must agree with what the spawn seam prepends"
        );

        // The obstruction clears; the fast path's reconcile delivers.
        std::fs::remove_dir(dir.join(SESSION_CLI_BIN)).unwrap();
        assert_eq!(
            reconcile_session_cli_at(&dir, std::time::Instant::now(), |d| {
                deliver_session_cli(Some(&src), d)
            }),
            Some(SessionCliDelivery::Delivered)
        );
        assert_eq!(
            std::fs::read(dir.join(SESSION_CLI_BIN)).unwrap(),
            native_image()
        );
    }

    /// The staging-file name the sweep parses is exactly the one delivery
    /// writes, and nothing else parses as one.
    #[test]
    fn session_cli_stage_names_round_trip_and_nothing_else_parses() {
        assert_eq!(
            session_cli_stage_parts(&session_cli_stage_name(4242, 1_790_000_000, 7)),
            Some((4242, 1_790_000_000))
        );
        for not_a_stage in [
            SESSION_CLI_BIN.to_string(),
            IDENTITY_MARKER.to_string(),
            "claude".to_string(),
            format!("{SESSION_CLI_BIN}.12.5.3.tmp"),
            format!(".{SESSION_CLI_BIN}.12.3.tmp"),
            format!(".{SESSION_CLI_BIN}.abc.5.3.tmp"),
            format!(".{SESSION_CLI_BIN}.12.x.3.tmp"),
            format!(".{SESSION_CLI_BIN}.12.5.3.4.tmp"),
            format!(".{SESSION_CLI_BIN}.12.5.3.tmp.bak"),
        ] {
            assert_eq!(session_cli_stage_parts(&not_a_stage), None, "{not_a_stage}");
        }
    }

    /// Backdate `path`'s mtime by `secs`.
    fn age(path: &Path, secs: u64) {
        let when = std::time::SystemTime::now() - std::time::Duration::from_secs(secs);
        std::fs::OpenOptions::new()
            .write(true)
            .open(path)
            .unwrap()
            .set_modified(when)
            .unwrap();
    }

    /// A stage another process abandoned (a crash between the link-or-copy
    /// and the rename) is removed. A FRESH stage of another process may be a
    /// live runner's delivery in flight and stays, as do this process's own
    /// stages, the published CLI and every other file.
    ///
    /// The in-flight stage is made the way delivery makes one — a hard link
    /// to (or copy of) a source whose mtime is days old — because that is
    /// what made an mtime-based age reap live deliveries: the stage inherits
    /// the source's mtime.
    #[test]
    fn stale_stages_of_other_processes_are_removed_and_ours_are_kept() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("identity");
        std::fs::create_dir_all(&dir).unwrap();
        let dir = dir.as_path();
        let now = unix_now_secs();
        let old_secs = SESSION_CLI_STAGE_ABANDONED_AFTER.as_secs() + 60;
        let own = std::process::id();

        let old_source = tmp.path().join("old-source");
        write_executable(&old_source, &native_image());
        age(&old_source, 3 * 24 * 3600);

        let abandoned = dir.join(session_cli_stage_name(
            own.wrapping_add(1),
            now - old_secs,
            0,
        ));
        let in_flight = dir.join(session_cli_stage_name(own.wrapping_add(2), now, 0));
        let ours = dir.join(session_cli_stage_name(own, now - old_secs, 0));
        let cli = dir.join(SESSION_CLI_BIN);
        let unrelated = dir.join("claude");
        for f in [&abandoned, &ours, &cli, &unrelated] {
            write_executable(f, &native_image());
        }
        if std::fs::hard_link(&old_source, &in_flight).is_err() {
            std::fs::copy(&old_source, &in_flight).unwrap();
        }
        let in_flight_age = std::fs::metadata(&in_flight)
            .unwrap()
            .modified()
            .unwrap()
            .elapsed()
            .unwrap();
        assert!(
            in_flight_age >= SESSION_CLI_STAGE_ABANDONED_AFTER,
            "fixture: a fresh stage of an old source must read OLD by mtime"
        );

        remove_stale_session_cli_stages(dir, own, now);

        assert!(
            !abandoned.exists(),
            "a dead delivery's stage must be reaped"
        );
        assert!(
            in_flight.exists(),
            "a fresh stage may be another live runner's delivery in flight"
        );
        assert!(ours.exists(), "a stage this process may be using stays");
        assert!(cli.exists(), "the published CLI is never touched");
        assert!(unrelated.exists(), "nothing that is not a stage is touched");
    }

    /// The slow path reaps a crashed delivery's stage before delivering.
    #[test]
    fn the_slow_path_reaps_a_crashed_deliverys_stage() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = identity_dir(tmp.path());
        std::fs::create_dir_all(&dir).unwrap();
        let foreign = dir.join(session_cli_stage_name(
            std::process::id().wrapping_add(1),
            unix_now_secs() - (SESSION_CLI_STAGE_ABANDONED_AFTER.as_secs() + 60),
            9,
        ));
        std::fs::write(&foreign, native_image()).unwrap();

        materialize_identity(tmp.path()).expect("the terminal still gets its dir");

        assert!(
            !foreign.exists(),
            "the slow path must reap a stage a crashed delivery left behind"
        );
    }
}

/// The capability manifest's `session_cli` row (plan
/// `2026-09-27-qontinui-pr-zero-byte-sidecar-placeholder-published-as-session-cli`,
/// Phase 1d). Every test passes its own tempdir as the exe dir, so none reads
/// the real `qontinui-pr` beside the test executable.
#[cfg(test)]
mod session_cli_manifest_tests {
    use super::session_cli_tests::{native_image, write_executable};
    use super::*;

    /// A fake cargo PROFILE dir (what `<target>/debug` always holds) under
    /// `root`, returned.
    fn cargo_profile_dir(root: &Path) -> PathBuf {
        let profile = root.join("target").join("debug");
        std::fs::create_dir_all(profile.join("deps")).unwrap();
        std::fs::create_dir_all(profile.join(".fingerprint")).unwrap();
        profile
    }

    /// An installer-shaped app dir under `root`: no cargo markers anywhere.
    fn installed_app_dir(root: &Path) -> PathBuf {
        let app = root.join("Qontinui Runner");
        std::fs::create_dir_all(&app).unwrap();
        app
    }

    /// (a) A runnable CLI beside an exe in a cargo profile dir: the dev
    /// build's rung, with the source as the resolved path and nothing rejected.
    #[test]
    fn session_cli_beside_a_cargo_profile_dir_exe_reads_exe_relative_checkout() {
        let tmp = tempfile::tempdir().unwrap();
        let profile = cargo_profile_dir(tmp.path());
        let cli = profile.join(SESSION_CLI_BIN);
        write_executable(&cli, &native_image());

        let obs = session_cli_row(None, Some(&profile), false);
        assert_eq!(obs.rung, Rung::ExeRelativeCheckout);
        assert_eq!(
            obs.resolved_path.as_deref(),
            Some(&*cli.display().to_string())
        );
        assert_eq!(obs.rejected, None);
        let detail = obs.detail.expect("detail");
        assert!(detail.contains("runnable: 64 bytes"), "{detail}");
        assert!(detail.contains("cargo target dir"), "{detail}");
    }

    /// (a, temp runner) The supervisor copies a temp runner's exe into
    /// `<profile>/runners/<pool>/`, a dir with no `deps/` of its own. It is
    /// still a dev build, found by walking up to the profile dir.
    #[test]
    fn session_cli_beside_a_temp_runner_copy_under_a_profile_dir_reads_exe_relative_checkout() {
        let tmp = tempfile::tempdir().unwrap();
        let profile = cargo_profile_dir(tmp.path());
        let pool = profile.join("runners").join("temp-9877");
        std::fs::create_dir_all(&pool).unwrap();
        write_executable(&pool.join(SESSION_CLI_BIN), &native_image());

        let obs = session_cli_row(None, Some(&pool), false);
        assert_eq!(obs.rung, Rung::ExeRelativeCheckout);
        assert!(obs
            .detail
            .as_deref()
            .is_some_and(|d| d.contains(&*profile.display().to_string())));
    }

    /// (b) The same CLI beside an exe in an installed app dir: the installer's
    /// `bundle.externalBin` sidecar, i.e. `bundle_resource`.
    #[test]
    fn session_cli_beside_an_installed_exe_reads_bundle_resource() {
        let tmp = tempfile::tempdir().unwrap();
        let app = installed_app_dir(tmp.path());
        let cli = app.join(SESSION_CLI_BIN);
        write_executable(&cli, &native_image());

        let obs = session_cli_row(None, Some(&app), false);
        assert_eq!(obs.rung, Rung::BundleResource);
        assert_eq!(
            obs.resolved_path.as_deref(),
            Some(&*cli.display().to_string())
        );
        assert_eq!(obs.rejected, None);
        assert!(obs
            .detail
            .as_deref()
            .is_some_and(|d| d.contains("externalBin")));
    }

    /// (b, markers) A `deps` folder alone does not make an app dir a cargo
    /// profile dir: both cargo markers are required.
    #[test]
    fn session_cli_needs_both_cargo_markers_to_read_as_a_dev_build() {
        let tmp = tempfile::tempdir().unwrap();
        let app = installed_app_dir(tmp.path());
        std::fs::create_dir_all(app.join("deps")).unwrap();
        write_executable(&app.join(SESSION_CLI_BIN), &native_image());
        assert_eq!(
            session_cli_row(None, Some(&app), false).rung,
            Rung::BundleResource
        );
    }

    /// (c) THE DEFECT: a 0-byte `qontinui-pr` beside the exe is REFUSED —
    /// `unresolved`, with `rejected` naming the path and the Empty reason.
    #[test]
    fn session_cli_zero_byte_file_is_refused_as_unresolved_naming_empty() {
        for exe_dir_of in [cargo_profile_dir, installed_app_dir] {
            let tmp = tempfile::tempdir().unwrap();
            let exe_dir = exe_dir_of(tmp.path());
            let cli = exe_dir.join(SESSION_CLI_BIN);
            write_executable(&cli, b"");

            let obs = session_cli_row(None, Some(&exe_dir), false);
            assert_eq!(obs.rung, Rung::Unresolved);
            assert_eq!(
                obs.rejected.as_deref(),
                Some(&*format!("{}: {}", cli.display(), NotExecutable::Empty)),
                "the refused file must be named WITH its reason"
            );
            assert!(obs.rejected.unwrap().contains("zero-length"));
            assert_eq!(obs.resolved_path, None, "nothing answered");
            assert!(obs.note.is_some_and(|n| n.contains("REFUSED")));
        }
    }

    /// (d) Absent: `unresolved` with NOTHING rejected — an absent CLI is the
    /// honest command-not-found state, not a refusal.
    #[test]
    fn session_cli_absent_reads_unresolved_with_nothing_rejected() {
        let tmp = tempfile::tempdir().unwrap();
        let profile = cargo_profile_dir(tmp.path());

        let obs = session_cli_row(None, Some(&profile), false);
        assert_eq!(obs.rung, Rung::Unresolved);
        assert_eq!(obs.rejected, None);
        assert_eq!(obs.resolved_path, None);
        let note = obs.note.expect("an absent CLI says why and what to do");
        assert!(note.contains("command-not-found"), "{note}");
        assert!(note.contains("cargo build --bin qontinui-pr"), "{note}");
    }

    /// The probe is read-only: it neither creates the CLI nor touches the dir.
    #[test]
    fn session_cli_probe_writes_nothing() {
        let tmp = tempfile::tempdir().unwrap();
        let app = installed_app_dir(tmp.path());
        let _ = session_cli_row(None, Some(&app), false);
        assert_eq!(std::fs::read_dir(&app).unwrap().count(), 0);
    }

    /// The delivery RECORDING maps the three source verdicts exactly as the
    /// probe does, and states the two delivery-stage failures only a recording
    /// can see.
    #[test]
    fn session_cli_delivery_recording_states_what_delivery_did() {
        let tmp = tempfile::tempdir().unwrap();
        let profile = cargo_profile_dir(tmp.path());
        let identity = tmp.path().join("identity");
        std::fs::create_dir_all(&identity).unwrap();
        let src = profile.join(SESSION_CLI_BIN);
        write_executable(&src, &native_image());

        // Delivered: the placement's rung, and the published copy on PATH.
        let outcome = deliver_session_cli(Some(&src), &identity);
        assert_eq!(outcome, SessionCliDelivery::Delivered);
        let obs = session_cli_delivery_observation(Some(&profile), &identity, &outcome, false);
        assert_eq!(obs.rung, Rung::ExeRelativeCheckout);
        assert_eq!(
            obs.resolved_path.as_deref(),
            Some(&*identity.join(SESSION_CLI_BIN).display().to_string())
        );
        assert!(obs
            .detail
            .as_deref()
            .is_some_and(|d| d.contains("published on PATH: runnable, 64 bytes")));

        // Delivered, but the published copy went bad before it was re-read:
        // the row blames THAT file, not the sound source.
        std::fs::remove_file(identity.join(SESSION_CLI_BIN)).unwrap();
        write_executable(&identity.join(SESSION_CLI_BIN), b"");
        let stale = session_cli_delivery_observation(Some(&profile), &identity, &outcome, false);
        assert_eq!(stale.rung, Rung::Unresolved);
        assert!(stale.rejected.is_some_and(|r| r
            .contains(&*identity.join(SESSION_CLI_BIN).display().to_string())
            && r.contains("zero-length")));

        // Source verdicts: identical to the probe's mapping.
        let refused = session_cli_delivery_observation(
            Some(&profile),
            &identity,
            &SessionCliDelivery::SourceRefused(NotExecutable::Empty),
            false,
        );
        assert_eq!(refused.rung, Rung::Unresolved);
        assert!(refused.rejected.is_some_and(|r| r.contains("zero-length")));
        let missing = session_cli_delivery_observation(
            Some(&profile),
            &identity,
            &SessionCliDelivery::SourceMissing,
            false,
        );
        assert_eq!(missing.rung, Rung::Unresolved);
        assert_eq!(missing.rejected, None);

        // Delivery-stage failures: the STAGED copy is named, not the sound
        // source, and a failure says it is retried rather than final.
        let dest_refused = session_cli_delivery_observation(
            Some(&profile),
            &identity,
            &SessionCliDelivery::DestRefused(NotExecutable::Empty),
            false,
        );
        assert_eq!(dest_refused.rung, Rung::Unresolved);
        let rejected = dest_refused.rejected.expect("the staged copy is named");
        assert!(rejected.starts_with("copy of "), "{rejected}");
        assert!(
            rejected.contains(&*format!("staged into {}", identity.display())),
            "{rejected}"
        );
        assert!(rejected.contains("zero-length"), "{rejected}");
        assert!(dest_refused.note.is_some_and(|n| n.contains("discarded")));
        let failed = session_cli_delivery_observation(
            Some(&profile),
            &identity,
            &SessionCliDelivery::Failed("copy: disk full".into()),
            false,
        );
        assert_eq!(failed.rung, Rung::Unresolved);
        assert_eq!(failed.rejected, None, "an I/O error is not a refusal");
        assert!(failed.note.is_some_and(|n| n.contains("copy: disk full")
            && n.contains("retries")
            && !n.contains("unsealed")));

        // No exe dir at all: nothing to deliver from — a machine finding.
        let no_exe = session_cli_delivery_observation(
            None,
            &identity,
            &SessionCliDelivery::SourceMissing,
            false,
        );
        assert_eq!(no_exe.rung, Rung::Unresolved);
    }

    /// A SEALED identity dir under `root` holding `bytes` as the published
    /// copy of the CLI (or no copy at all), returned.
    fn published_dir(root: &Path, bytes: Option<&[u8]>) -> PathBuf {
        let dir = root.join("identity");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join(IDENTITY_MARKER), b"tag").unwrap();
        if let Some(bytes) = bytes {
            write_executable(&dir.join(SESSION_CLI_BIN), bytes);
        }
        dir
    }

    /// (N1) Once an identity dir exists the row is decided by the copy a
    /// terminal RUNS: a runnable published copy is kept when the source later
    /// turns into a 0-byte placeholder, so terminals still have a working CLI
    /// and the row is resolved — with the refused source named alongside.
    #[test]
    fn session_cli_row_is_decided_by_the_published_copy_a_terminal_runs() {
        let tmp = tempfile::tempdir().unwrap();
        let app = installed_app_dir(tmp.path());
        let src = app.join(SESSION_CLI_BIN);
        write_executable(&src, b"");
        let dir = published_dir(tmp.path(), Some(&native_image()));

        let obs = session_cli_row(Some(&dir), Some(&app), false);
        assert_eq!(obs.rung, Rung::BundleResource);
        assert_eq!(
            obs.resolved_path.as_deref(),
            Some(&*dir.join(SESSION_CLI_BIN).display().to_string()),
            "the row names the file a terminal runs, not the source"
        );
        let rejected = obs.rejected.expect("the refused source is named");
        assert!(rejected.contains(&*src.display().to_string()), "{rejected}");
        assert!(rejected.contains("zero-length"), "{rejected}");
        assert!(obs.note.is_some_and(|n| n.contains("KEPT")));
    }

    /// (N1) A sealed dir with NO published copy while the source is runnable:
    /// no terminal has `qontinui-pr` right now, so the row is unresolved — and
    /// says a later spawn re-delivers it.
    #[test]
    fn session_cli_row_with_no_published_copy_is_unresolved_until_redelivery() {
        let tmp = tempfile::tempdir().unwrap();
        let profile = cargo_profile_dir(tmp.path());
        write_executable(&profile.join(SESSION_CLI_BIN), &native_image());
        let dir = published_dir(tmp.path(), None);

        let obs = session_cli_row(Some(&dir), Some(&profile), false);
        assert_eq!(obs.rung, Rung::Unresolved);
        assert_eq!(obs.rejected, None, "nothing was refused");
        assert_eq!(obs.resolved_path, None, "nothing on PATH answers");
        let note = obs.note.expect("the gap is explained");
        assert!(note.contains("re-deliver"), "{note}");
        assert!(
            note.contains(&*format!("{}s", SESSION_CLI_RETRY_INTERVAL.as_secs())),
            "{note}"
        );
    }

    /// (N1) An unrunnable published copy is named, whatever the source is.
    #[test]
    fn session_cli_row_names_an_unrunnable_published_copy() {
        let tmp = tempfile::tempdir().unwrap();
        let profile = cargo_profile_dir(tmp.path());
        write_executable(&profile.join(SESSION_CLI_BIN), &native_image());
        let dir = published_dir(tmp.path(), Some(b""));

        let obs = session_cli_row(Some(&dir), Some(&profile), false);
        assert_eq!(obs.rung, Rung::Unresolved);
        let rejected = obs.rejected.expect("the copy on PATH is named");
        assert!(
            rejected.contains(&*dir.join(SESSION_CLI_BIN).display().to_string()),
            "{rejected}"
        );
        assert!(rejected.contains("zero-length"), "{rejected}");
    }

    /// (N1) No identity dir yet: nothing is on any terminal's PATH from this
    /// build, so the row is the SOURCE — what the next spawn would deliver.
    #[test]
    fn session_cli_row_without_an_identity_dir_probes_the_source() {
        let tmp = tempfile::tempdir().unwrap();
        let profile = cargo_profile_dir(tmp.path());
        let src = profile.join(SESSION_CLI_BIN);
        write_executable(&src, &native_image());

        let obs = session_cli_row(None, Some(&profile), false);
        assert_eq!(obs.rung, Rung::ExeRelativeCheckout);
        assert_eq!(
            obs.resolved_path.as_deref(),
            Some(&*src.display().to_string())
        );
        assert!(obs
            .detail
            .is_some_and(|d| d.contains("the next terminal spawn")));
    }

    /// (N2) A DEBUG build is a dev build even when it runs outside any cargo
    /// target dir (a supervisor-deployed or last-known-good copy on a box
    /// where cargo never wrote the default target dir). Installers ship
    /// release builds, so only a release build reads as an installed one.
    #[test]
    fn session_cli_in_a_debug_build_outside_a_target_dir_reads_exe_relative_checkout() {
        let tmp = tempfile::tempdir().unwrap();
        let app = installed_app_dir(tmp.path());
        let src = app.join(SESSION_CLI_BIN);
        write_executable(&src, &native_image());

        let debug = session_cli_row(None, Some(&app), true);
        assert_eq!(debug.rung, Rung::ExeRelativeCheckout);
        assert!(debug.detail.is_some_and(|d| d.contains("debug build")));
        assert_eq!(
            session_cli_row(None, Some(&app), false).rung,
            Rung::BundleResource,
            "a release build there is an installed one"
        );

        // Absent in a debug build: the dev remedy, never the installer one.
        std::fs::remove_file(&src).unwrap();
        let note = session_cli_row(None, Some(&app), true)
            .note
            .expect("an absent CLI says what to do");
        assert!(note.contains("cargo build --bin qontinui-pr"), "{note}");
        assert!(!note.contains("externalBin"), "{note}");
    }
}
